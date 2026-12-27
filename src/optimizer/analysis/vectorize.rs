use std::collections::{BTreeMap, BTreeSet};

use num_bigint::BigInt;

use crate::{
    BlockId, CandidateKey, CanonicalLoopDescriptor, FunctionId, InstructionId, KirAlignmentClass,
    KirArithmeticSemantics, KirCostEstimate, KirCostKey, KirCostSemantics, KirCpuIdentity,
    KirInstruction, KirInstructionKind, KirLaneType, KirOperationAvailability, KirPlace,
    KirProfileOperation, KirTargetIdentity, LoopCandidateKind, LoopCandidateVariant, LoopId,
    LoopTripCount, MirBinaryOp, MirCompareOp, MirPrimitiveTypeName, MirType, MirUnaryOp,
    WasmRangeCount, WasmSliceRangeRequirement,
};

use super::loop_access::{AffineAnalysisBudget, ForwardingIndex, forwarding_leaves_until};
use super::{
    AffineMemoryAccess, AliasKind, DependenceRelation, DependenceWrapFacts, IndexWrapProof,
    IntegerType, analyze_affine_loop_accesses, analyze_canonical_loops_for_discovery,
    analyze_loop_legality_for_profile, analyze_loop_legality_for_profile_with_index_facts,
    analyze_regions, query_alias,
};
use crate::optimizer::KirVerifiedProgramState;

pub(crate) const MAX_WASM_AFFINE_LIVENESS_INSTRUCTIONS: usize = 128;
pub(crate) const MAX_WASM_AFFINE_LIVENESS_VALUES: usize = 256;
pub(crate) const MAX_WASM_AFFINE_LIVENESS_STEPS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorCandidateOperation {
    pub scalar: InstructionId,
    pub operation: KirProfileOperation,
    pub lane_type: KirLaneType,
    pub result_lane_type: KirLaneType,
    pub semantics: KirCostSemantics,
    pub alignment: KirAlignmentClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorizationCandidate {
    pub key: CandidateKey,
    pub function: FunctionId,
    pub loop_id: LoopId,
    pub preheader: BlockId,
    pub header: BlockId,
    pub body: BlockId,
    pub latch: BlockId,
    pub exit: BlockId,
    pub scalar_blocks: Vec<BlockId>,
    pub diamond: Option<VectorDiamond>,
    pub reduction: Option<VectorReduction>,
    pub induction: crate::ValueId,
    pub bound: crate::ValueId,
    pub induction_update: InstructionId,
    pub vf: u16,
    pub uf: u8,
    pub minimum_trip: u32,
    pub operations: Vec<VectorCandidateOperation>,
    pub accesses: Vec<AffineMemoryAccess>,
    pub wasm_affine: Option<WasmAffineCandidate>,
    pub version_predicate: Option<super::TotalVersionPredicate>,
    pub predicted_cost: KirCostEstimate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmAffineCandidate {
    pub accesses: Vec<WasmAffineAccessShape>,
    pub scalar_address_setup: Vec<InstructionId>,
    pub range_requirements: Vec<WasmSliceRangeRequirement>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmAffineAccessShape {
    pub instruction: InstructionId,
    pub slice: crate::ValueId,
    pub kind: super::LoopMemoryAccessKind,
    pub shape: WasmAffineShape,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmAffineShape {
    Contiguous { offset: Option<crate::ValueId> },
    Broadcast { index: crate::ValueId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorDiamond {
    pub then_block: BlockId,
    pub else_block: BlockId,
    pub merge_block: BlockId,
    pub condition: crate::ValueId,
    pub condition_instruction: InstructionId,
    pub selected_param_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorReduction {
    pub header_value: crate::ValueId,
    pub body_value: crate::ValueId,
    pub instruction: InstructionId,
    pub operation: KirProfileOperation,
    pub binary_op: MirBinaryOp,
    pub lane_type: KirLaneType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorizationFallback {
    pub function: FunctionId,
    pub loop_id: Option<LoopId>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorizationCostFailure {
    pub key: CandidateKey,
    pub header: BlockId,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VectorizationDiscovery {
    pub candidates: Vec<VectorizationCandidate>,
    pub fallbacks: Vec<VectorizationFallback>,
    pub cost_failures: Vec<VectorizationCostFailure>,
}

#[must_use]
pub fn discover_vectorization_candidates(
    state: &KirVerifiedProgramState,
) -> VectorizationDiscovery {
    let mut discovery = VectorizationDiscovery::default();
    let module = state.module();
    let native_consumer = matches!(
        module.config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    );
    let wasm_simd128_consumer = module.config.consumer == crate::KirConsumer::WebAssembly
        && module.profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128);
    if !native_consumer && !wasm_simd128_consumer {
        return discovery;
    }
    if module.config.sanitizer_mode == crate::KirSanitizerMode::Contracts {
        discovery.fallbacks.push(VectorizationFallback {
            function: module
                .functions
                .first()
                .map_or(FunctionId::from_index(0), |function| function.id),
            loop_id: None,
            reason: "sanitizer-mode-disabled".to_string(),
        });
        return discovery;
    }
    if module.config.overflow_mode != crate::KirOverflowMode::Unchecked
        || module.config.bounds_mode != crate::KirBoundsMode::Unchecked
    {
        discovery.fallbacks.push(VectorizationFallback {
            function: module
                .functions
                .first()
                .map_or(FunctionId::from_index(0), |function| function.id),
            loop_id: None,
            reason: "checked-mode-requires-lane-proof".to_string(),
        });
        return discovery;
    }
    if !module.profile.vector_operations_enabled() {
        return discovery;
    }

    let mut stencil_sources = None;
    for function in &module.functions {
        let loops = analyze_canonical_loops_for_discovery(function);
        for descriptor in loops.loops.iter().filter(|loop_| loop_.innermost) {
            match discover_one(
                state,
                function,
                descriptor,
                &mut stencil_sources,
                &mut discovery.cost_failures,
            ) {
                Ok(candidates) => discovery.candidates.extend(candidates),
                Err(reason) => discovery.fallbacks.push(VectorizationFallback {
                    function: function.id,
                    loop_id: Some(descriptor.id),
                    reason,
                }),
            }
        }
    }
    discovery
        .candidates
        .sort_by(|left, right| left.key.cmp(&right.key));
    discovery
        .cost_failures
        .sort_by(|left, right| left.key.cmp(&right.key));
    discovery.fallbacks.sort_by(|left, right| {
        (left.function, left.loop_id, left.reason.as_str()).cmp(&(
            right.function,
            right.loop_id,
            right.reason.as_str(),
        ))
    });
    discovery
}

fn discover_one(
    state: &KirVerifiedProgramState,
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    stencil_sources: &mut Option<Vec<crate::WasmStencilSource>>,
    cost_failures: &mut Vec<VectorizationCostFailure>,
) -> Result<Vec<VectorizationCandidate>, String> {
    let shape = simple_shape(function, descriptor)
        .ok_or_else(|| "unsupported-vector-loop-shape".to_string())?;
    let source_header = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header)
        .ok_or_else(|| "vector-loop-header-is-missing".to_string())?;
    if source_header.instructions.iter().any(|instruction| {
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
                        semantics: KirArithmeticSemantics::Modular,
                        ..
                    }
            )
    }) {
        return Err("vector-loop-header-may-trap-before-vector-lanes".to_string());
    }
    let wasm_simd128_consumer = state.module().config.consumer == crate::KirConsumer::WebAssembly
        && state.module().profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128);
    if matches!(
        state.module().profile.target_identity(),
        KirTargetIdentity::Native { triple } if triple.starts_with("aarch64-")
    ) && matches!(
        state.module().profile.cpu_identity(),
        KirCpuIdentity::Native { features, .. }
            if features.iter().any(|feature| matches!(feature.as_str(), "+sve" | "+sve2"))
    ) {
        return Err("aarch64-sve-loop-deferred-to-native-loop-vectorizer".to_string());
    }
    if matches!(
        state.module().config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    ) && has_constant_call_bound(state.module(), function, descriptor)
    {
        return Err("constant-call-loop-deferred-to-native-loop-vectorizer".to_string());
    }
    let preheader = shape.preheader;
    let body = shape.body;
    let exit = shape.exit;
    let induction = descriptor
        .induction
        .as_ref()
        .filter(|induction| {
            induction.type_node == IntegerType::U32
                && induction.start == BigInt::from(0)
                && induction.step == BigInt::from(1)
                && induction.comparison == MirCompareOp::Lt
                && induction.wrap_safe_for_strict_bound
        })
        .ok_or_else(|| "vector-loop-requires-zero-based-u32-unit-induction".to_string())?;
    if !matches!(
        descriptor.trip_count,
        LoopTripCount::Runtime { .. } | LoopTripCount::Exact { .. }
    ) {
        return Err("vector-loop-trip-is-not-countable".to_string());
    }
    let facts = state.contract_facts().map(crate::ContractFactSet::facts);
    let accesses = analyze_affine_loop_accesses(function, descriptor, facts)?;
    let affine_proposal = (wasm_simd128_consumer && shape.diamond.is_none())
        .then(|| discover_wasm_affine_candidate(function, descriptor, &accesses, facts))
        .flatten();
    let affine_proposal = affine_proposal.and_then(|mut affine| {
        let coverage = wasm_affine_guarded_span_coverage(
            function,
            descriptor,
            induction.value,
            induction.bound,
            1,
            &affine,
            &accesses.accesses,
        )?;
        affine.scalar_address_setup = coverage.setup.iter().copied().collect();
        Some((
            affine,
            coverage.coverage.keys().copied().collect::<BTreeSet<_>>(),
        ))
    });
    let stencil_proposal =
        if wasm_simd128_consumer && shape.diamond.is_none() && affine_proposal.is_none() {
            let sources =
                stencil_sources.get_or_insert_with(|| crate::discover_wasm_stencil_sources(state));
            discover_wasm_stencil_affine_candidate(sources, function, descriptor).and_then(
                |(mut affine, minimum_trip)| {
                    let coverage = wasm_affine_guarded_span_coverage(
                        function,
                        descriptor,
                        induction.value,
                        induction.bound,
                        minimum_trip,
                        &affine,
                        &accesses.accesses,
                    )?;
                    affine.scalar_address_setup = coverage.setup.iter().copied().collect();
                    Some((
                        affine,
                        coverage.coverage.keys().copied().collect::<BTreeSet<_>>(),
                    ))
                },
            )
        } else {
            None
        };
    let no_wrap_accesses = affine_proposal
        .as_ref()
        .map(|(_, no_wrap)| no_wrap)
        .or_else(|| stencil_proposal.as_ref().map(|(_, no_wrap)| no_wrap))
        .cloned()
        .unwrap_or_default();
    let legality = if no_wrap_accesses.is_empty() {
        analyze_loop_legality_for_profile(function, descriptor, facts, &state.module().profile)?
    } else {
        analyze_loop_legality_for_profile_with_index_facts(
            function,
            descriptor,
            facts,
            &state.module().profile,
            &no_wrap_accesses,
        )?
    };
    if !legality.eligible {
        return Err(legality
            .fallback_reasons
            .first()
            .map_or("vector-loop-is-illegal".to_string(), |reason| {
                reason.stable_name().to_string()
            }));
    }
    let mut runtime_predicates = legality
        .dependences
        .pairs
        .iter()
        .filter(|pair| pair.kind == super::LoopDependenceKind::RuntimeGuarded)
        .filter_map(|pair| pair.predicate.clone())
        .collect::<Vec<_>>();
    runtime_predicates.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));
    runtime_predicates.dedup();
    let version_predicate = if runtime_predicates.is_empty() {
        None
    } else {
        let address_bits = runtime_predicates[0].address_bits;
        if runtime_predicates
            .iter()
            .any(|predicate| predicate.address_bits != address_bits)
        {
            return Err("vector-version-predicate-address-width-conflict".to_string());
        }
        let mut conjuncts = runtime_predicates
            .into_iter()
            .flat_map(|predicate| predicate.conjuncts)
            .collect::<Vec<_>>();
        conjuncts.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));
        conjuncts.dedup();
        let predicate = super::TotalVersionPredicate {
            address_bits,
            conjuncts,
        };
        predicate.validate()?;
        if predicate.conjuncts.len() > 3 {
            return Err("vector-version-predicate-exceeds-four-total-conjuncts".to_string());
        }
        Some(predicate)
    };
    let wasm_affine = if wasm_simd128_consumer && shape.diamond.is_none() {
        affine_proposal
            .as_ref()
            .map(|(affine, _)| affine.clone())
            .or_else(|| stencil_proposal.as_ref().map(|(affine, _)| affine.clone()))
    } else {
        None
    };
    let all_f64_slice_accesses = !accesses.accesses.is_empty()
        && accesses.accesses.iter().all(|access| {
            access.slice_base
                && access.element_type == MirType::Primitive(MirPrimitiveTypeName::F64)
        });
    if wasm_simd128_consumer
        && shape.diamond.is_none()
        && all_f64_slice_accesses
        && wasm_affine.is_none()
    {
        return Err("wasm-f64-slice-loop-lacks-guarded-affine-coverage".to_string());
    }
    if let Some(affine) = &wasm_affine
        && 1_usize
            .saturating_add(affine.range_requirements.len())
            .saturating_add(
                version_predicate
                    .as_ref()
                    .map_or(0, |predicate| predicate.conjuncts.len()),
            )
            > 4
    {
        return Err("WASM affine predicate budget exceeds four conjuncts".to_string());
    }
    let affine_shape_requires_wasm_route = wasm_simd128_consumer
        && accesses.accesses.iter().any(|access| {
            access.invariant_offset.is_some()
                || !access.unit_stride
                || access.bias != BigInt::from(0)
        });
    let access_lanes = accesses
        .accesses
        .iter()
        .filter_map(|access| lane_type(&access.element_type))
        .collect::<BTreeSet<_>>();
    if !accesses.rejected_instructions.is_empty()
        || accesses.accesses.is_empty()
        || accesses.accesses.iter().any(|access| {
            !access.vector_group_eligible
                || !access.slice_base
                || lane_type(&access.element_type).is_none()
        }) && wasm_affine.is_none()
    {
        return Err(if affine_shape_requires_wasm_route {
            "wasm-affine-access-shape-is-not-proven".to_string()
        } else {
            "vector-loop-has-non-unit-slice-access".to_string()
        });
    }
    if affine_shape_requires_wasm_route && wasm_affine.is_none() {
        return Err("wasm-affine-access-shape-is-not-proven".to_string());
    }
    // Interleaved lanes/chunks may reuse invariant scalar state, but cannot
    // reconstruct a loop-carried scalar recurrence as a splat.
    if wasm_affine.is_some()
        && !wasm_affine_loop_state_is_forwarded(function, descriptor.header, body, induction.value)
    {
        return Err("wasm-affine-loop-has-non-induction-carried-state".to_string());
    }
    let header_block = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header)
        .expect("descriptor header exists");
    let crate::KirTerminator::Branch {
        then_edge: body_edge,
        ..
    } = &header_block.terminator
    else {
        return Err("vector-loop-header-is-not-a-branch".to_string());
    };
    let induction_index = header_block
        .params
        .iter()
        .position(|param| param.value == induction.value)
        .ok_or_else(|| "vector-loop-induction-is-not-a-header-parameter".to_string())?;
    let latch_block = function
        .blocks
        .iter()
        .find(|block| block.id == shape.latch)
        .expect("simple shape latch exists");
    let crate::KirTerminator::Jump { edge: latch_edge } = &latch_block.terminator else {
        return Err("vector-loop-latch-is-not-a-jump".to_string());
    };
    let induction_update_value = *latch_edge
        .args
        .get(induction_index)
        .ok_or_else(|| "vector-loop-latch-omits-induction".to_string())?;
    let induction_update = latch_block
        .instructions
        .iter()
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == induction_update_value)
        })
        .filter(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::Binary {
                    op: MirBinaryOp::Add,
                    semantics: KirArithmeticSemantics::Modular,
                    ..
                }
            )
        })
        .map(|instruction| instruction.id)
        .ok_or_else(|| "vector-loop-induction-update-is-not-canonical".to_string())?;

    let mut reductions = Vec::new();
    if shape.diamond.is_none() {
        for (header_index, header_param) in header_block.params.iter().enumerate() {
            if header_param.value == induction.value {
                continue;
            }
            let Some(latch_value) = latch_edge.args.get(header_index).copied() else {
                continue;
            };
            let Some(instruction) = latch_block.instructions.iter().find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == latch_value)
            }) else {
                continue;
            };
            let KirInstructionKind::Binary {
                op: binary_op @ (MirBinaryOp::Add | MirBinaryOp::Mul),
                left,
                right,
                semantics: KirArithmeticSemantics::Modular,
            } = instruction.kind
            else {
                continue;
            };
            let Some(body_index) = body_edge
                .args
                .iter()
                .position(|value| *value == header_param.value)
            else {
                continue;
            };
            let Some(body_value) = function
                .blocks
                .iter()
                .find(|block| block.id == body)
                .and_then(|block| block.params.get(body_index))
                .map(|param| param.value)
            else {
                continue;
            };
            if left != body_value && right != body_value {
                continue;
            }
            let lane_type = header_param
                .type_node
                .as_scalar()
                .and_then(lane_type)
                .filter(|lane| *lane != KirLaneType::F64)
                .ok_or_else(|| "vector-reduction-lane-is-unsupported".to_string())?;
            reductions.push(VectorReduction {
                header_value: header_param.value,
                body_value,
                instruction: instruction.id,
                operation: if binary_op == MirBinaryOp::Add {
                    KirProfileOperation::ReduceAdd
                } else {
                    KirProfileOperation::ReduceMultiply
                },
                binary_op,
                lane_type,
            });
        }
    }
    if reductions.len() > 1 {
        return Err("vector-loop-has-multiple-reductions".to_string());
    }
    let reduction = reductions.pop();
    if reduction.is_some()
        && matches!(
            state.module().profile.target_identity(),
            KirTargetIdentity::Native { triple } if triple.starts_with("x86_64-")
        )
    {
        return Err("x86-horizontal-reduction-deferred-to-native-loop-vectorizer".to_string());
    }

    let native_persistent_add = !wasm_simd128_consumer
        && reduction.as_ref().is_some_and(|reduction| {
            super::super::vector_plan::uses_persistent_modular_i32_add(
                &state.module().profile,
                4,
                1,
                reduction.operation,
                reduction.lane_type,
            )
        });
    if let Some(reduction) = reduction.as_ref() {
        // Neither per-chunk folds nor persistent vector accumulators preserve
        // every scalar partial result. Reject any observable intermediate sum
        // or product, even when the final update resembles a modular reduction.
        let body_block = function
            .blocks
            .iter()
            .find(|block| block.id == body)
            .ok_or_else(|| "vector reduction body is missing".to_string())?;
        let mut recurrent = BTreeSet::from([reduction.header_value, reduction.body_value]);
        let updated = body_block
            .instructions
            .iter()
            .find(|instruction| instruction.id == reduction.instruction)
            .and_then(|instruction| instruction.results.first())
            .map(|result| result.value)
            .ok_or_else(|| "vector reduction result is missing".to_string())?;
        recurrent.insert(updated);
        recurrent.extend(
            body_block
                .params
                .iter()
                .zip(&body_edge.args)
                .filter(|(_, source)| **source == reduction.header_value)
                .map(|(param, _)| param.value),
        );
        let accumulator_index = header_block
            .params
            .iter()
            .position(|param| param.value == reduction.header_value)
            .ok_or_else(|| "vector reduction header parameter is missing".to_string())?;
        // A previous-value alias can escape solely through the latch edge:
        // `previous = total; total += a[i]` need not leave any Copy instruction.
        // Only the updated value may reach the accumulator's own parameter.
        if latch_edge.args.iter().enumerate().any(|(index, value)| {
            let root = scalar_copy_root(function, *value);
            if index == accumulator_index {
                root != updated
            } else {
                recurrent.contains(&root)
            }
        }) {
            return Err("vector-reduction-exposes-partial-accumulator".to_string());
        }
        for instruction in &body_block.instructions {
            let operands = match instruction.kind {
                KirInstructionKind::Binary { left, right, .. }
                | KirInstructionKind::Compare { left, right, .. } => vec![left, right],
                KirInstructionKind::Unary { operand, .. } => vec![operand],
                KirInstructionKind::Cast { value, .. } | KirInstructionKind::Copy { value } => {
                    vec![value]
                }
                _ => Vec::new(),
            };
            let uses = operands
                .iter()
                .filter(|value| recurrent.contains(&scalar_copy_root(function, **value)))
                .count();
            if (instruction.id == reduction.instruction && uses != 1)
                || (instruction.id != reduction.instruction && uses != 0)
                || matches!(instruction.kind, KirInstructionKind::Store { .. })
            {
                return Err("vector-reduction-exposes-partial-accumulator".to_string());
            }
        }
        // The persistent loop carries only the induction and the vector sum.
        // Every other source parameter must be passed through unmodified.
        if native_persistent_add {
            if shape.scalar_blocks.as_slice() != [body] {
                return Err("native-persistent-reduction-requires-one-body-block".to_string());
            }
            if header_block.params.len() != body_block.params.len()
                || header_block
                    .params
                    .iter()
                    .zip(&body_block.params)
                    .enumerate()
                    .any(|(index, (header_param, body_param))| {
                        header_param.type_node != body_param.type_node
                            || body_edge.args.get(index) != Some(&header_param.value)
                            || (header_param.value != induction.value
                                && index != accumulator_index
                                && latch_edge.args.get(index) != Some(&body_param.value))
                    })
            {
                return Err(
                    "native-persistent-reduction-has-non-induction-carried-state".to_string(),
                );
            }
        }
    }
    if !vector_loop_state_is_forwarded(
        function,
        header_block,
        latch_block,
        induction.value,
        reduction.as_ref(),
    ) {
        return Err("vector-loop-changes-unsupported-carried-scalar-state".to_string());
    }
    if wasm_affine.is_some() && (shape.diamond.is_some() || reduction.is_some()) {
        return Err("wasm-affine-loop-has-diamond-or-reduction".to_string());
    }
    let access_ids = accesses
        .accesses
        .iter()
        .map(|access| access.instruction)
        .collect::<BTreeSet<_>>();
    let address_setup_ids = wasm_affine
        .as_ref()
        .map(|affine| {
            affine
                .scalar_address_setup
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let dead_affine_scalars = wasm_affine
        .as_ref()
        .map(|_| wasm_affine_dead_scalar_instructions(function, shape.body))
        .unwrap_or_default();
    let mut operations = Vec::new();
    let scheduled_blocks = shape
        .scalar_blocks
        .iter()
        .filter_map(|id| function.blocks.iter().find(|block| block.id == *id));
    for instruction in scheduled_blocks.flat_map(|block| &block.instructions) {
        if instruction.id == induction_update
            || access_ids.contains(&instruction.id)
            || address_setup_ids.contains(&instruction.id)
            || dead_affine_scalars.contains(&instruction.id)
        {
            continue;
        }
        if reduction
            .as_ref()
            .is_some_and(|reduction| reduction.instruction == instruction.id)
        {
            let reduction = reduction.as_ref().expect("matched reduction");
            operations.push(VectorCandidateOperation {
                scalar: reduction.instruction,
                operation: reduction.operation,
                lane_type: reduction.lane_type,
                result_lane_type: reduction.lane_type,
                semantics: KirCostSemantics::Modular,
                alignment: KirAlignmentClass::NotApplicable,
            });
            continue;
        }
        match scalar_vector_operation(function, instruction) {
            Some(operation) => operations.push(operation),
            None if matches!(
                instruction.kind,
                KirInstructionKind::ConstInt { .. }
                    | KirInstructionKind::ConstFloat { .. }
                    | KirInstructionKind::Copy { .. }
            ) => {}
            None => return Err("vector-loop-contains-unsupported-operation".to_string()),
        }
    }
    if let Some(diamond) = &shape.diamond {
        let selected = function
            .blocks
            .iter()
            .find(|block| block.id == diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .and_then(|param| param.type_node.as_scalar())
            .and_then(lane_type)
            .ok_or_else(|| "vector-diamond-selected-type-is-unsupported".to_string())?;
        operations.push(VectorCandidateOperation {
            scalar: diamond.condition_instruction,
            operation: KirProfileOperation::Select,
            lane_type: selected,
            result_lane_type: selected,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        });
    }
    if operations.is_empty()
        || (reduction.is_none()
            && !accesses
                .accesses
                .iter()
                .any(|access| access.kind == super::LoopMemoryAccessKind::Write))
    {
        return Err("vector-loop-has-no-profitable-store-computation".to_string());
    }
    // Plan records use stable scalar identity ordering. The materializer still
    // walks source instructions to preserve per-lane operation order.
    operations.sort_by_key(|operation| (operation.scalar, operation.operation));
    let operation_lanes = operations
        .iter()
        .flat_map(|operation| [operation.lane_type, operation.result_lane_type])
        .collect::<BTreeSet<_>>();
    if !access_lanes.is_subset(&operation_lanes) {
        return Err("vector-loop-access-lanes-are-not-covered-by-operations".to_string());
    }

    let splat_inputs = vector_splat_inputs(
        function,
        &shape.scalar_blocks,
        &operations,
        &accesses.accesses,
        shape.diamond.as_ref(),
        reduction.as_ref(),
    );
    if !splat_inputs.is_empty() {
        let varying_values = iteration_varying_values(
            function,
            descriptor.header,
            &shape.scalar_blocks,
            induction.value,
            induction_update_value,
        )
        .ok_or_else(|| "vector-loop-iteration-dependence-analysis-incomplete".to_string())?;
        if splat_inputs
            .iter()
            .any(|(value, _)| varying_values.contains(value))
        {
            return Err("vector-loop-splats-iteration-varying-value".to_string());
        }
    }
    let needs_splat = !splat_inputs.is_empty()
        || wasm_affine.as_ref().is_some_and(|affine| {
            affine
                .accesses
                .iter()
                .any(|access| matches!(access.shape, WasmAffineShape::Broadcast { .. }))
        });

    let legal_vfs = if let Some(affine) = wasm_affine.as_ref() {
        [2_u16]
            .into_iter()
            .filter(|vf| {
                profile_supports_wasm_affine_candidate(
                    &state.module().profile,
                    &operations,
                    &accesses.accesses,
                    affine,
                    &splat_inputs,
                ) && *vf == 2
            })
            .collect::<Vec<_>>()
    } else {
        [2_u16, 4, 8, 16]
            .into_iter()
            .filter(|vf| {
                profile_supports_candidate(
                    &state.module().profile,
                    *vf,
                    &operations,
                    &accesses.accesses,
                    needs_splat,
                    version_predicate.is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    if legal_vfs.is_empty() {
        return Err("vector-loop-target-profile-is-unavailable".to_string());
    }
    let maximum_uf = state.module().profile.maximum_interleave_factor().min(4);
    let interleavable = shape.diamond.is_none() && reduction.is_none();
    let wasm_affine_closed = wasm_affine.as_ref().is_some_and(|affine| {
        wasm_affine_source_is_closed(
            function,
            descriptor,
            induction.value,
            induction_update,
            affine,
            &operations,
            &accesses.accesses,
        )
    });
    if wasm_affine.is_some() && !wasm_affine_closed {
        return Err("wasm-affine-source-dataflow-is-not-closed".to_string());
    }
    let wasm_affine_interleave = wasm_simd128_consumer
        && interleavable
        && shape.scalar_blocks.len() == 1
        && wasm_affine_closed;
    let legal_ufs = if wasm_simd128_consumer {
        if wasm_affine_interleave {
            [1_u8, 2, 4]
                .into_iter()
                .filter(|uf| *uf <= maximum_uf)
                .collect::<Vec<_>>()
        } else {
            vec![1]
        }
    } else if wasm_affine.is_some() {
        vec![1]
    } else {
        [1_u8, 2, 4]
            .into_iter()
            .filter(|uf| *uf <= maximum_uf && (*uf == 1 || interleavable))
            .collect::<Vec<_>>()
    };
    let mut candidates = Vec::new();
    let mut profitability_error = None;
    for vf in legal_vfs {
        for &uf in &legal_ufs {
            let key = CandidateKey::LoopFrontier {
                function: function.id,
                loop_id: descriptor.id,
                kind: LoopCandidateKind::LoopSimd,
                variant: LoopCandidateVariant::Scalar,
                vf,
                uf,
            };
            let (predicted_cost, minimum_trip) = match candidate_cost_and_threshold(
                &state.module().profile,
                (function, descriptor),
                (vf, uf),
                CandidateCostModelInput {
                    operations: &operations,
                    accesses: &accesses.accesses,
                    splat_inputs: &splat_inputs,
                    version_predicate: version_predicate.as_ref(),
                    wasm_affine: wasm_affine.as_ref(),
                },
            ) {
                Ok(result) => result,
                Err(error)
                    if error == "vector-chunk-benefit-not-met"
                        || error == "vector-profitability-threshold-not-met"
                        || error == "vector-exact-target-floor-not-met" =>
                {
                    profitability_error = Some(error.clone());
                    cost_failures.push(VectorizationCostFailure {
                        key,
                        header: descriptor.header,
                        reason: if error == "vector-chunk-benefit-not-met"
                            || error == "vector-exact-target-floor-not-met"
                            || matches!(descriptor.trip_count, LoopTripCount::Exact { .. })
                        {
                            "insufficient-benefit".to_string()
                        } else {
                            "tail-cost".to_string()
                        },
                    });
                    continue;
                }
                Err(error) => {
                    profitability_error = Some(error);
                    cost_failures.push(VectorizationCostFailure {
                        key,
                        header: descriptor.header,
                        reason: "target-cost".to_string(),
                    });
                    continue;
                }
            };
            candidates.push(VectorizationCandidate {
                key,
                function: function.id,
                loop_id: descriptor.id,
                preheader,
                header: descriptor.header,
                body,
                latch: shape.latch,
                exit,
                scalar_blocks: shape.scalar_blocks.clone(),
                diamond: shape.diamond.clone(),
                reduction: reduction.clone(),
                induction: induction.value,
                bound: induction.bound,
                induction_update,
                vf,
                uf,
                minimum_trip,
                operations: operations.clone(),
                accesses: accesses.accesses.clone(),
                wasm_affine: wasm_affine.clone(),
                version_predicate: version_predicate.clone(),
                predicted_cost,
            });
        }
    }
    if candidates.is_empty() {
        return Err(profitability_error
            .unwrap_or_else(|| "vector-profitability-threshold-not-met".to_string()));
    }
    Ok(candidates)
}

fn discover_wasm_affine_candidate(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    accesses: &super::LoopAccessAnalysis,
    facts: Option<&crate::FactArena>,
) -> Option<WasmAffineCandidate> {
    if descriptor.blocks.len() != 2
        || accesses.accesses.is_empty()
        || !accesses.rejected_instructions.is_empty()
    {
        return None;
    }
    let induction = descriptor.induction.as_ref()?;
    let preheader = descriptor.preheader?;
    let induction_local = loop_body_value_for_header_value(function, descriptor, induction.value)?;
    if induction.type_node != IntegerType::U32
        || induction.start != BigInt::from(0)
        || induction.step != BigInt::from(1)
    {
        return None;
    }
    let dominators = crate::compute_kir_dominators(function);
    let mut candidate_accesses = Vec::with_capacity(accesses.accesses.len());
    let mut setup = BTreeSet::new();

    for access in &accesses.accesses {
        if !access.slice_base
            || access.element_bytes != 8
            || access.element_type != MirType::Primitive(MirPrimitiveTypeName::F64)
            || access.trip_start != BigInt::from(0)
            || access.trip_bound != induction.bound
            || !access.legacy_projection_exact
        {
            return None;
        }
        let instruction = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == access.instruction)?;
        let (slice, index, kind) = match &instruction.kind {
            KirInstructionKind::Load { place } => match place.as_ref() {
                KirPlace::SliceIndex {
                    slice,
                    index,
                    type_node,
                    ..
                } if *type_node == MirType::Primitive(MirPrimitiveTypeName::F64) => {
                    (*slice, *index, super::LoopMemoryAccessKind::Read)
                }
                _ => return None,
            },
            KirInstructionKind::Store { place, .. } => match place.as_ref() {
                KirPlace::SliceIndex {
                    slice,
                    index,
                    type_node,
                    ..
                } if *type_node == MirType::Primitive(MirPrimitiveTypeName::F64) => {
                    (*slice, *index, super::LoopMemoryAccessKind::Write)
                }
                _ => return None,
            },
            _ => return None,
        };
        if kind != access.kind || !is_u32_value(function, index) {
            return None;
        }
        let source_slice = loop_preheader_value_for_body_value(function, descriptor, slice)?;

        let affine_shape = if access.coefficient == BigInt::from(1)
            && access.bias == BigInt::from(0)
        {
            match access.invariant_offset {
                Some(offset)
                    if is_preheader_u32_value(
                        function,
                        descriptor,
                        &dominators,
                        preheader,
                        offset,
                    ) && loop_body_value_for_invariant(function, descriptor, offset)
                        .and_then(|offset_local| {
                            address_add_definition(
                                function,
                                descriptor,
                                index,
                                induction_local,
                                offset_local,
                            )
                        })
                        .is_some() =>
                {
                    let offset_local = loop_body_value_for_invariant(function, descriptor, offset)?;
                    setup.insert(address_add_definition(
                        function,
                        descriptor,
                        index,
                        induction_local,
                        offset_local,
                    )?);
                    WasmAffineShape::Contiguous {
                        offset: Some(offset),
                    }
                }
                Some(_) => return None,
                None if index == induction_local => WasmAffineShape::Contiguous { offset: None },
                None => return None,
            }
        } else if access.coefficient == BigInt::from(0)
            && access.bias == BigInt::from(0)
            && kind == super::LoopMemoryAccessKind::Read
        {
            match access.invariant_offset {
                Some(invariant)
                    if loop_body_value_for_invariant(function, descriptor, invariant)
                        == Some(index)
                        && is_preheader_u32_value(
                            function,
                            descriptor,
                            &dominators,
                            preheader,
                            invariant,
                        ) =>
                {
                    WasmAffineShape::Broadcast { index: invariant }
                }
                Some(_) => return None,
                None if value_integer_constant(function, index) == Some(BigInt::from(0)) => {
                    WasmAffineShape::Broadcast { index }
                }
                None => return None,
            }
        } else {
            return None;
        };

        match (&affine_shape, kind) {
            (WasmAffineShape::Contiguous { .. }, super::LoopMemoryAccessKind::Read) => {}
            (WasmAffineShape::Broadcast { .. }, super::LoopMemoryAccessKind::Read) => {}
            (WasmAffineShape::Contiguous { .. }, super::LoopMemoryAccessKind::Write) => {}
            (WasmAffineShape::Broadcast { .. }, super::LoopMemoryAccessKind::Write) => {
                return None;
            }
        }
        candidate_accesses.push(WasmAffineAccessShape {
            instruction: access.instruction,
            slice: source_slice,
            kind,
            shape: affine_shape,
        });
    }

    if !candidate_accesses
        .iter()
        .any(|access| access.kind == super::LoopMemoryAccessKind::Write)
    {
        return None;
    }
    let covered_accesses = candidate_accesses
        .iter()
        .map(|access| access.instruction)
        .collect::<BTreeSet<_>>();
    for setup_id in &setup {
        let definition = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == *setup_id)?;
        for result in &definition.results {
            let value = result.value;
            let mut saw_use = false;
            for instruction in function.blocks.iter().flat_map(|block| &block.instructions) {
                if !instruction_uses_value(instruction, value) {
                    continue;
                }
                let valid_index_use = covered_accesses.contains(&instruction.id)
                    && matches!(
                        &instruction.kind,
                        KirInstructionKind::Load { place }
                            if matches!(place.as_ref(), KirPlace::SliceIndex { index, .. } if *index == value)
                    )
                    || covered_accesses.contains(&instruction.id)
                        && matches!(
                            &instruction.kind,
                            KirInstructionKind::Store { place, .. }
                                if matches!(place.as_ref(), KirPlace::SliceIndex { index, .. } if *index == value)
                        );
                if !valid_index_use {
                    return None;
                }
                saw_use = true;
            }
            for block in &function.blocks {
                if terminator_uses_value(&block.terminator, value) {
                    return None;
                }
            }
            if !saw_use {
                return None;
            }
        }
    }

    let mut ranges = BTreeSet::new();
    for access in &candidate_accesses {
        let affine = accesses
            .accesses
            .iter()
            .find(|source| source.instruction == access.instruction)?;
        let requirement = match access.shape {
            WasmAffineShape::Contiguous { offset } => WasmSliceRangeRequirement {
                slice: access.slice,
                start: offset,
                count: WasmRangeCount::TripBound(induction.bound),
                element_bytes: affine.element_bytes,
            },
            WasmAffineShape::Broadcast { index } => WasmSliceRangeRequirement {
                slice: access.slice,
                start: (value_integer_constant(function, index) != Some(BigInt::from(0)))
                    .then_some(index),
                count: WasmRangeCount::One,
                element_bytes: affine.element_bytes,
            },
        };
        ranges.insert(requirement);
    }
    let trip_ranges = ranges
        .iter()
        .filter(|range| matches!(range.count, WasmRangeCount::TripBound(_)))
        .copied()
        .collect::<BTreeSet<_>>();
    ranges.retain(|range| {
        !matches!(range.count, WasmRangeCount::One)
            || !trip_ranges.iter().any(|trip| {
                trip.slice == range.slice
                    && trip.start == range.start
                    && trip.element_bytes == range.element_bytes
            })
    });
    if ranges.is_empty() || ranges.len() > 3 {
        return None;
    }
    if !wasm_affine_dependences_are_legal(function, accesses, &candidate_accesses, &ranges, facts) {
        return None;
    }
    let address_setup = setup.into_iter().collect::<Vec<_>>();
    if address_setup.len() > 128
        || !address_setup.iter().all(|id| {
            function
                .blocks
                .iter()
                .filter(|block| descriptor.blocks.contains(&block.id))
                .flat_map(|block| &block.instructions)
                .any(|instruction| instruction.id == *id)
        })
    {
        return None;
    }
    Some(WasmAffineCandidate {
        accesses: candidate_accesses,
        scalar_address_setup: address_setup,
        range_requirements: ranges.into_iter().collect(),
    })
}

fn discover_wasm_stencil_affine_candidate(
    sources: &[crate::WasmStencilSource],
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
) -> Option<(WasmAffineCandidate, u32)> {
    let source = sources
        .iter()
        .find(|source| source.function == function.id && source.header == descriptor.header)?;
    let source_slice = |id| {
        let instruction = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == id)?;
        let place = match &instruction.kind {
            KirInstructionKind::Load { place } | KirInstructionKind::Store { place, .. } => place,
            _ => return None,
        };
        let KirPlace::SliceIndex { slice, .. } = place.as_ref() else {
            return None;
        };
        loop_preheader_value_for_body_value(function, descriptor, *slice)
    };
    let mut accesses = source
        .loads
        .iter()
        .map(|load| {
            Some(WasmAffineAccessShape {
                instruction: load.instruction,
                slice: source_slice(load.instruction)?,
                kind: super::LoopMemoryAccessKind::Read,
                shape: WasmAffineShape::Contiguous {
                    offset: Some(load.origin),
                },
            })
        })
        .collect::<Option<Vec<_>>>()?;
    accesses.push(WasmAffineAccessShape {
        instruction: source.store,
        slice: source_slice(source.store)?,
        kind: super::LoopMemoryAccessKind::Write,
        shape: WasmAffineShape::Contiguous {
            offset: Some(source.store_origin),
        },
    });
    let ranges = source
        .ranges
        .iter()
        .map(|range| WasmSliceRangeRequirement {
            slice: range.slice,
            start: range.start,
            element_bytes: range.element_bytes,
            count: match range.count {
                crate::StencilRangeCount::Width => WasmRangeCount::Invariant(source.width),
                crate::StencilRangeCount::ThreeWidths => WasmRangeCount::ScaledInvariant {
                    value: source.width,
                    scale: 3,
                },
                crate::StencilRangeCount::InteriorTrip => WasmRangeCount::TripBound(source.bound),
            },
        })
        .collect();
    Some((
        WasmAffineCandidate {
            accesses,
            scalar_address_setup: source.scalar_address_setup.clone(),
            range_requirements: ranges,
        },
        source.minimum_trip,
    ))
}

fn wasm_affine_guarded_span_coverage(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    induction: crate::ValueId,
    bound: crate::ValueId,
    minimum_trip: u32,
    affine: &WasmAffineCandidate,
    accesses: &[AffineMemoryAccess],
) -> Option<crate::GuardedSpanCoverage> {
    let preheader = descriptor.preheader?;
    let body = descriptor.latch?;
    let body_induction = loop_body_value_for_header_value(function, descriptor, induction)?;
    let coverage = crate::verify_guarded_span_coverage(
        function,
        preheader,
        descriptor.header,
        body,
        induction,
        body_induction,
        bound,
        minimum_trip,
        &affine.range_requirements,
    )
    .ok()?;
    let expected = accesses
        .iter()
        .map(|access| access.instruction)
        .collect::<BTreeSet<_>>();
    let covered = coverage.coverage.keys().copied().collect::<BTreeSet<_>>();
    if expected != covered
        || affine
            .accesses
            .iter()
            .map(|access| access.instruction)
            .collect::<BTreeSet<_>>()
            != expected
    {
        return None;
    }
    Some(coverage)
}

fn wasm_affine_dependences_are_legal(
    function: &crate::KirFunction,
    analysis: &super::LoopAccessAnalysis,
    shapes: &[WasmAffineAccessShape],
    ranges: &BTreeSet<WasmSliceRangeRequirement>,
    facts: Option<&crate::FactArena>,
) -> bool {
    if analysis.accesses.is_empty() || analysis.accesses.len() > 128 {
        return false;
    }
    let shapes_by_id = shapes
        .iter()
        .map(|shape| (shape.instruction, shape))
        .collect::<BTreeMap<_, _>>();
    if shapes_by_id.len() != analysis.accesses.len() {
        return false;
    }
    let Some(regions) = analyze_regions(function, facts).ok() else {
        return false;
    };
    let no_wrap = |access: &AffineMemoryAccess| {
        if access.index_no_wrap {
            return true;
        }
        let Some(shape) = shapes_by_id.get(&access.instruction) else {
            return false;
        };
        match shape.shape {
            WasmAffineShape::Contiguous {
                offset: Some(offset),
            } => ranges.iter().any(|range| {
                range.slice == shape.slice
                    && range.start == Some(offset)
                    && range.count == WasmRangeCount::TripBound(access.trip_bound)
                    && range.element_bytes == access.element_bytes
            }),
            WasmAffineShape::Contiguous { offset: None } | WasmAffineShape::Broadcast { .. } => {
                false
            }
        }
    };
    let wrap_facts = |left: &AffineMemoryAccess, right: &AffineMemoryAccess| {
        let mut wrap = DependenceWrapFacts::from_accesses(left, right);
        if no_wrap(left) {
            wrap.left = IndexWrapProof::ProvenNoWrap;
        }
        if no_wrap(right) {
            wrap.right = IndexWrapProof::ProvenNoWrap;
        }
        wrap
    };
    let query = crate::optimizer::vector_verify_common::query_memory_access_pair;
    let safe = crate::optimizer::vector_verify_common::memory_dependence_is_safe;
    for write in analysis
        .accesses
        .iter()
        .filter(|access| access.kind == super::LoopMemoryAccessKind::Write)
    {
        let Some(shape) = shapes_by_id.get(&write.instruction) else {
            return false;
        };
        if !matches!(shape.shape, WasmAffineShape::Contiguous { .. })
            || !safe(&query(
                write,
                write,
                AliasKind::MustAlias,
                wrap_facts(write, write),
            ))
        {
            return false;
        }
    }
    for (left_index, left) in analysis.accesses.iter().enumerate() {
        for right in analysis.accesses.iter().skip(left_index + 1) {
            if left.kind == super::LoopMemoryAccessKind::Read
                && right.kind == super::LoopMemoryAccessKind::Read
            {
                continue;
            }
            let alias = if left.region == right.region {
                AliasKind::MustAlias
            } else {
                query_alias(&regions, left.region, right.region).kind
            };
            if alias == AliasKind::NoAlias
                && query_alias(&regions, left.region, right.region)
                    .fact
                    .is_none()
            {
                return false;
            }
            // Candidate discovery treats a MayAlias pair as conditionally
            // disjoint here. The main loop legality pass must then produce
            // the exact runtime interval predicate before this candidate can
            // be materialized; an unavailable guard rejects it there.
            let checked_alias = if alias == AliasKind::MayAlias {
                AliasKind::NoAlias
            } else {
                alias
            };
            let result = query(left, right, checked_alias, wrap_facts(left, right));
            if !safe(&result) {
                return false;
            }
            for (broadcast, peer) in [(left, right), (right, left)] {
                if !matches!(
                    shapes_by_id
                        .get(&broadcast.instruction)
                        .map(|shape| &shape.shape),
                    Some(WasmAffineShape::Broadcast { .. })
                ) || peer.kind != super::LoopMemoryAccessKind::Write
                {
                    continue;
                }
                if checked_alias != AliasKind::NoAlias
                    || !result
                        .dependences
                        .iter()
                        .all(|dependence| dependence.relation == DependenceRelation::Independent)
                {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn wasm_affine_source_is_closed(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    induction: crate::ValueId,
    induction_update: InstructionId,
    affine: &WasmAffineCandidate,
    operations: &[VectorCandidateOperation],
    accesses: &[AffineMemoryAccess],
) -> bool {
    let header_id = descriptor.header;
    let Some(body_id) = descriptor.latch else {
        return false;
    };
    let Some(body) = function.blocks.iter().find(|block| block.id == body_id) else {
        return false;
    };
    let dead_affine_scalars = wasm_affine_dead_scalar_instructions(function, body_id);
    if !wasm_affine_loop_state_is_forwarded(function, header_id, body_id, induction)
        || affine.accesses.len() != accesses.len()
        || operations.is_empty()
        || !accesses
            .iter()
            .any(|access| access.kind == super::LoopMemoryAccessKind::Write)
    {
        return false;
    }
    let address_ids = affine
        .accesses
        .iter()
        .map(|access| access.instruction)
        .collect::<BTreeSet<_>>();
    let setup_ids = affine
        .scalar_address_setup
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let operation_ids = operations
        .iter()
        .map(|operation| operation.scalar)
        .collect::<BTreeSet<_>>();
    if address_ids.len() != affine.accesses.len()
        || setup_ids.len() != affine.scalar_address_setup.len()
        || operation_ids.len() != operations.len()
        || address_ids.iter().any(|id| operation_ids.contains(id))
        || address_ids.iter().any(|id| setup_ids.contains(id))
        || operation_ids.iter().any(|id| setup_ids.contains(id))
        || accesses
            .iter()
            .map(|access| access.instruction)
            .collect::<BTreeSet<_>>()
            != address_ids
    {
        return false;
    }
    let Some(body_induction) = loop_body_value_for_header_value(function, descriptor, induction)
    else {
        return false;
    };
    let access_by_id = accesses
        .iter()
        .map(|access| (access.instruction, access))
        .collect::<BTreeMap<_, _>>();
    let affine_by_id = affine
        .accesses
        .iter()
        .map(|access| (access.instruction, access))
        .collect::<BTreeMap<_, _>>();
    let operation_by_id = operations
        .iter()
        .map(|operation| (operation.scalar, operation))
        .collect::<BTreeMap<_, _>>();
    let vectorizable_values = accesses
        .iter()
        .filter(|access| access.kind == super::LoopMemoryAccessKind::Read)
        .filter_map(|access| {
            function
                .blocks
                .iter()
                .flat_map(|block| &block.instructions)
                .find(|instruction| instruction.id == access.instruction)
                .and_then(|instruction| instruction.results.first())
                .map(|result| result.value)
        })
        .chain(operations.iter().filter_map(|operation| {
            function
                .blocks
                .iter()
                .flat_map(|block| &block.instructions)
                .find(|instruction| instruction.id == operation.scalar)
                .and_then(|instruction| instruction.results.first())
                .map(|result| result.value)
        }))
        .collect::<BTreeSet<_>>();
    let Some(preheader_id) = descriptor.preheader else {
        return false;
    };
    let dominators = crate::compute_kir_dominators(function);
    let mut available = function
        .params
        .iter()
        .map(|param| param.value)
        .collect::<BTreeSet<_>>();
    for block in &function.blocks {
        if block.id == header_id {
            available.extend(block.params.iter().map(|param| param.value));
        } else if block.id != body_id && dominators.dominates(block.id, preheader_id) {
            available.extend(block.params.iter().map(|param| param.value));
            available.extend(
                block
                    .instructions
                    .iter()
                    .flat_map(|instruction| instruction.results.iter().map(|result| result.value)),
            );
        }
    }
    available.extend(body.params.iter().map(|param| param.value));
    let mut seen_operations = Vec::new();
    for instruction in &body.instructions {
        if dead_affine_scalars.contains(&instruction.id) {
            continue;
        }
        let mut operands_available = true;
        crate::optimizer::analysis::visit_instruction_uses(instruction, &mut |value| {
            operands_available &= available.contains(&value);
        });
        if !operands_available {
            return false;
        }
        let valid = if instruction.id == induction_update {
            instruction.memory.is_none()
                && instruction.effect.is_none()
                && matches!(
                    instruction.kind,
                    KirInstructionKind::Binary {
                        op: MirBinaryOp::Add,
                        semantics: KirArithmeticSemantics::Modular,
                        ..
                    }
                )
        } else if let Some(source_access) = access_by_id.get(&instruction.id) {
            let Some(affine_access) = affine_by_id.get(&instruction.id) else {
                return false;
            };
            let (place, kind) = match &instruction.kind {
                KirInstructionKind::Load { place } => {
                    (place.as_ref(), super::LoopMemoryAccessKind::Read)
                }
                KirInstructionKind::Store { place, .. } => {
                    (place.as_ref(), super::LoopMemoryAccessKind::Write)
                }
                _ => return false,
            };
            let KirPlace::SliceIndex {
                slice,
                index,
                type_node,
                ..
            } = place
            else {
                return false;
            };
            let Some(source_slice) =
                loop_preheader_value_for_body_value(function, descriptor, *slice)
            else {
                return false;
            };
            let address_matches = match affine_access.shape {
                WasmAffineShape::Contiguous { offset: None } => *index == body_induction,
                WasmAffineShape::Contiguous {
                    offset: Some(offset),
                } => {
                    let offset = loop_body_value_for_invariant(function, descriptor, offset)
                        .unwrap_or(offset);
                    setup_ids.iter().any(|setup_id| {
                        function
                            .blocks
                            .iter()
                            .flat_map(|block| &block.instructions)
                            .find(|setup| setup.id == *setup_id)
                            .is_some_and(|setup| {
                                setup.results.iter().any(|result| result.value == *index)
                                    && address_add_definition(
                                        function,
                                        descriptor,
                                        *index,
                                        body_induction,
                                        offset,
                                    ) == Some(*setup_id)
                            })
                    })
                }
                WasmAffineShape::Broadcast { index: invariant } => {
                    loop_preheader_value_for_body_value(function, descriptor, *index)
                        .unwrap_or(*index)
                        == invariant
                }
            };
            kind == source_access.kind
                && source_slice == affine_access.slice
                && type_node == &MirType::Primitive(MirPrimitiveTypeName::F64)
                && source_access.element_bytes == 8
                && instruction.memory.is_some()
                && address_matches
        } else if let Some(operation) = operation_by_id.get(&instruction.id) {
            let Some(reconstructed) = scalar_vector_operation(function, instruction) else {
                return false;
            };
            seen_operations.push(instruction.id);
            instruction.memory.is_none()
                && instruction.effect.is_none()
                && reconstructed == **operation
        } else if setup_ids.contains(&instruction.id) {
            instruction.memory.is_none()
                && instruction.effect.is_none()
                && matches!(
                    instruction.kind,
                    KirInstructionKind::Binary {
                        op: MirBinaryOp::Add,
                        semantics: KirArithmeticSemantics::Modular,
                        ..
                    }
                )
        } else {
            instruction.memory.is_none()
                && instruction.effect.is_none()
                && matches!(
                    instruction.kind,
                    KirInstructionKind::ConstInt { .. }
                        | KirInstructionKind::ConstFloat { .. }
                        | KirInstructionKind::ConstBool { .. }
                        | KirInstructionKind::Copy { .. }
                )
        };
        if !valid {
            return false;
        }
        if let KirInstructionKind::Store { value, .. } = &instruction.kind
            && !vectorizable_values.contains(&scalar_copy_root(function, *value))
        {
            return false;
        }
        available.extend(instruction.results.iter().map(|result| result.value));
    }
    seen_operations
        == operations
            .iter()
            .map(|operation| operation.scalar)
            .collect::<Vec<_>>()
        && affine.scalar_address_setup.iter().all(|id| {
            body.instructions
                .iter()
                .any(|instruction| instruction.id == *id)
        })
}

pub(crate) fn wasm_affine_dead_scalar_instructions(
    function: &crate::KirFunction,
    body_id: BlockId,
) -> BTreeSet<InstructionId> {
    let Some(body) = function.blocks.iter().find(|block| block.id == body_id) else {
        return BTreeSet::new();
    };
    if body.instructions.len() > MAX_WASM_AFFINE_LIVENESS_INSTRUCTIONS
        || body.params.len() > MAX_WASM_AFFINE_LIVENESS_VALUES
        || body.instructions.iter().any(|instruction| {
            matches!(
                instruction.kind,
                KirInstructionKind::Call { .. } | KirInstructionKind::RuntimeCall { .. }
            )
        })
    {
        return BTreeSet::new();
    }
    let definitions = body
        .instructions
        .iter()
        .flat_map(|instruction| {
            instruction
                .results
                .iter()
                .map(move |result| (result.value, instruction))
        })
        .collect::<BTreeMap<_, _>>();
    if definitions.len() > MAX_WASM_AFFINE_LIVENESS_VALUES {
        return BTreeSet::new();
    }
    let mut live_instructions = BTreeSet::new();
    let mut pending_values = Vec::new();
    let mut work_steps = 0_usize;
    let mut exhausted = false;
    for instruction in &body.instructions {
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
                if work_steps > MAX_WASM_AFFINE_LIVENESS_STEPS
                    || pending_values.len() >= MAX_WASM_AFFINE_LIVENESS_VALUES
                {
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
    let terminator_values = match &body.terminator {
        crate::KirTerminator::Return { value, .. } => value.iter().count(),
        crate::KirTerminator::Jump { edge } => edge.args.len(),
        crate::KirTerminator::Branch {
            then_edge,
            else_edge,
            ..
        } => 1_usize
            .saturating_add(then_edge.args.len())
            .saturating_add(else_edge.args.len()),
    };
    if terminator_values > MAX_WASM_AFFINE_LIVENESS_VALUES {
        return BTreeSet::new();
    }
    match &body.terminator {
        crate::KirTerminator::Return { value, .. } => pending_values.extend(value.iter().copied()),
        crate::KirTerminator::Jump { edge } => pending_values.extend(edge.args.iter().copied()),
        crate::KirTerminator::Branch {
            condition,
            then_edge,
            else_edge,
        } => {
            pending_values.push(*condition);
            pending_values.extend(then_edge.args.iter().copied());
            pending_values.extend(else_edge.args.iter().copied());
        }
    }
    if pending_values.len() > MAX_WASM_AFFINE_LIVENESS_VALUES {
        return BTreeSet::new();
    }
    while let Some(value) = pending_values.pop() {
        work_steps = work_steps.saturating_add(1);
        if work_steps > MAX_WASM_AFFINE_LIVENESS_STEPS {
            return BTreeSet::new();
        }
        let Some(instruction) = definitions.get(&value).copied() else {
            continue;
        };
        if live_instructions.insert(instruction.id) {
            crate::optimizer::analysis::visit_instruction_uses(instruction, &mut |operand| {
                work_steps = work_steps.saturating_add(1);
                if work_steps > MAX_WASM_AFFINE_LIVENESS_STEPS
                    || pending_values.len() >= MAX_WASM_AFFINE_LIVENESS_VALUES
                {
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
    body.instructions
        .iter()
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
                            semantics: KirArithmeticSemantics::Modular,
                            ..
                        }
                )
        })
        .map(|instruction| instruction.id)
        .collect()
}

pub(crate) fn wasm_affine_loop_state_is_forwarded(
    function: &crate::KirFunction,
    header_id: BlockId,
    body_id: BlockId,
    induction: crate::ValueId,
) -> bool {
    let Some(header) = function.blocks.iter().find(|block| block.id == header_id) else {
        return false;
    };
    let Some(body) = function.blocks.iter().find(|block| block.id == body_id) else {
        return false;
    };
    let crate::KirTerminator::Branch { then_edge, .. } = &header.terminator else {
        return false;
    };
    let crate::KirTerminator::Jump { edge: backedge } = &body.terminator else {
        return false;
    };
    let Some(induction_slot) = header
        .params
        .iter()
        .position(|param| param.value == induction)
    else {
        return false;
    };
    if then_edge.target != body_id
        || backedge.target != header_id
        || header.params.len() != body.params.len()
        || then_edge.args.len() != body.params.len()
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
            index == induction_slot
                || (then_edge.args[index] == header_param.value
                    && backedge.args[index] == body_param.value)
        })
}

fn is_u32_value(function: &crate::KirFunction, value: crate::ValueId) -> bool {
    value_type(function, value) == Some(&MirType::Primitive(MirPrimitiveTypeName::U32))
}

fn loop_body_value_for_header_value(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    value: crate::ValueId,
) -> Option<crate::ValueId> {
    let header = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header)?;
    let param_index = header
        .params
        .iter()
        .position(|param| param.value == value)?;
    let crate::KirTerminator::Branch { then_edge, .. } = &header.terminator else {
        return None;
    };
    let body = function
        .blocks
        .iter()
        .find(|block| block.id == then_edge.target && descriptor.blocks.contains(&block.id))?;
    let body_param_index = then_edge
        .args
        .iter()
        .position(|argument| *argument == value)
        .or_else(|| (param_index < then_edge.args.len()).then_some(param_index))?;
    let result = body.params.get(body_param_index)?.value;
    is_u32_value(function, result).then_some(result)
}

fn loop_preheader_value_for_body_value(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    value: crate::ValueId,
) -> Option<crate::ValueId> {
    let body = function
        .blocks
        .iter()
        .find(|block| block.id != descriptor.header && descriptor.blocks.contains(&block.id))?;
    let body_index = body.params.iter().position(|param| param.value == value)?;
    let header = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header)?;
    let crate::KirTerminator::Branch { then_edge, .. } = &header.terminator else {
        return None;
    };
    if then_edge.target != body.id {
        return None;
    }
    let header_value = *then_edge.args.get(body_index)?;
    let header_index = header
        .params
        .iter()
        .position(|param| param.value == header_value)?;
    let preheader = function
        .blocks
        .iter()
        .find(|block| Some(block.id) == descriptor.preheader)?;
    let crate::KirTerminator::Jump { edge } = &preheader.terminator else {
        return None;
    };
    (edge.target == descriptor.header)
        .then(|| edge.args.get(header_index).copied())
        .flatten()
}

fn loop_body_value_for_invariant(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    value: crate::ValueId,
) -> Option<crate::ValueId> {
    let preheader = function
        .blocks
        .iter()
        .find(|block| Some(block.id) == descriptor.preheader)?;
    let crate::KirTerminator::Jump { edge } = &preheader.terminator else {
        return None;
    };
    let header = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header && block.id == edge.target)?;
    if let Some(header_index) = edge.args.iter().position(|argument| *argument == value) {
        let header_value = header.params.get(header_index)?.value;
        return loop_body_value_for_header_value(function, descriptor, header_value);
    }

    // A value computed in an enclosing loop or this loop's preheader can
    // dominate the inner body without being threaded through its header
    // parameters. Preserve that complete SSA value for the range guard.
    let dominators = crate::compute_kir_dominators(function);
    let owner = function.blocks.iter().find_map(|block| {
        (block.params.iter().any(|param| param.value == value)
            || block.instructions.iter().any(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == value)
            }))
        .then_some(block.id)
    });
    owner
        .is_none_or(|block| {
            !descriptor.blocks.contains(&block) && dominators.dominates(block, preheader.id)
        })
        .then_some(value)
}

fn is_preheader_u32_value(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    dominators: &crate::KirDominators,
    preheader: BlockId,
    value: crate::ValueId,
) -> bool {
    if !is_u32_value(function, value) {
        return false;
    }
    let owner = function.blocks.iter().find_map(|block| {
        (block.params.iter().any(|param| param.value == value)
            || block.instructions.iter().any(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == value)
            }))
        .then_some(block.id)
    });
    owner.is_none_or(|block| {
        !descriptor.blocks.contains(&block) && dominators.dominates(block, preheader)
    })
}

fn address_add_definition(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    index: crate::ValueId,
    induction: crate::ValueId,
    offset: crate::ValueId,
) -> Option<InstructionId> {
    let (block, instruction) = function.blocks.iter().find_map(|block| {
        block
            .instructions
            .iter()
            .find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == index)
            })
            .map(|instruction| (block, instruction))
    })?;
    if !descriptor.blocks.contains(&block.id)
        || !is_u32_value(function, index)
        || !matches!(
            instruction.kind,
            KirInstructionKind::Binary {
                op: MirBinaryOp::Add,
                semantics: KirArithmeticSemantics::Modular,
                left,
                right,
            } if (left == induction && right == offset) || (left == offset && right == induction)
        )
    {
        return None;
    }
    Some(instruction.id)
}

fn value_integer_constant(function: &crate::KirFunction, value: crate::ValueId) -> Option<BigInt> {
    let instruction = function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == value)
        })?;
    match &instruction.kind {
        KirInstructionKind::ConstInt { value } => BigInt::parse_bytes(value.as_bytes(), 10),
        KirInstructionKind::Copy { value } => value_integer_constant(function, *value),
        _ => None,
    }
}

fn instruction_uses_value(instruction: &KirInstruction, value: crate::ValueId) -> bool {
    let mut found = false;
    super::visit_instruction_uses(instruction, &mut |used| found |= used == value);
    found
}

fn terminator_uses_value(terminator: &crate::KirTerminator, value: crate::ValueId) -> bool {
    match terminator {
        crate::KirTerminator::Return {
            value: returned, ..
        } => *returned == Some(value),
        crate::KirTerminator::Jump { edge } => edge.args.contains(&value),
        crate::KirTerminator::Branch {
            condition,
            then_edge,
            else_edge,
        } => {
            *condition == value
                || then_edge.args.contains(&value)
                || else_edge.args.contains(&value)
        }
    }
}

fn has_constant_call_bound(
    module: &crate::KirModule,
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
) -> bool {
    let Some(induction) = descriptor.induction.as_ref() else {
        return false;
    };
    let Some(parameter_index) = function
        .params
        .iter()
        .position(|parameter| parameter.value == induction.bound)
    else {
        return false;
    };
    let mut saw_call = false;
    for caller in &module.functions {
        for instruction in caller.blocks.iter().flat_map(|block| &block.instructions) {
            let KirInstructionKind::Call {
                function_name,
                args,
            } = &instruction.kind
            else {
                continue;
            };
            if function_name != &function.name {
                continue;
            }
            saw_call = true;
            let Some(argument) = args.get(parameter_index) else {
                return false;
            };
            if !is_constant_integer(caller, *argument, &mut BTreeSet::new()) {
                return false;
            }
        }
    }
    saw_call
}

fn is_constant_integer(
    function: &crate::KirFunction,
    value: crate::ValueId,
    active: &mut BTreeSet<crate::ValueId>,
) -> bool {
    if !active.insert(value) {
        return false;
    }
    let result = function
        .blocks
        .iter()
        .flat_map(|block| &block.instructions)
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == value)
        })
        .is_some_and(|instruction| match &instruction.kind {
            KirInstructionKind::ConstInt { .. } => true,
            KirInstructionKind::Copy { value } => is_constant_integer(function, *value, active),
            _ => false,
        });
    active.remove(&value);
    result
}

struct CandidateCostModelInput<'a> {
    operations: &'a [VectorCandidateOperation],
    accesses: &'a [AffineMemoryAccess],
    splat_inputs: &'a BTreeSet<(crate::ValueId, KirLaneType)>,
    version_predicate: Option<&'a super::TotalVersionPredicate>,
    wasm_affine: Option<&'a WasmAffineCandidate>,
}

fn candidate_cost_and_threshold(
    profile: &crate::KirTargetProfile,
    source: (&crate::KirFunction, &CanonicalLoopDescriptor),
    shape: (u16, u8),
    model: CandidateCostModelInput<'_>,
) -> Result<(KirCostEstimate, u32), String> {
    let (function, descriptor) = source;
    let (vf, uf) = shape;
    let CandidateCostModelInput {
        operations,
        accesses,
        splat_inputs,
        version_predicate,
        wasm_affine,
    } = model;
    let shared_broadcasts = if uf > 1 {
        wasm_affine
            .into_iter()
            .flat_map(|affine| &affine.accesses)
            .filter(|access| {
                matches!(access.shape, WasmAffineShape::Broadcast { .. })
                    && access.kind == super::LoopMemoryAccessKind::Read
            })
            .map(|access| access.instruction)
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    let lanes = u8::try_from(vf).map_err(|_| "vector VF exceeds cost schema".to_string())?;
    let mut scalar_iteration = 0_u64;
    let mut vector_lane_chunk = 0_u64;
    let mut shared_broadcast_setup_cost = 0_u64;
    let mut reduction_setup_cost = 0_u64;
    for operation in operations {
        let scalar_operation = match operation.operation {
            KirProfileOperation::ReduceAdd => KirProfileOperation::Add,
            KirProfileOperation::ReduceMultiply => KirProfileOperation::Multiply,
            operation => operation,
        };
        scalar_iteration = checked_vector_cost_add(
            scalar_iteration,
            u64::from(profile_cost(
                profile,
                KirCostKey {
                    operation: scalar_operation,
                    lane: operation.lane_type,
                    lanes: 1,
                    semantics: operation.semantics,
                    alignment: operation.alignment,
                },
            )?),
        )?;
        let persistent_add = super::super::vector_plan::uses_persistent_modular_i32_add(
            profile,
            vf,
            uf,
            operation.operation,
            operation.lane_type,
        );
        if persistent_add {
            // The preheader splat initializes the vector accumulator; the
            // loop-exit fold and scalar seed combine execute once per vector
            // path. Price each edge at its actual target operation cost.
            reduction_setup_cost = checked_vector_cost_add(
                reduction_setup_cost,
                u64::from(profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::ReduceAdd,
                        lane: operation.lane_type,
                        lanes,
                        semantics: operation.semantics,
                        alignment: operation.alignment,
                    },
                )?),
            )?;
            reduction_setup_cost = checked_vector_cost_add(
                reduction_setup_cost,
                u64::from(profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Splat,
                        lane: operation.lane_type,
                        lanes,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                )?),
            )?;
            reduction_setup_cost = checked_vector_cost_add(
                reduction_setup_cost,
                u64::from(profile_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Add,
                        lane: operation.lane_type,
                        lanes: 1,
                        semantics: operation.semantics,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                )?),
            )?;
            reduction_setup_cost = checked_vector_cost_add(
                reduction_setup_cost,
                u64::from(profile_control_cost(
                    profile,
                    KirCostKey {
                        operation: KirProfileOperation::Branch,
                        lane: KirLaneType::U32,
                        lanes: 1,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment: KirAlignmentClass::NotApplicable,
                    },
                )?),
            )?;
        }
        vector_lane_chunk = checked_vector_cost_add(
            vector_lane_chunk,
            u64::from(profile_cost(
                profile,
                KirCostKey {
                    operation: if persistent_add {
                        KirProfileOperation::Add
                    } else {
                        operation.operation
                    },
                    lane: operation.lane_type,
                    lanes,
                    semantics: operation.semantics,
                    alignment: operation.alignment,
                },
            )?),
        )?;
    }
    for access in accesses {
        let lane = lane_type(&access.element_type)
            .ok_or_else(|| "vector memory lane is unavailable to the cost model".to_string())?;
        let alignment = u16::try_from(access.element_bytes)
            .map(KirAlignmentClass::Bytes)
            .map_err(|_| "vector memory alignment exceeds the cost schema".to_string())?;
        let operation = if access.kind == super::LoopMemoryAccessKind::Read {
            KirProfileOperation::Load
        } else {
            KirProfileOperation::Store
        };
        scalar_iteration = checked_vector_cost_add(
            scalar_iteration,
            u64::from(profile_cost(
                profile,
                KirCostKey {
                    operation,
                    lane,
                    lanes: 1,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment,
                },
            )?),
        )?;
        let affine_shape = wasm_affine.and_then(|affine| {
            affine
                .accesses
                .iter()
                .find(|candidate| candidate.instruction == access.instruction)
        });
        if affine_shape
            .is_some_and(|candidate| matches!(candidate.shape, WasmAffineShape::Broadcast { .. }))
        {
            let scalar_load = profile_cost(
                profile,
                KirCostKey {
                    operation,
                    lane,
                    lanes: 1,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment,
                },
            )?;
            let splat = profile_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Splat,
                    lane,
                    lanes,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment: KirAlignmentClass::NotApplicable,
                },
            )?;
            if shared_broadcasts.contains(&access.instruction) {
                shared_broadcast_setup_cost = checked_vector_cost_add(
                    checked_vector_cost_add(shared_broadcast_setup_cost, u64::from(scalar_load))?,
                    u64::from(splat),
                )?;
            } else {
                vector_lane_chunk = checked_vector_cost_add(
                    checked_vector_cost_add(vector_lane_chunk, u64::from(scalar_load))?,
                    u64::from(splat),
                )?;
            }
        } else {
            vector_lane_chunk = checked_vector_cost_add(
                vector_lane_chunk,
                u64::from(profile_cost(
                    profile,
                    KirCostKey {
                        operation,
                        lane,
                        lanes,
                        semantics: KirCostSemantics::NotApplicable,
                        alignment,
                    },
                )?),
            )?;
        }
    }
    if let Some(affine) = wasm_affine {
        for _ in &affine.scalar_address_setup {
            let setup_cost = profile_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Add,
                    lane: KirLaneType::U32,
                    lanes: 1,
                    semantics: KirCostSemantics::Modular,
                    alignment: KirAlignmentClass::NotApplicable,
                },
            )?;
            scalar_iteration = checked_vector_cost_add(scalar_iteration, u64::from(setup_cost))?;
            vector_lane_chunk = checked_vector_cost_add(vector_lane_chunk, u64::from(setup_cost))?;
        }
    }
    let mut splat_cost = 0_u64;
    for (value, lane) in splat_inputs {
        let repetitions = if is_loop_local_scalar_constant(function, descriptor, *value) {
            u32::from(uf)
        } else {
            1
        };
        let cost = profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Splat,
                lane: *lane,
                lanes,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?;
        splat_cost = checked_vector_cost_add(
            splat_cost,
            checked_vector_cost_mul(u64::from(cost), u64::from(repetitions))?,
        )?;
    }

    let scalar_control = checked_vector_cost_add(
        checked_vector_cost_add(
            u64::from(profile_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Add,
                    lane: KirLaneType::U32,
                    lanes: 1,
                    semantics: KirCostSemantics::Modular,
                    alignment: KirAlignmentClass::NotApplicable,
                },
            )?),
            u64::from(profile_control_cost(
                profile,
                KirCostKey {
                    operation: KirProfileOperation::Compare,
                    lane: KirLaneType::U32,
                    lanes: 1,
                    semantics: KirCostSemantics::NotApplicable,
                    alignment: KirAlignmentClass::NotApplicable,
                },
            )?),
        )?,
        u64::from(profile_control_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Branch,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?),
    )?;
    scalar_iteration = checked_vector_cost_add(scalar_iteration, scalar_control)?;
    let vector_chunk = checked_vector_cost_add(
        checked_vector_cost_add(
            checked_vector_cost_add(
                checked_vector_cost_mul(vector_lane_chunk, u64::from(uf))?,
                shared_broadcast_setup_cost,
            )?,
            splat_cost,
        )?,
        scalar_control,
    )?;

    let predicate_base = checked_vector_cost_add(
        u64::from(profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Compare,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?),
        u64::from(profile_control_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Branch,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?),
    )?;
    let version_predicate_count = version_predicate.map_or(Ok(0_u64), |predicate| {
        u64::try_from(predicate.conjuncts.len())
            .map_err(|_| "vector-cost-outside-cost-schema".to_string())
    })?;
    let affine_predicate_count = wasm_affine.map_or(Ok(0_u64), |affine| {
        u64::try_from(affine.range_requirements.len())
            .map_err(|_| "vector-cost-outside-cost-schema".to_string())
    })?;
    let predicate_count = checked_vector_cost_add(version_predicate_count, affine_predicate_count)?;
    let predicate_cost = if predicate_count > 0 {
        let one = u64::from(profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::RuntimePredicate,
                lane: KirLaneType::U32,
                lanes,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?);
        checked_vector_cost_add(
            predicate_base,
            checked_vector_cost_mul(one, predicate_count)?,
        )?
    } else {
        predicate_base
    };
    let scaled_range_setup = if wasm_affine.is_some_and(|affine| {
        affine
            .range_requirements
            .iter()
            .any(|range| matches!(range.count, WasmRangeCount::ScaledInvariant { .. }))
    }) {
        u64::from(profile_cost(
            profile,
            KirCostKey {
                operation: KirProfileOperation::Multiply,
                lane: KirLaneType::U32,
                lanes: 1,
                semantics: KirCostSemantics::Modular,
                alignment: KirAlignmentClass::NotApplicable,
            },
        )?)
    } else {
        0
    };
    let predicate_cost = checked_vector_cost_add(
        checked_vector_cost_add(predicate_cost, reduction_setup_cost)?,
        scaled_range_setup,
    )?;
    let epilogue = u64::from(profile_control_cost(
        profile,
        KirCostKey {
            operation: KirProfileOperation::Branch,
            lane: KirLaneType::U32,
            lanes: 1,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        },
    )?);
    let chunk_width = u64::from(vf)
        .checked_mul(u64::from(uf))
        .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())?;
    let chunk_width_u32 =
        u32::try_from(chunk_width).map_err(|_| "vector-cost-outside-cost-schema".to_string())?;
    let scalar_chunk = checked_vector_cost_mul(scalar_iteration, chunk_width)?;
    if u128::from(vector_chunk).saturating_mul(100) >= u128::from(scalar_chunk).saturating_mul(80) {
        return Err("vector-chunk-benefit-not-met".to_string());
    }
    // x86 lowering needs four actual vector operations to amortize the explicit
    // KIR loop's control. One group already contains UF operations, so the
    // group floor must scale down with UF. AArch64 retains two complete groups.
    let minimum_groups = match profile.target_identity() {
        KirTargetIdentity::Native { triple } if triple.starts_with("x86_64-") => {
            4_u32.div_ceil(u32::from(uf))
        }
        _ => 2_u32,
    };
    if let LoopTripCount::Exact { iterations } = &descriptor.trip_count {
        let iterations = u32::try_from(*iterations)
            .map_err(|_| "vector-exact-trip-outside-cost-schema".to_string())?;
        let groups = iterations / chunk_width_u32;
        if groups < minimum_groups {
            return Err("vector-exact-target-floor-not-met".to_string());
        }
        let tail = iterations % chunk_width_u32;
        let cost_overflow = || "vector-exact-trip-outside-cost-schema".to_string();
        let scalar = u32::try_from(
            checked_vector_cost_mul(scalar_iteration, u64::from(iterations))
                .map_err(|_| cost_overflow())?,
        )
        .map_err(|_| cost_overflow())?;
        let transformed_body = u32::try_from(
            checked_vector_cost_mul(vector_chunk, u64::from(groups))
                .map_err(|_| cost_overflow())?,
        )
        .map_err(|_| cost_overflow())?;
        let tail_scalar = checked_vector_cost_mul(scalar_iteration, u64::from(tail))
            .map_err(|_| cost_overflow())?;
        let epilogue_cost = u32::try_from(
            checked_vector_cost_add(
                tail_scalar,
                checked_vector_cost_mul(epilogue, u64::from(tail != 0))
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
            return Err("vector-profitability-threshold-not-met".to_string());
        }
        return Ok((
            KirCostEstimate::new(scalar, transformed_body, predicate_cost, epilogue_cost),
            iterations,
        ));
    }
    let mut minimum_trip = None;
    for groups in minimum_groups..=1024 {
        let trip = groups
            .checked_mul(chunk_width_u32)
            .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())?;
        let vector_body = checked_vector_cost_mul(vector_chunk, u64::from(groups))?;
        let mut all_tails_profitable = true;
        for tail in 0..chunk_width_u32 {
            let iterations = trip
                .checked_add(tail)
                .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())?;
            let scalar = checked_vector_cost_mul(scalar_iteration, u64::from(iterations))?;
            let tail_scalar = checked_vector_cost_mul(scalar_iteration, u64::from(tail))?;
            let epilogue_cost = checked_vector_cost_mul(epilogue, u64::from(tail != 0))?;
            let transformed = checked_vector_cost_add(
                checked_vector_cost_add(
                    checked_vector_cost_add(vector_body, tail_scalar)?,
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
    let minimum_trip =
        minimum_trip.ok_or_else(|| "vector-profitability-threshold-not-met".to_string())?;
    let priced_tail = chunk_width_u32.saturating_sub(1);
    let priced_trip = minimum_trip
        .checked_add(priced_tail)
        .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())?;
    let priced_chunks = minimum_trip / chunk_width_u32;
    let cost_overflow = || "vector-cost-outside-cost-schema".to_string();
    let scalar = u32::try_from(checked_vector_cost_mul(
        scalar_iteration,
        u64::from(priced_trip),
    )?)
    .map_err(|_| cost_overflow())?;
    let transformed_body = u32::try_from(checked_vector_cost_mul(
        vector_chunk,
        u64::from(priced_chunks),
    )?)
    .map_err(|_| cost_overflow())?;
    let predicates = u32::try_from(predicate_cost).map_err(|_| cost_overflow())?;
    let epilogue_cost = u32::try_from(checked_vector_cost_add(
        checked_vector_cost_mul(scalar_iteration, u64::from(priced_tail))?,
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

fn checked_vector_cost_add(left: u64, right: u64) -> Result<u64, String> {
    left.checked_add(right)
        .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())
}

fn checked_vector_cost_mul(left: u64, right: u64) -> Result<u64, String> {
    left.checked_mul(right)
        .ok_or_else(|| "vector-cost-outside-cost-schema".to_string())
}

fn is_loop_local_scalar_constant(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
    value: crate::ValueId,
) -> bool {
    function.blocks.iter().any(|block| {
        descriptor.blocks.contains(&block.id)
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

fn profile_cost(profile: &crate::KirTargetProfile, key: KirCostKey) -> Result<u32, String> {
    match profile.operation_availability(&key) {
        Some(KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1 => {
            Ok(cost.cost)
        }
        _ => Err(format!("vector cost entry is unavailable: {key:?}")),
    }
}

fn profile_control_cost(profile: &crate::KirTargetProfile, key: KirCostKey) -> Result<u32, String> {
    match profile.operation_availability(&key) {
        Some(KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1 => {
            Ok(cost.cost)
        }
        Some(KirOperationAvailability::Unavailable)
            if key.operation == KirProfileOperation::Branch =>
        {
            // LLVM throughput models may report a zero-cost branch, which the
            // closed CK profile deliberately records as unavailable. Keep one
            // CK structural unit so loop control is never treated as free.
            Ok(1)
        }
        _ => Err(format!("vector control cost entry is unavailable: {key:?}")),
    }
}

#[derive(Debug, Clone)]
struct VectorLoopShape {
    preheader: BlockId,
    body: BlockId,
    latch: BlockId,
    exit: BlockId,
    scalar_blocks: Vec<BlockId>,
    diamond: Option<VectorDiamond>,
}

fn simple_shape(
    function: &crate::KirFunction,
    descriptor: &CanonicalLoopDescriptor,
) -> Option<VectorLoopShape> {
    if !descriptor.dedicated_exits || !descriptor.lcssa || descriptor.exits.len() != 1 {
        return None;
    }
    let preheader = descriptor.preheader?;
    let header = function
        .blocks
        .iter()
        .find(|block| block.id == descriptor.header)?;
    let preheader_block = function.blocks.iter().find(|block| block.id == preheader)?;
    let crate::KirTerminator::Jump { edge: entry } = &preheader_block.terminator else {
        return None;
    };
    let crate::KirTerminator::Branch {
        then_edge,
        else_edge,
        ..
    } = &header.terminator
    else {
        return None;
    };
    if entry.target != descriptor.header || else_edge.target != descriptor.exits[0] {
        return None;
    }
    let body = function
        .blocks
        .iter()
        .find(|block| block.id == then_edge.target)?;
    if descriptor.blocks.len() == 2 {
        let crate::KirTerminator::Jump { edge: latch } = &body.terminator else {
            return None;
        };
        return (descriptor.latch == Some(body.id) && latch.target == descriptor.header).then_some(
            VectorLoopShape {
                preheader,
                body: body.id,
                latch: body.id,
                exit: descriptor.exits[0],
                scalar_blocks: vec![body.id],
                diamond: None,
            },
        );
    }
    if descriptor.blocks.len() != 5 {
        return None;
    }
    let crate::KirTerminator::Branch {
        condition,
        then_edge: diamond_then,
        else_edge: diamond_else,
    } = &body.terminator
    else {
        return None;
    };
    let then_block = function
        .blocks
        .iter()
        .find(|block| block.id == diamond_then.target)?;
    let else_block = function
        .blocks
        .iter()
        .find(|block| block.id == diamond_else.target)?;
    let crate::KirTerminator::Jump { edge: then_merge } = &then_block.terminator else {
        return None;
    };
    let crate::KirTerminator::Jump { edge: else_merge } = &else_block.terminator else {
        return None;
    };
    if then_merge.target != else_merge.target {
        return None;
    }
    let merge = function
        .blocks
        .iter()
        .find(|block| block.id == then_merge.target)?;
    let crate::KirTerminator::Jump { edge: latch } = &merge.terminator else {
        return None;
    };
    if descriptor.latch != Some(merge.id)
        || latch.target != descriptor.header
        || then_merge.args.len() != merge.params.len()
        || else_merge.args.len() != merge.params.len()
        || [then_block, else_block].into_iter().any(|block| {
            block.instructions.iter().any(|instruction| {
                instruction.memory.is_some()
                    || instruction.effect.is_some()
                    || !matches!(
                        instruction.kind,
                        KirInstructionKind::ConstInt { .. }
                            | KirInstructionKind::ConstFloat { .. }
                            | KirInstructionKind::ConstBool { .. }
                            | KirInstructionKind::Copy { .. }
                            | KirInstructionKind::Binary { .. }
                            | KirInstructionKind::Unary { .. }
                            | KirInstructionKind::Compare { .. }
                            | KirInstructionKind::Cast { .. }
                    )
            })
        })
    {
        return None;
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
            incoming_source(then_block, diamond_then, **then_value)
                != incoming_source(else_block, diamond_else, **else_value)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let [selected_param_index] = varying.as_slice() else {
        return None;
    };
    merge
        .params
        .get(*selected_param_index)
        .and_then(|param| param.type_node.as_scalar())
        .and_then(lane_type)?;
    let condition_instruction = body
        .instructions
        .iter()
        .find(|instruction| {
            instruction
                .results
                .iter()
                .any(|result| result.value == *condition)
                && matches!(instruction.kind, KirInstructionKind::Compare { .. })
        })?
        .id;
    Some(VectorLoopShape {
        preheader,
        body: body.id,
        latch: merge.id,
        exit: descriptor.exits[0],
        scalar_blocks: vec![body.id, then_block.id, else_block.id, merge.id],
        diamond: Some(VectorDiamond {
            then_block: then_block.id,
            else_block: else_block.id,
            merge_block: merge.id,
            condition: *condition,
            condition_instruction,
            selected_param_index: *selected_param_index,
        }),
    })
}

fn scalar_vector_operation(
    function: &crate::KirFunction,
    instruction: &KirInstruction,
) -> Option<VectorCandidateOperation> {
    if let KirInstructionKind::Compare { left, right, .. } = instruction.kind {
        let left_lane = value_type(function, left).and_then(lane_type)?;
        if value_type(function, right).and_then(lane_type)? != left_lane {
            return None;
        }
        return Some(VectorCandidateOperation {
            scalar: instruction.id,
            operation: KirProfileOperation::Compare,
            lane_type: left_lane,
            result_lane_type: left_lane,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        });
    }
    let result_lane_type = instruction
        .results
        .first()
        .and_then(|result| result.type_node.as_scalar())
        .and_then(lane_type)?;
    let (operation, semantics, lane_type) = match instruction.kind {
        KirInstructionKind::Binary { op, semantics, .. } => (
            match op {
                MirBinaryOp::Add => KirProfileOperation::Add,
                MirBinaryOp::Sub => KirProfileOperation::Subtract,
                MirBinaryOp::Mul => KirProfileOperation::Multiply,
                MirBinaryOp::Div if semantics == KirArithmeticSemantics::StrictFloat => {
                    KirProfileOperation::Divide
                }
                MirBinaryOp::Div | MirBinaryOp::Mod => return None,
            },
            match semantics {
                KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                KirArithmeticSemantics::StrictFloat => KirCostSemantics::StrictFloat,
                KirArithmeticSemantics::Checked => return None,
            },
            result_lane_type,
        ),
        KirInstructionKind::Unary {
            op: MirUnaryOp::Neg,
            semantics,
            ..
        } => (
            KirProfileOperation::Negate,
            match semantics {
                KirArithmeticSemantics::Modular => KirCostSemantics::Modular,
                KirArithmeticSemantics::StrictFloat => KirCostSemantics::StrictFloat,
                KirArithmeticSemantics::Checked => return None,
            },
            result_lane_type,
        ),
        KirInstructionKind::Cast { op, value } => (
            match op {
                crate::MirCastOp::I32ToF64 | crate::MirCastOp::U32ToF64 => {
                    KirProfileOperation::Cast
                }
            },
            KirCostSemantics::NotApplicable,
            value_type(function, value).and_then(lane_type)?,
        ),
        _ => return None,
    };
    Some(VectorCandidateOperation {
        scalar: instruction.id,
        operation,
        lane_type,
        result_lane_type,
        semantics,
        alignment: KirAlignmentClass::NotApplicable,
    })
}

fn value_type(function: &crate::KirFunction, value: crate::ValueId) -> Option<&MirType> {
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

fn lane_type(type_node: &MirType) -> Option<KirLaneType> {
    match type_node {
        MirType::Primitive(MirPrimitiveTypeName::I32) => Some(KirLaneType::I32),
        MirType::Primitive(MirPrimitiveTypeName::I64) => Some(KirLaneType::I64),
        MirType::Primitive(MirPrimitiveTypeName::U32) => Some(KirLaneType::U32),
        MirType::Primitive(MirPrimitiveTypeName::U64) => Some(KirLaneType::U64),
        MirType::Primitive(MirPrimitiveTypeName::F64) => Some(KirLaneType::F64),
        _ => None,
    }
}

fn vector_splat_inputs(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    operations: &[VectorCandidateOperation],
    accesses: &[AffineMemoryAccess],
    diamond: Option<&VectorDiamond>,
    reduction: Option<&VectorReduction>,
) -> BTreeSet<(crate::ValueId, KirLaneType)> {
    let mut vectorized_values = BTreeSet::new();
    for access in accesses
        .iter()
        .filter(|access| access.kind == super::LoopMemoryAccessKind::Read)
    {
        if let Some(value) = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == access.instruction)
            .and_then(|instruction| instruction.results.first())
            .map(|result| result.value)
        {
            vectorized_values.insert(value);
        }
    }
    for operation in operations.iter().filter(|operation| {
        !matches!(
            operation.operation,
            KirProfileOperation::Select
                | KirProfileOperation::ReduceAdd
                | KirProfileOperation::ReduceMultiply
        )
    }) {
        if let Some(instruction) = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == operation.scalar)
        {
            vectorized_values.extend(instruction.results.iter().map(|result| result.value));
        }
    }
    if let Some(diamond) = diamond
        && let Some(value) = function
            .blocks
            .iter()
            .find(|block| block.id == diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .map(|param| param.value)
    {
        vectorized_values.insert(value);
    }

    let mut splats = BTreeSet::new();
    for operation in operations {
        if operation.operation == KirProfileOperation::Select {
            continue;
        }
        let Some(instruction) = scalar_blocks
            .iter()
            .filter_map(|id| function.blocks.iter().find(|block| block.id == *id))
            .flat_map(|block| &block.instructions)
            .find(|instruction| instruction.id == operation.scalar)
        else {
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
            match instruction.kind {
                KirInstructionKind::Binary { left, right, .. }
                | KirInstructionKind::Compare { left, right, .. } => vec![left, right],
                KirInstructionKind::Unary { operand, .. } => vec![operand],
                KirInstructionKind::Cast { value, .. } => vec![value],
                _ => Vec::new(),
            }
        };
        for operand in operands {
            let root = scalar_copy_root(function, operand);
            if !vectorized_values.contains(&root) {
                splats.insert((root, operation.lane_type));
            }
        }
    }
    if let Some(diamond) = diamond
        && let Some(lane) = function
            .blocks
            .iter()
            .find(|block| block.id == diamond.merge_block)
            .and_then(|block| block.params.get(diamond.selected_param_index))
            .and_then(|param| param.type_node.as_scalar())
            .and_then(lane_type)
    {
        for operand in diamond_select_arm_values(function, scalar_blocks, diamond) {
            let root = scalar_diamond_arm_root(function, scalar_blocks, diamond, operand);
            if !vectorized_values.contains(&root) {
                splats.insert((root, lane));
            }
        }
    }
    splats
}

// Follow the loop index through scalar operations and forwarded block arguments.
// A vectorized load uses the index for addressing only. Its lanes already supply
// distinct values, even when those values reach a diamond through block parameters.
fn iteration_varying_values(
    function: &crate::KirFunction,
    header_id: BlockId,
    scalar_blocks: &[BlockId],
    induction: crate::ValueId,
    next_induction: crate::ValueId,
) -> Option<BTreeSet<crate::ValueId>> {
    let mut varying = BTreeSet::from([induction, next_induction]);
    // The recognized shape is either a single body or a topologically
    // ordered diamond. Other carried state has already been checked.
    for id in std::iter::once(header_id).chain(scalar_blocks.iter().copied()) {
        let block = function.blocks.iter().find(|b| b.id == id)?;
        for instruction in &block.instructions {
            if instruction.results.is_empty()
                || matches!(instruction.kind, KirInstructionKind::Load { .. })
            {
                continue;
            }
            let mut depends_on_index = false;
            super::visit_instruction_uses(instruction, &mut |value| {
                depends_on_index |= varying.contains(&value);
            });
            if depends_on_index {
                varying.extend(instruction.results.iter().map(|result| result.value));
            }
        }
        let mut propagate = |edge: &crate::KirEdge| -> Option<()> {
            if scalar_blocks.contains(&edge.target) {
                let target = function.blocks.iter().find(|b| b.id == edge.target)?;
                if target.params.len() != edge.args.len() {
                    return None;
                }
                for (param, arg) in target.params.iter().zip(&edge.args) {
                    if varying.contains(arg) {
                        varying.insert(param.value);
                    }
                }
            }
            Some(())
        };
        match &block.terminator {
            crate::KirTerminator::Jump { edge } => propagate(edge)?,
            crate::KirTerminator::Branch {
                then_edge,
                else_edge,
                ..
            } => {
                propagate(then_edge)?;
                propagate(else_edge)?;
            }
            crate::KirTerminator::Return { .. } => return None,
        }
    }
    Some(varying)
}

fn vector_loop_state_is_forwarded(
    function: &crate::KirFunction,
    header: &crate::KirBlock,
    latch: &crate::KirBlock,
    induction: crate::ValueId,
    reduction: Option<&VectorReduction>,
) -> bool {
    let crate::KirTerminator::Jump { edge: backedge } = &latch.terminator else {
        return false;
    };
    let crate::KirTerminator::Branch { then_edge, .. } = &header.terminator else {
        return false;
    };
    if backedge.target != header.id || backedge.args.len() != header.params.len() {
        return false;
    }
    let mut carried = header.params.iter().enumerate().filter(|(_, param)| {
        param.value != induction && reduction.is_none_or(|r| r.header_value != param.value)
    });
    // The common straight-line case needs no whole-function forwarding index.
    if then_edge.target == latch.id
        && carried.clone().all(|(i, param)| {
            then_edge.args.get(i) == Some(&param.value)
                && latch
                    .params
                    .get(i)
                    .is_some_and(|p| p.value == backedge.args[i])
        })
    {
        return true;
    }
    let mut budget = AffineAnalysisBudget::for_function(function);
    let Some(forwarding) = ForwardingIndex::new(function, &mut budget) else {
        return false;
    };
    carried.all(|(i, param)| {
        forwarding_leaves_until(&forwarding, backedge.args[i], param.value, &mut budget)
            .ok()
            .flatten()
            .is_some_and(|leaves| leaves == BTreeSet::from([param.value]))
    })
}

fn diamond_select_arm_values(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    diamond: &VectorDiamond,
) -> Vec<crate::ValueId> {
    let Some(merge_block) = function
        .blocks
        .iter()
        .find(|block| block.id == diamond.merge_block)
    else {
        return Vec::new();
    };
    let Some(body) = scalar_blocks
        .first()
        .and_then(|id| function.blocks.iter().find(|block| block.id == *id))
    else {
        return Vec::new();
    };
    let crate::KirTerminator::Branch { .. } = &body.terminator else {
        return Vec::new();
    };
    let Some(then_block) = function
        .blocks
        .iter()
        .find(|block| block.id == diamond.then_block)
    else {
        return Vec::new();
    };
    let Some(else_block) = function
        .blocks
        .iter()
        .find(|block| block.id == diamond.else_block)
    else {
        return Vec::new();
    };
    let crate::KirTerminator::Jump { edge: then_merge } = &then_block.terminator else {
        return Vec::new();
    };
    let crate::KirTerminator::Jump { edge: else_merge } = &else_block.terminator else {
        return Vec::new();
    };
    if merge_block
        .params
        .get(diamond.selected_param_index)
        .is_none()
    {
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

fn scalar_diamond_arm_root(
    function: &crate::KirFunction,
    scalar_blocks: &[BlockId],
    diamond: &VectorDiamond,
    value: crate::ValueId,
) -> crate::ValueId {
    let mut value = value;
    let mut visited = BTreeSet::new();
    while visited.insert(value) {
        if let Some(source) = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find_map(|instruction| match instruction.kind {
                KirInstructionKind::Copy { value: source }
                    if instruction
                        .results
                        .iter()
                        .any(|result| result.value == value) =>
                {
                    Some(source)
                }
                _ => None,
            })
        {
            value = source;
            continue;
        }
        let Some((arm, index)) = [diamond.then_block, diamond.else_block]
            .into_iter()
            .find_map(|arm_id| {
                function
                    .blocks
                    .iter()
                    .find(|block| block.id == arm_id)
                    .and_then(|block| block.params.iter().position(|param| param.value == value))
                    .map(|index| (arm_id, index))
            })
        else {
            break;
        };
        let Some(body) = scalar_blocks
            .first()
            .and_then(|id| function.blocks.iter().find(|block| block.id == *id))
        else {
            break;
        };
        let crate::KirTerminator::Branch {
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

fn scalar_copy_root(function: &crate::KirFunction, value: crate::ValueId) -> crate::ValueId {
    let mut value = value;
    let mut visited = BTreeSet::new();
    while visited.insert(value) {
        let source = function
            .blocks
            .iter()
            .flat_map(|block| &block.instructions)
            .find(|instruction| {
                instruction
                    .results
                    .iter()
                    .any(|result| result.value == value)
            })
            .and_then(|instruction| match instruction.kind {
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

fn profile_supports_candidate(
    profile: &crate::KirTargetProfile,
    vf: u16,
    operations: &[VectorCandidateOperation],
    accesses: &[AffineMemoryAccess],
    needs_splat: bool,
    needs_runtime_predicate: bool,
) -> bool {
    let Ok(lanes) = u8::try_from(vf) else {
        return false;
    };
    let legal = |key: KirCostKey| {
        matches!(
            profile.operation_availability(&key),
            Some(KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1
        )
    };
    if operations.iter().any(|operation| {
        !legal(KirCostKey {
            operation: operation.operation,
            lane: operation.lane_type,
            lanes,
            semantics: operation.semantics,
            alignment: operation.alignment,
        })
    }) {
        return false;
    }
    if needs_splat
        && operations.iter().any(|operation| {
            !legal(KirCostKey {
                operation: KirProfileOperation::Splat,
                lane: operation.lane_type,
                lanes,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            })
        })
    {
        return false;
    }
    if needs_runtime_predicate
        && !legal(KirCostKey {
            operation: KirProfileOperation::RuntimePredicate,
            lane: KirLaneType::U32,
            lanes,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        })
    {
        return false;
    }
    accesses.iter().all(|access| {
        let Some(lane) = lane_type(&access.element_type) else {
            return false;
        };
        let Ok(alignment) = u16::try_from(access.element_bytes) else {
            return false;
        };
        legal(KirCostKey {
            operation: if access.kind == super::LoopMemoryAccessKind::Read {
                KirProfileOperation::Load
            } else {
                KirProfileOperation::Store
            },
            lane,
            lanes,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::Bytes(alignment),
        })
    })
}

fn profile_supports_wasm_affine_candidate(
    profile: &crate::KirTargetProfile,
    operations: &[VectorCandidateOperation],
    accesses: &[AffineMemoryAccess],
    affine: &WasmAffineCandidate,
    splat_inputs: &BTreeSet<(crate::ValueId, KirLaneType)>,
) -> bool {
    let legal = |key: KirCostKey| {
        matches!(
            profile.operation_availability(&key),
            Some(KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1
        )
    };
    let lanes = 2;
    let needs_scaled_range_multiply = affine
        .range_requirements
        .iter()
        .any(|range| matches!(range.count, WasmRangeCount::ScaledInvariant { .. }));
    if needs_scaled_range_multiply
        && !legal(KirCostKey {
            operation: KirProfileOperation::Multiply,
            lane: KirLaneType::U32,
            lanes: 1,
            semantics: KirCostSemantics::Modular,
            alignment: KirAlignmentClass::NotApplicable,
        })
    {
        return false;
    }
    if operations.iter().any(|operation| {
        !legal(KirCostKey {
            operation: operation.operation,
            lane: operation.lane_type,
            lanes,
            semantics: operation.semantics,
            alignment: operation.alignment,
        })
    }) {
        return false;
    }
    if splat_inputs.iter().any(|(_, lane)| {
        !legal(KirCostKey {
            operation: KirProfileOperation::Splat,
            lane: *lane,
            lanes,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::NotApplicable,
        })
    }) || affine.accesses.iter().any(|access| {
        matches!(access.shape, WasmAffineShape::Broadcast { .. })
            && !legal(KirCostKey {
                operation: KirProfileOperation::Splat,
                lane: KirLaneType::F64,
                lanes,
                semantics: KirCostSemantics::NotApplicable,
                alignment: KirAlignmentClass::NotApplicable,
            })
    }) {
        return false;
    }
    if affine.scalar_address_setup.iter().any(|_| {
        !legal(KirCostKey {
            operation: KirProfileOperation::Add,
            lane: KirLaneType::U32,
            lanes: 1,
            semantics: KirCostSemantics::Modular,
            alignment: KirAlignmentClass::NotApplicable,
        })
    }) {
        return false;
    }
    accesses.iter().all(|access| {
        let Some(candidate) = affine
            .accesses
            .iter()
            .find(|candidate| candidate.instruction == access.instruction)
        else {
            return false;
        };
        let Some(lane) = lane_type(&access.element_type) else {
            return false;
        };
        let Ok(alignment) = u16::try_from(access.element_bytes) else {
            return false;
        };
        let operation = if access.kind == super::LoopMemoryAccessKind::Read {
            KirProfileOperation::Load
        } else {
            KirProfileOperation::Store
        };
        let lanes = if matches!(candidate.shape, WasmAffineShape::Broadcast { .. }) {
            if access.kind != super::LoopMemoryAccessKind::Read {
                return false;
            }
            1
        } else {
            2
        };
        legal(KirCostKey {
            operation,
            lane,
            lanes,
            semantics: KirCostSemantics::NotApplicable,
            alignment: KirAlignmentClass::Bytes(alignment),
        })
    })
}
