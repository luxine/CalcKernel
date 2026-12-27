use crate::{
    BlockId, FunctionId, InstructionId, KirFunction, KirModule, ProofId, validate_kir_module,
};

use super::{
    CandidateBudgetCharge, CandidateDisposition, ContractFactSet, EvidenceValidationError,
    EvidenceValidationResult, FactArena, KirOptimizationAuditState, KirVerifiedProgramState,
    ProofArena, ProofStep, TransactionOutcome, analyze_canonical_loops_for_discovery,
    check_decision_tree_vector_trial_independently, check_slp_plan_independently,
    check_specialization_plan_independently, check_stencil_peel_independently,
    check_unroll_plan_independently, check_vectorization_trial_independently,
    check_wasm_invariant_load_trial_independently, check_wasm_runtime_scalar_unroll_independently,
    discover_slp_candidates, discover_specialization_candidates, discover_stencil_peel_candidates,
    discover_unroll_candidates, discover_vectorization_candidates,
    discover_wasm_decision_tree_candidates, discover_wasm_invariant_load_candidates,
    discover_wasm_runtime_scalar_unroll_candidates, execute_verified_transaction_with_disposition,
    is_specialization_clone, kir_function_units, kir_passes, prepare_decision_tree_vector_trial,
    prepare_stencil_peel_trial, prepare_wasm_invariant_load_trial,
    prepare_wasm_runtime_scalar_unroll_trial, run_interior_normalize_frontier,
    run_normalization_unswitch_frontier, verify_proof_arena,
};

/// Stable optimization levels for the KIR pass manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KirOptimizationLevel {
    O0,
    O1,
    O2,
    O3,
}

/// One verified pass transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirPassRecord {
    pub name: String,
    pub changed: bool,
    pub verified: bool,
}

/// Evidence authorizing one removed ordered guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirGuardElimination {
    pub function: FunctionId,
    pub block: BlockId,
    pub condition_instruction: InstructionId,
    pub guard_instruction: InstructionId,
    pub proof: Option<ProofId>,
    pub used_trusted_contract: bool,
}

/// Deterministic explanation for an eliminated or retained guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirOptimizationExplanation {
    pub function: FunctionId,
    pub block: BlockId,
    pub guard_instruction: InstructionId,
    pub removed: bool,
    pub reason: String,
    pub proof: Option<ProofId>,
}

/// Stable explanation for one independently checked Loop SIMD plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirVectorOptimizationExplanation {
    pub candidate: super::CandidateKey,
    pub disposition: CandidateDisposition,
    pub vf: u16,
    pub uf: u8,
    pub predicates: Vec<String>,
    pub cost: super::KirCostEstimate,
    pub growth: super::VectorPlanGrowth,
    pub proofs: super::VectorProofRoots,
    pub profitability: String,
    pub reason: String,
}

impl KirVectorOptimizationExplanation {
    #[must_use]
    pub fn stable_text(&self) -> String {
        format!(
            "vector-plan candidate={} disposition={} vf={} uf={} predicates={} cost=scalar:{};transformed:{};predicates:{};epilogue:{};total:{} growth=function:{}->{};module:{}->{} proofs=canonical:{};partition:{};lanes:{};operations:{};fallback:{};target:{};budget:{} profitability={} reason={}",
            self.candidate.stable_text(),
            self.disposition.stable_name(),
            self.vf,
            self.uf,
            self.predicates.join(","),
            self.cost.scalar,
            self.cost.transformed_body,
            self.cost.predicates,
            self.cost.epilogue,
            self.cost.total,
            self.growth.original_units,
            self.growth.transformed_units,
            self.growth.module_before_units,
            self.growth.module_after_units,
            self.proofs.canonical_loop.index(),
            self.proofs.trip_partition.index(),
            self.proofs.lane_mapping.index(),
            self.proofs.operation_equivalence.index(),
            self.proofs.fallback_identity.index(),
            self.proofs.target_legality.index(),
            self.proofs.cost_and_budget.index(),
            self.profitability,
            self.reason,
        )
    }
}

/// A conservative analysis outcome that does not refer to a particular guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirAnalysisFallback {
    pub function: FunctionId,
    pub pass: String,
    pub reason: String,
}

/// Deterministic rewrite counts used by acceptance and optimization explanations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KirOptimizationStats {
    pub scalar_functions_analyzed: u32,
    pub inlined_calls: u32,
    pub gvn_rewrites: u32,
    pub forwarded_loads: u32,
    pub eliminated_stores: u32,
    pub natural_loops: u32,
    pub induction_variables: u32,
    pub hoisted_instructions: u32,
    pub induction_simplifications: u32,
    pub induction_budget_fallbacks: u32,
    pub canonical_loops: u32,
    pub loop_legality_candidates: u32,
    pub specialized_clones: u32,
    pub rejected_specializations: u32,
    pub reused_specializations: u32,
    pub specialization_limit_fallbacks: u32,
    pub full_unrolled_loops: u32,
    pub partial_unrolled_loops_factor_2: u32,
    pub partial_unrolled_loops_factor_4: u32,
    pub rejected_unroll_candidates: u32,
    pub staged_native_unroll_candidates: u32,
    pub slp_packs: u32,
    pub staged_native_slp_candidates: u32,
    pub rejected_slp_candidates: u32,
    pub vectorized_loops: u32,
    pub stencil_peeled_loops: u32,
    pub rejected_vector_candidates: u32,
    pub vector_scalar_fallbacks: u32,
}

/// Transactional output. `artifact` is absent whenever any verification failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KirPassManagerResult {
    pub module: KirModule,
    pub artifact: Option<KirModule>,
    pub records: Vec<KirPassRecord>,
    pub errors: Vec<String>,
    pub proofs: ProofArena,
    pub eliminated_guards: Vec<KirGuardElimination>,
    pub explanations: Vec<KirOptimizationExplanation>,
    pub vector_explanations: Vec<KirVectorOptimizationExplanation>,
    pub analysis_fallbacks: Vec<KirAnalysisFallback>,
    pub contract_facts: Option<ContractFactSet>,
    pub stats: KirOptimizationStats,
    pub audit: KirOptimizationAuditState,
    /// Independently checked O3 workload guidance, absent for ordinary/O2 builds.
    pub pgo: Option<super::CkPgoOptimizerPlan>,
    verification_cache: Option<VerifiedKirState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VerifiedKirState {
    module: KirModule,
    proofs: ProofArena,
    eliminated_guards: Vec<KirGuardElimination>,
    contract_facts: Option<ContractFactSet>,
}

impl KirPassManagerResult {
    /// Returns the final artifact and its optimizer-proven contracts only
    /// while all public result fields still match the private verified snapshot.
    pub(crate) fn verified_artifact_and_contracts(
        &self,
    ) -> Option<(&KirModule, Option<&ContractFactSet>)> {
        if !self.errors.is_empty() {
            return None;
        }
        let artifact = self.artifact.as_ref()?;
        let verified = self.verification_cache.as_ref()?;
        if artifact != &self.module
            || artifact != &verified.module
            || self.module != verified.module
            || self.proofs != verified.proofs
            || self.eliminated_guards != verified.eliminated_guards
            || self.contract_facts.as_ref() != verified.contract_facts.as_ref()
        {
            return None;
        }
        Some((artifact, self.contract_facts.as_ref()))
    }
}

#[must_use]
pub fn run_kir_pass_pipeline(
    module: KirModule,
    level: KirOptimizationLevel,
    contracts: Option<&ContractFactSet>,
) -> KirPassManagerResult {
    run_kir_pass_pipeline_with_profile(module, level, contracts, None, false)
}

/// Runs O3 while preserving scalar loop shape for independently materialized
/// multiversion TargetMachines. LLVM then selects each tier's vector width and
/// unroll factor instead of inheriting the baseline tier's fixed-width KIR.
#[must_use]
pub fn run_kir_multiversion_pass_pipeline(
    module: KirModule,
    level: KirOptimizationLevel,
    contracts: Option<&ContractFactSet>,
) -> KirPassManagerResult {
    run_kir_pass_pipeline_with_profile(module, level, contracts, None, true)
}

/// Builds the O0-shaped handoff for a variant owned by an independently
/// checked multiversion bundle. Structural KIR validation is retained by the
/// bundle checker and evidence is validated again immediately before LLVM
/// lowering, so repeating the full O0 evidence pass here adds no authority.
#[cfg(feature = "native-toolchain")]
pub(crate) fn checked_multiversion_variant_result(
    checked: &crate::CheckedKirMultiversionBundle<'_>,
    variant: &crate::KirMultiversionVariant,
    contracts: &ContractFactSet,
) -> Result<KirPassManagerResult, String> {
    let belongs_to_checked_bundle = checked
        .bundle()
        .roots
        .iter()
        .flat_map(|root| &root.variants)
        .any(|candidate| std::ptr::eq(candidate, variant));
    if !belongs_to_checked_bundle {
        return Err("multiversion variant is not owned by the checked bundle".to_string());
    }

    let module = variant.module.clone();
    Ok(KirPassManagerResult {
        audit: KirOptimizationAuditState::for_module(&module),
        artifact: Some(module.clone()),
        module,
        records: vec![KirPassRecord {
            name: "reuse-checked-multiversion-variant".to_string(),
            changed: false,
            verified: true,
        }],
        errors: Vec::new(),
        proofs: ProofArena::new(0),
        eliminated_guards: Vec::new(),
        explanations: Vec::new(),
        vector_explanations: Vec::new(),
        analysis_fallbacks: Vec::new(),
        contract_facts: Some(contracts.clone()),
        stats: KirOptimizationStats::default(),
        pgo: None,
        verification_cache: None,
    })
}

pub(crate) fn run_kir_pass_pipeline_with_profile(
    mut module: KirModule,
    level: KirOptimizationLevel,
    contracts: Option<&ContractFactSet>,
    pgo: Option<&super::CkPgoOptimizerPlan>,
    defer_native_vectorization: bool,
) -> KirPassManagerResult {
    const GENERATION: u32 = 0;
    let input_audit = KirOptimizationAuditState::for_module(&module);
    let pending_module = KirModule {
        config: module.config,
        profile: module.profile.clone(),
        entry: None,
        structs: Vec::new(),
        functions: Vec::new(),
    };
    let mut result = KirPassManagerResult {
        module: pending_module,
        artifact: None,
        records: Vec::new(),
        errors: Vec::new(),
        proofs: ProofArena::new(GENERATION),
        eliminated_guards: Vec::new(),
        explanations: Vec::new(),
        vector_explanations: Vec::new(),
        analysis_fallbacks: Vec::new(),
        contract_facts: contracts.cloned(),
        stats: KirOptimizationStats::default(),
        audit: input_audit,
        pgo: None,
        verification_cache: None,
    };
    let mut o3_entry_module_units = None;

    let input_evidence = validate_kir_optimization_evidence(
        &module,
        result.contract_facts.as_ref(),
        &result.proofs,
        &result.eliminated_guards,
        GENERATION,
    );
    if !input_evidence.errors.is_empty() {
        result.errors = input_evidence
            .errors
            .into_iter()
            .map(|error| error.message)
            .collect();
        result.module = module;
        return result;
    }
    result.verification_cache = Some(VerifiedKirState {
        module: module.clone(),
        proofs: result.proofs.clone(),
        eliminated_guards: result.eliminated_guards.clone(),
        contract_facts: result.contract_facts.clone(),
    });

    if level == KirOptimizationLevel::O0 {
        result.records.push(KirPassRecord {
            name: "verify-o0".to_string(),
            changed: false,
            verified: true,
        });
        result.module = module.clone();
        result.artifact = Some(module);
        return result;
    }

    let changed = kir_passes::run_cfg_canonicalize(&mut module, result.contract_facts.as_ref());
    if changed && let Err(error) = refresh_pre_guard_cfg(&module, &mut result.contract_facts) {
        result.errors.push(error);
        result.module = module;
        return result;
    }
    if !record_current_pass(
        &module,
        "cfg-canonicalize",
        changed,
        &mut result,
        GENERATION,
    ) {
        result.module = module;
        return result;
    }
    let changed = match run_pre_guard_sccp(&mut module, &mut result.contract_facts) {
        Ok(changed) => changed,
        Err(error) => {
            result.errors.push(error);
            result.module = module;
            return result;
        }
    };
    let mut scalar_analysis_cache = kir_passes::run_sccp_range(&module);
    add_scalar_analysis_stats(&mut result.stats, scalar_analysis_cache.as_ref());
    if !record_current_pass(&module, "sccp-range", changed, &mut result, GENERATION) {
        result.module = module;
        return result;
    }

    if level == KirOptimizationLevel::O3 {
        // The standalone entry point supplies its own rollback copy. Here
        // sccp-range has already retained the exact pre-transaction state.
        let simplified = match kir_passes::canonicalize_kir_loops_transaction(&mut module) {
            Ok(simplified) => simplified,
            Err(error) => {
                result.errors.push(error);
                result.module = result
                    .verification_cache
                    .as_ref()
                    .expect("verified sccp-range input to loop simplification")
                    .module
                    .clone();
                return result;
            }
        };
        if simplified.changed
            && let Err(error) = refresh_pre_guard_cfg(&module, &mut result.contract_facts)
        {
            result.errors.push(error);
            result.module = module;
            return result;
        }
        result.stats.canonical_loops = simplified.normalized_loops;
        result
            .analysis_fallbacks
            .extend(
                simplified
                    .fallbacks
                    .into_iter()
                    .map(|fallback| KirAnalysisFallback {
                        function: fallback.function,
                        pass: "loop-simplify".to_string(),
                        reason: fallback.reason.stable_name().to_string(),
                    }),
            );
        if !record_current_pass(
            &module,
            "loop-simplify",
            simplified.changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        scalar_analysis_cache = kir_passes::run_sccp_range(&module);
        add_scalar_analysis_stats(&mut result.stats, scalar_analysis_cache.as_ref());
    }

    let changed = match kir_passes::run_check_elimination(
        &mut module,
        result.contract_facts.as_ref(),
        &mut result.proofs,
        &mut result.eliminated_guards,
        &mut result.explanations,
        GENERATION,
        false,
    ) {
        Ok(changed) => changed,
        Err(error) => {
            result.errors.push(error);
            result.module = module;
            return result;
        }
    };
    if !record_current_pass(
        &module,
        "check-elimination",
        changed,
        &mut result,
        GENERATION,
    ) {
        result.module = module;
        return result;
    }

    if level == KirOptimizationLevel::O3 {
        // This is the original-function O3 entry fixed by the 0.12 budget
        // contract. No candidate work has executed before this point.
        result.audit = KirOptimizationAuditState::for_module(&module);
        let mut specialization_discovery =
            discover_specialization_candidates(&module, result.contract_facts.as_ref());
        if let Some(pgo) = pgo {
            specialization_discovery.candidates.sort_by(|left, right| {
                (
                    !pgo.function_is_hot(left.caller),
                    !pgo.function_is_hot(left.callee),
                    &left.key,
                )
                    .cmp(&(
                        !pgo.function_is_hot(right.caller),
                        !pgo.function_is_hot(right.callee),
                        &right.key,
                    ))
            });
        }
        let specialization = if specialization_discovery.candidates.is_empty() {
            specialization_frontier_result(&specialization_discovery)
        } else {
            let mut state =
                match verified_program_state_from_pass_cache(&module, &result, GENERATION, None) {
                    Ok(state) => state,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                };
            o3_entry_module_units = Some(state.optimization_entry_module_units());
            let specialization = match run_specialization_frontier(
                &mut state,
                &mut result.audit,
                specialization_discovery,
            ) {
                Ok(specialization) => specialization,
                Err(error) => {
                    result.errors.push(error);
                    result.module = module;
                    return result;
                }
            };
            module = state.module().clone();
            result.contract_facts = state.contract_facts().cloned();
            result.proofs = state.proofs().clone();
            result.eliminated_guards = state.eliminated_guards().to_vec();
            specialization
        };
        o3_entry_module_units.get_or_insert_with(|| {
            module.functions.iter().fold(0_u32, |total, function| {
                total.saturating_add(kir_function_units(function))
            })
        });
        result.stats.specialized_clones = specialization.accepted;
        result.stats.rejected_specializations = specialization.rejected;
        result.stats.reused_specializations = specialization.reused;
        result.stats.specialization_limit_fallbacks = specialization.limits;
        result.analysis_fallbacks.extend(specialization.fallbacks);
        if !record_current_pass(
            &module,
            "specialization-frontier",
            specialization.changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
    }

    if matches!(level, KirOptimizationLevel::O2 | KirOptimizationLevel::O3) {
        result.stats.inlined_calls =
            if module.config.sanitizer_mode == crate::KirSanitizerMode::Contracts {
                0
            } else {
                kir_passes::run_effect_aware_inline(
                    &mut module,
                    &mut result.contract_facts,
                    &result.eliminated_guards,
                    pgo,
                    defer_native_vectorization,
                )
            };
        if result.stats.inlined_calls != 0 {
            kir_passes::run_cleanup(&mut module);
        }
        if !record_current_pass(
            &module,
            "effect-aware-inline",
            result.stats.inlined_calls != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        if let Err(error) =
            kir_passes::run_memory_ssa_refine(&mut module, result.contract_facts.as_ref())
        {
            result.errors.push(error);
            result.module = module;
            return result;
        }
        // The previous pass just verified this exact input. Compare against
        // its retained snapshot instead of making another full module copy.
        let memory_changed = result
            .verification_cache
            .as_ref()
            .expect("verified inline pass input to memory refinement")
            .module
            != module;
        if !record_current_pass(
            &module,
            "memory-ssa-refine",
            memory_changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        result.stats.gvn_rewrites =
            kir_passes::run_gvn(&mut module, &result.proofs.instruction_dependencies());
        if !record_current_pass(
            &module,
            "gvn",
            result.stats.gvn_rewrites != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        if level == KirOptimizationLevel::O3 {
            let changed = kir_passes::run_modular_affine_composition(
                &mut module,
                &result.proofs.instruction_dependencies(),
            );
            if !record_current_pass(
                &module,
                "modular-affine-composition",
                changed,
                &mut result,
                GENERATION,
            ) {
                result.module = module;
                return result;
            }
        }

        result.stats.forwarded_loads = kir_passes::run_load_forwarding(&mut module);
        if !record_current_pass(
            &module,
            "load-forwarding",
            result.stats.forwarded_loads != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        result.stats.eliminated_stores = kir_passes::run_dead_store_elimination(&mut module);
        if !record_current_pass(
            &module,
            "dead-store-elimination",
            result.stats.eliminated_stores != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        let changed = match kir_passes::run_integer_constant_folding(
            &mut module,
            result.contract_facts.as_ref(),
            &result.proofs,
        ) {
            Ok(changed) => changed,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        scalar_analysis_cache = kir_passes::run_sccp_range(&module);
        add_scalar_analysis_stats(&mut result.stats, scalar_analysis_cache.as_ref());
        if !record_current_pass(
            &module,
            "sccp-range-post-inline",
            changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        let changed = match kir_passes::run_check_elimination(
            &mut module,
            result.contract_facts.as_ref(),
            &mut result.proofs,
            &mut result.eliminated_guards,
            &mut result.explanations,
            GENERATION,
            true,
        ) {
            Ok(changed) => changed,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        if !record_current_pass(
            &module,
            "check-elimination-post-inline",
            changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
    }

    if level == KirOptimizationLevel::O3 {
        let loop_analyses = module
            .functions
            .iter()
            .map(super::analyze_natural_loops)
            .collect::<Vec<_>>();
        let canonical_loop_analyses = module
            .functions
            .iter()
            .zip(&loop_analyses)
            .map(|(function, natural)| {
                super::analyze_canonical_loops_from_natural_for_discovery(function, natural)
            })
            .collect::<Vec<_>>();
        for (function, analysis) in module.functions.iter().zip(&loop_analyses) {
            let reason = if analysis.budget_exhausted {
                Some("fixed-kir-budget-exhausted")
            } else if !analysis.irreducible_blocks.is_empty() {
                Some("irreducible-control-flow")
            } else {
                None
            };
            if let Some(reason) = reason {
                result.analysis_fallbacks.push(KirAnalysisFallback {
                    function: function.id,
                    pass: "natural-loop-analysis".to_string(),
                    reason: reason.to_string(),
                });
            }
        }
        result.stats.natural_loops = canonical_loop_analyses
            .iter()
            .map(|analysis| analysis.natural_loop_count)
            .fold(0_u32, u32::saturating_add);
        result.stats.induction_variables = canonical_loop_analyses
            .iter()
            .map(|analysis| analysis.induction_count)
            .fold(0_u32, u32::saturating_add);
        if !record_current_pass(
            &module,
            "natural-loop-analysis",
            false,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        for (function, canonical) in module.functions.iter().zip(&canonical_loop_analyses) {
            for fallback in &canonical.fallbacks {
                result.analysis_fallbacks.push(KirAnalysisFallback {
                    function: fallback.function,
                    pass: "loop-legality".to_string(),
                    reason: fallback.reason.stable_name().to_string(),
                });
            }
            if !module.profile.vector_operations_enabled() {
                continue;
            }
            for descriptor in canonical
                .loops
                .iter()
                .filter(|descriptor| descriptor.innermost)
            {
                result.stats.loop_legality_candidates =
                    result.stats.loop_legality_candidates.saturating_add(1);
                match super::analyze_loop_legality_for_profile(
                    function,
                    descriptor,
                    result.contract_facts.as_ref().map(ContractFactSet::facts),
                    &module.profile,
                ) {
                    Ok(legality) => {
                        for reason in legality.fallback_reasons {
                            result.analysis_fallbacks.push(KirAnalysisFallback {
                                function: function.id,
                                pass: "loop-legality".to_string(),
                                reason: reason.stable_name().to_string(),
                            });
                        }
                    }
                    Err(error) => result.analysis_fallbacks.push(KirAnalysisFallback {
                        function: function.id,
                        pass: "loop-legality".to_string(),
                        reason: format!("analysis-unavailable:{error}"),
                    }),
                }
            }
        }
        result.analysis_fallbacks.sort_by(|left, right| {
            (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
                right.function,
                right.pass.as_str(),
                right.reason.as_str(),
            ))
        });
        result.analysis_fallbacks.dedup();
        if !record_current_pass(
            &module,
            "loop-legality-analysis",
            false,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }

        let protected = result.proofs.instruction_dependencies();
        let licm = match kir_passes::run_licm(&mut module, &protected, &loop_analyses) {
            Ok(result) => result,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        result.stats.hoisted_instructions = licm.hoisted;
        for function in licm.exhausted_functions {
            result.analysis_fallbacks.push(KirAnalysisFallback {
                function,
                pass: "licm".to_string(),
                reason: "fixed-kir-budget-exhausted".to_string(),
            });
        }
        if !record_current_pass(
            &module,
            "licm",
            result.stats.hoisted_instructions != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        let simplified = match kir_passes::run_induction_simplification(
            &mut module,
            &result.proofs,
            &loop_analyses,
        ) {
            Ok(result) => result,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        let canonical_discovery_preserved = simplified.simplified == 0;
        result.stats.induction_simplifications = simplified.simplified;
        result.stats.induction_budget_fallbacks = simplified.exhausted_functions.len() as u32;
        for function in simplified.exhausted_functions {
            result.analysis_fallbacks.push(KirAnalysisFallback {
                function,
                pass: "induction-simplify".to_string(),
                reason: "fixed-kir-budget-exhausted".to_string(),
            });
        }
        if !record_current_pass(
            &module,
            "induction-simplify",
            simplified.simplified != 0,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        let changed = match kir_passes::run_integer_constant_folding(
            &mut module,
            result.contract_facts.as_ref(),
            &result.proofs,
        ) {
            Ok(changed) => changed,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        if changed
            || scalar_analysis_cache
                .as_ref()
                .is_none_or(|cache| !cache.covers(&module))
        {
            let loop_scalar_analysis = kir_passes::run_sccp_range(&module);
            add_scalar_analysis_stats(&mut result.stats, loop_scalar_analysis.as_ref());
        }
        if !record_current_pass(
            &module,
            "sccp-range-post-loop",
            changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        let changed = match kir_passes::run_check_elimination(
            &mut module,
            result.contract_facts.as_ref(),
            &mut result.proofs,
            &mut result.eliminated_guards,
            &mut result.explanations,
            GENERATION,
            true,
        ) {
            Ok(changed) => changed,
            Err(error) => {
                result.errors.push(error);
                result.module = module;
                return result;
            }
        };
        if !record_current_pass(
            &module,
            "check-elimination-post-loop",
            changed,
            &mut result,
            GENERATION,
        ) {
            result.module = module;
            return result;
        }
        if let Some(unroll_fallbacks) = no_op_native_frontiers(
            &module,
            canonical_discovery_preserved.then_some(canonical_loop_analyses.as_slice()),
        ) {
            if module.config.consumer == crate::KirConsumer::WebAssembly {
                let optimization_entry_module_units = o3_entry_module_units.unwrap_or_else(|| {
                    module.functions.iter().fold(0_u32, |total, function| {
                        total.saturating_add(kir_function_units(function))
                    })
                });
                let mut state = match verified_program_state_from_pass_cache(
                    &module,
                    &result,
                    GENERATION,
                    Some(optimization_entry_module_units),
                ) {
                    Ok(state) => state,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                };
                let peeled = match run_stencil_peel_frontier(&mut state, &mut result.audit) {
                    Ok(peeled) => peeled,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.stats.stencil_peeled_loops = peeled.accepted;
                result.analysis_fallbacks.extend(peeled.fallbacks);
                if !record_current_pass(
                    &module,
                    "stencil-boundary-peel",
                    peeled.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
                if module.profile.wasm_features() == Some(crate::KirWasmFeatures::Baseline) {
                    let hoisted =
                        match run_wasm_invariant_load_frontier(&mut state, &mut result.audit) {
                            Ok(hoisted) => hoisted,
                            Err(error) => {
                                result.errors.push(error);
                                result.module = module;
                                return result;
                            }
                        };
                    module = state.module().clone();
                    result.contract_facts = state.contract_facts().cloned();
                    result.proofs = state.proofs().clone();
                    result.eliminated_guards = state.eliminated_guards().to_vec();
                    result.analysis_fallbacks.extend(hoisted.fallbacks);
                    if !record_current_pass(
                        &module,
                        "wasm-invariant-load",
                        hoisted.accepted != 0,
                        &mut result,
                        GENERATION,
                    ) {
                        result.module = module;
                        return result;
                    }
                    let scalar_unroll = match run_wasm_runtime_scalar_unroll_frontier(
                        &mut state,
                        &mut result.audit,
                    ) {
                        Ok(unroll) => unroll,
                        Err(error) => {
                            result.errors.push(error);
                            result.module = module;
                            return result;
                        }
                    };
                    module = state.module().clone();
                    result.contract_facts = state.contract_facts().cloned();
                    result.proofs = state.proofs().clone();
                    result.eliminated_guards = state.eliminated_guards().to_vec();
                    result.analysis_fallbacks.extend(scalar_unroll.fallbacks);
                    if !record_current_pass(
                        &module,
                        "wasm-runtime-scalar-unroll",
                        scalar_unroll.accepted != 0,
                        &mut result,
                        GENERATION,
                    ) {
                        result.module = module;
                        return result;
                    }
                }
                let unswitched =
                    match run_normalization_unswitch_frontier(&mut state, &mut result.audit) {
                        Ok(unswitched) => unswitched,
                        Err(error) => {
                            result.errors.push(error);
                            result.module = module;
                            return result;
                        }
                    };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.analysis_fallbacks.extend(unswitched.fallbacks);
                if !record_current_pass(
                    &module,
                    "normalization-unswitch",
                    unswitched.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
            }
            result.analysis_fallbacks.extend(unroll_fallbacks);
            for name in [
                "loop-vector-frontier",
                "loop-optimization-frontier",
                "residual-slp-frontier",
            ] {
                if !record_current_pass(&module, name, false, &mut result, GENERATION) {
                    result.module = module;
                    return result;
                }
            }
        } else {
            let optimization_entry_module_units = o3_entry_module_units.unwrap_or_else(|| {
                module.functions.iter().fold(0_u32, |total, function| {
                    total.saturating_add(kir_function_units(function))
                })
            });
            let mut state = match verified_program_state_from_pass_cache(
                &module,
                &result,
                GENERATION,
                Some(optimization_entry_module_units),
            ) {
                Ok(state) => state,
                Err(error) => {
                    result.errors.push(error);
                    result.module = module;
                    return result;
                }
            };
            if module.config.consumer == crate::KirConsumer::WebAssembly {
                let peeled = match run_stencil_peel_frontier(&mut state, &mut result.audit) {
                    Ok(peeled) => peeled,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.stats.stencil_peeled_loops = peeled.accepted;
                result.analysis_fallbacks.extend(peeled.fallbacks);
                if !record_current_pass(
                    &module,
                    "stencil-boundary-peel",
                    peeled.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
            }
            if module.config.consumer == crate::KirConsumer::WebAssembly
                && module.profile.wasm_features() == Some(crate::KirWasmFeatures::Baseline)
            {
                let hoisted = match run_wasm_invariant_load_frontier(&mut state, &mut result.audit)
                {
                    Ok(hoisted) => hoisted,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.analysis_fallbacks.extend(hoisted.fallbacks);
                if !record_current_pass(
                    &module,
                    "wasm-invariant-load",
                    hoisted.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
                let scalar_unroll =
                    match run_wasm_runtime_scalar_unroll_frontier(&mut state, &mut result.audit) {
                        Ok(unroll) => unroll,
                        Err(error) => {
                            result.errors.push(error);
                            result.module = module;
                            return result;
                        }
                    };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.analysis_fallbacks.extend(scalar_unroll.fallbacks);
                if !record_current_pass(
                    &module,
                    "wasm-runtime-scalar-unroll",
                    scalar_unroll.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
            }
            if module.config.consumer == crate::KirConsumer::WebAssembly {
                let normalized =
                    match run_interior_normalize_frontier(&mut state, &mut result.audit) {
                        Ok(normalized) => normalized,
                        Err(error) => {
                            result.errors.push(error);
                            result.module = module;
                            return result;
                        }
                    };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.analysis_fallbacks.extend(normalized.fallbacks);
                if !record_current_pass(
                    &module,
                    "stencil-interior-normalize",
                    normalized.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
                let unswitched =
                    match run_normalization_unswitch_frontier(&mut state, &mut result.audit) {
                        Ok(unswitched) => unswitched,
                        Err(error) => {
                            result.errors.push(error);
                            result.module = module;
                            return result;
                        }
                    };
                module = state.module().clone();
                result.contract_facts = state.contract_facts().cloned();
                result.proofs = state.proofs().clone();
                result.eliminated_guards = state.eliminated_guards().to_vec();
                result.analysis_fallbacks.extend(unswitched.fallbacks);
                if !record_current_pass(
                    &module,
                    "normalization-unswitch",
                    unswitched.accepted != 0,
                    &mut result,
                    GENERATION,
                ) {
                    result.module = module;
                    return result;
                }
            }
            let decision_tree = if module.config.consumer == crate::KirConsumer::WebAssembly {
                match run_decision_tree_vector_frontier(&mut state, &mut result.audit) {
                    Ok(frontier) => frontier,
                    Err(error) => {
                        result.errors.push(error);
                        result.module = module;
                        return result;
                    }
                }
            } else {
                DecisionTreeVectorFrontierResult::default()
            };
            module = state.module().clone();
            result.contract_facts = state.contract_facts().cloned();
            result.proofs = state.proofs().clone();
            result.eliminated_guards = state.eliminated_guards().to_vec();
            result.analysis_fallbacks.extend(decision_tree.fallbacks);
            if module.config.consumer == crate::KirConsumer::WebAssembly
                && !record_current_pass(
                    &module,
                    "wasm-decision-tree-vector",
                    decision_tree.accepted != 0,
                    &mut result,
                    GENERATION,
                )
            {
                result.module = module;
                return result;
            }
            let vector = match run_loop_simd_frontier(
                &mut state,
                &mut result.audit,
                pgo,
                defer_native_vectorization,
            ) {
                Ok(vector) => vector,
                Err(error) => {
                    result.errors.push(error);
                    result.module = module;
                    return result;
                }
            };
            module = state.module().clone();
            result.contract_facts = state.contract_facts().cloned();
            result.proofs = state.proofs().clone();
            result.eliminated_guards = state.eliminated_guards().to_vec();
            result.stats.vectorized_loops = vector.accepted.saturating_add(decision_tree.accepted);
            result.stats.rejected_vector_candidates =
                vector.rejected.saturating_add(decision_tree.rejected);
            result.stats.vector_scalar_fallbacks = vector.scalar_fallbacks;
            let loop_slp_nonwinners = vector.slp_nonwinners;
            let loop_slp_winners = vector.slp_winners;
            let loop_slp_rejected = vector.slp_rejected;
            result.analysis_fallbacks.extend(vector.fallbacks);
            result.vector_explanations.extend(vector.explanations);
            if !record_current_pass(
                &module,
                "loop-vector-frontier",
                vector.changed,
                &mut result,
                GENERATION,
            ) {
                result.module = module;
                return result;
            }
            let unroll = match run_unroll_frontier(&mut state, &mut result.audit) {
                Ok(unroll) => unroll,
                Err(error) => {
                    result.errors.push(error);
                    result.module = module;
                    return result;
                }
            };
            module = state.module().clone();
            result.contract_facts = state.contract_facts().cloned();
            result.proofs = state.proofs().clone();
            result.eliminated_guards = state.eliminated_guards().to_vec();
            result.stats.full_unrolled_loops = unroll.full;
            result.stats.partial_unrolled_loops_factor_2 = unroll.factor_2;
            result.stats.partial_unrolled_loops_factor_4 = unroll.factor_4;
            result.stats.rejected_unroll_candidates = unroll.rejected;
            result.stats.staged_native_unroll_candidates = unroll.staged_native;
            let combined_unroll_slp = unroll.slp;
            result.analysis_fallbacks.extend(unroll.fallbacks);
            if !record_current_pass(
                &module,
                "loop-optimization-frontier",
                unroll.changed,
                &mut result,
                GENERATION,
            ) {
                result.module = module;
                return result;
            }
            let slp = match run_residual_slp_staging(&mut state, &mut result.audit) {
                Ok(slp) => slp,
                Err(error) => {
                    result.errors.push(error);
                    result.module = module;
                    return result;
                }
            };
            module = state.module().clone();
            result.contract_facts = state.contract_facts().cloned();
            result.proofs = state.proofs().clone();
            result.eliminated_guards = state.eliminated_guards().to_vec();
            result.stats.slp_packs = loop_slp_winners
                .saturating_add(combined_unroll_slp)
                .saturating_add(slp.accepted);
            result.stats.staged_native_slp_candidates = loop_slp_nonwinners;
            result.stats.rejected_slp_candidates = loop_slp_rejected.saturating_add(slp.rejected);
            result.analysis_fallbacks.extend(slp.fallbacks);
            if !record_current_pass(
                &module,
                "residual-slp-frontier",
                slp.changed,
                &mut result,
                GENERATION,
            ) {
                result.module = module;
                return result;
            }
        }
    }

    let protected = result.proofs.instruction_dependencies();
    let changed = kir_passes::run_dead_code_elimination(&mut module, &protected);
    if !record_current_pass(
        &module,
        "dead-code-elimination",
        changed,
        &mut result,
        GENERATION,
    ) {
        result.module = module;
        return result;
    }

    let changed = kir_passes::run_cleanup(&mut module);
    if !record_current_pass(&module, "cleanup", changed, &mut result, GENERATION) {
        result.module = module;
        return result;
    }

    result.module = module.clone();
    result.artifact = Some(module);
    result
}

#[derive(Debug, Default)]
struct SpecializationFrontierResult {
    changed: bool,
    accepted: u32,
    rejected: u32,
    reused: u32,
    limits: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn specialization_frontier_result(
    discovery: &super::SpecializationDiscovery,
) -> SpecializationFrontierResult {
    let mut result = SpecializationFrontierResult::default();
    result.fallbacks.extend(
        discovery
            .fallbacks
            .iter()
            .filter(|fallback| fallback.reason == "sanitizer-mode-disabled")
            .map(|fallback| KirAnalysisFallback {
                function: fallback.function,
                pass: "specialization".to_string(),
                reason: fallback.reason.clone(),
            }),
    );
    result
}

fn run_specialization_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
    discovery: super::SpecializationDiscovery,
) -> Result<SpecializationFrontierResult, String> {
    let mut result = specialization_frontier_result(&discovery);
    for candidate in discovery.candidates {
        let callee = state
            .module()
            .functions
            .iter()
            .find(|function| function.id == candidate.callee)
            .ok_or_else(|| "specialization candidate callee disappeared".to_string())?;
        let clone_name = kir_passes::specialization_clone_name(
            &callee.name,
            callee.id,
            &candidate.fact_set_digest,
        );
        let existing = state
            .module()
            .functions
            .iter()
            .any(|function| function.name == clone_name);
        let original_prefix = format!("__ck_spec_{}_f{}_", callee.name, callee.id.index());
        let original_clone_count = state
            .module()
            .functions
            .iter()
            .filter(|function| {
                is_specialization_clone(&function.name)
                    && function.name.starts_with(&original_prefix)
            })
            .count();
        let module_clone_count = state
            .module()
            .functions
            .iter()
            .filter(|function| is_specialization_clone(&function.name))
            .count();
        if !existing && (original_clone_count >= 3 || module_clone_count >= 24) {
            let function_units = kir_function_units(callee);
            let facts = u32::try_from(candidate.facts.len()).unwrap_or(u32::MAX);
            let charge = CandidateBudgetCharge {
                functions: vec![candidate.caller, candidate.callee],
                proposer_units: 8_u32
                    .saturating_add(function_units)
                    .saturating_add(facts.saturating_mul(4)),
                checker_units: 16_u32
                    .saturating_add(function_units)
                    .saturating_add(facts.saturating_mul(6)),
            };
            audit.record_noncommitting_attempt(
                candidate.key,
                charge,
                CandidateDisposition::Rejected,
                "specialization-clone-limit",
            )?;
            result.rejected = result.rejected.saturating_add(1);
            result.limits = result.limits.saturating_add(1);
            result.fallbacks.push(KirAnalysisFallback {
                function: candidate.caller,
                pass: "specialization".to_string(),
                reason: "specialization-clone-limit".to_string(),
            });
            continue;
        }
        let clone_ordinal = u8::try_from(original_clone_count.min(2)).unwrap_or(2);
        let materialized =
            match kir_passes::materialize_specialization_trial(state, &candidate, clone_ordinal) {
                Ok(materialized) => materialized,
                Err(error)
                    if error == "trusted-contract-specialization-requires-cloned-fact-scope" =>
                {
                    let function_units = kir_function_units(callee);
                    let facts = u32::try_from(candidate.facts.len()).unwrap_or(u32::MAX);
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        CandidateBudgetCharge {
                            functions: vec![candidate.caller, candidate.callee],
                            proposer_units: 8_u32
                                .saturating_add(function_units)
                                .saturating_add(facts.saturating_mul(4)),
                            checker_units: 16_u32
                                .saturating_add(function_units)
                                .saturating_add(facts.saturating_mul(6)),
                        },
                        CandidateDisposition::Rejected,
                        error.clone(),
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.caller,
                        pass: "specialization".to_string(),
                        reason: error,
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
        let reused = materialized.plan.reused;
        let plan = materialized.plan.clone();
        let clone = plan.clone;
        let original = plan.callee;
        let charge = materialized.charge.clone();
        let proposed = materialized.trial;
        let outcome = execute_verified_transaction_with_disposition(
            state,
            audit,
            candidate.key,
            charge.clone(),
            if reused {
                CandidateDisposition::Reused
            } else {
                CandidateDisposition::Accepted
            },
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_specialization_plan_independently(pre, trial, &plan, &charge),
        );
        match outcome {
            TransactionOutcome::Committed => {
                result.changed = true;
                if reused {
                    result.reused = result.reused.saturating_add(1);
                } else {
                    audit.register_clone_budget(clone, original)?;
                    result.accepted = result.accepted.saturating_add(1);
                }
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.rejected = result.rejected.saturating_add(1);
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

#[derive(Debug, Default)]
struct UnrollFrontierResult {
    changed: bool,
    full: u32,
    factor_2: u32,
    factor_4: u32,
    rejected: u32,
    staged_native: u32,
    slp: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

#[derive(Debug, Default)]
struct VectorFrontierResult {
    changed: bool,
    accepted: u32,
    rejected: u32,
    scalar_fallbacks: u32,
    slp_nonwinners: u32,
    slp_winners: u32,
    slp_rejected: u32,
    fallbacks: Vec<KirAnalysisFallback>,
    explanations: Vec<KirVectorOptimizationExplanation>,
}

#[derive(Debug, Clone)]
struct UnrollFrontierAlternative {
    candidate: super::UnrollCandidate,
    unroll: kir_passes::MaterializedUnroll,
    slp: Option<kir_passes::MaterializedSlp>,
    key: super::CandidateKey,
    cost: super::KirCostEstimate,
    charge: CandidateBudgetCharge,
    final_units: u32,
}

fn vector_plan_explanation(
    candidate: super::CandidateKey,
    plan: &super::VectorizationPlan,
    disposition: CandidateDisposition,
    reason: &str,
    profitability: &str,
) -> KirVectorOptimizationExplanation {
    let predicates = plan
        .predicates
        .iter()
        .map(|predicate| match predicate {
            super::VectorPredicate::TripThreshold {
                trip_count,
                minimum,
                ..
            } => format!("trip-threshold:v{}>={minimum}", trip_count.index()),
            super::VectorPredicate::Divisibility { value, divisor, .. } => {
                format!("divisible:v{}%{divisor}", value.index())
            }
            super::VectorPredicate::AddressNonOverlap {
                left, right, bytes, ..
            } => format!(
                "address-nonoverlap:r{}:r{}:count-v{}",
                left.index(),
                right.index(),
                bytes.index()
            ),
            super::VectorPredicate::WasmSliceRange { requirement, .. } => format!(
                "wasm-slice-range:v{}:start-{}:count-{}:bytes-{}",
                requirement.slice.index(),
                requirement
                    .start
                    .map_or_else(|| "zero".to_string(), |value| format!("v{}", value.index())),
                match requirement.count {
                    super::WasmRangeCount::TripBound(value) => format!("v{}", value.index()),
                    super::WasmRangeCount::One => "one".to_string(),
                    super::WasmRangeCount::Invariant(value) => {
                        format!("invariant-v{}", value.index())
                    }
                    super::WasmRangeCount::ScaledInvariant { value, scale } => {
                        format!("{scale}*invariant-v{}", value.index())
                    }
                },
                requirement.element_bytes,
            ),
            super::VectorPredicate::PowerOfTwoAlignment {
                value, alignment, ..
            } => format!("alignment:v{}:{alignment}", value.index()),
        })
        .collect();
    KirVectorOptimizationExplanation {
        candidate,
        disposition,
        vf: plan.vf,
        uf: plan.uf,
        predicates,
        cost: plan.cost,
        growth: plan.growth,
        proofs: plan.proofs.clone(),
        profitability: profitability.to_string(),
        reason: reason.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopTripEstimate {
    Exact { iterations: u32 },
    ProvenBounded { minimum: u32, maximum: u32 },
    ProfileEstimated { minimum: u32, maximum: u32 },
    Unknown,
}

impl LoopTripEstimate {
    fn stable_text(self) -> String {
        match self {
            Self::Exact { iterations } => format!("exact:{iterations}"),
            Self::ProvenBounded { minimum, maximum } => {
                format!("proven-bounded:{minimum}..{maximum}")
            }
            Self::ProfileEstimated { minimum, maximum } => {
                format!("profile-estimated:{minimum}..{maximum}")
            }
            Self::Unknown => "unknown".to_string(),
        }
    }

    fn endpoints(self) -> Option<(u32, u32)> {
        match self {
            Self::ProvenBounded { minimum, maximum }
            | Self::ProfileEstimated { minimum, maximum } => Some((minimum, maximum)),
            Self::Exact { .. } | Self::Unknown => None,
        }
    }

    fn representative(self, candidates: &[super::VectorizationCandidate]) -> u32 {
        match self {
            Self::Exact { iterations } => iterations,
            Self::ProvenBounded { maximum, .. } | Self::ProfileEstimated { maximum, .. } => maximum,
            Self::Unknown => candidates
                .iter()
                .map(|candidate| candidate.minimum_trip)
                .min()
                .unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LoopCandidateCostBasis {
    scalar_per_iteration: u64,
    vector_per_group: u64,
    predicate: u64,
    fallback_predicate: u64,
    epilogue_entry: u64,
}

#[derive(Debug, Clone)]
struct VectorCandidateProfitability {
    candidate_key: super::CandidateKey,
    target_frontend_penalty: bool,
    score: (u64, u64),
    runtime_score: (u64, u64),
    added_units: u32,
    expansion_proxy: u32,
    tail_cost_sum: u64,
    explanation: String,
}

fn classify_loop_trip_estimate(
    state: &KirVerifiedProgramState,
    candidate: &super::VectorizationCandidate,
    pgo: Option<&super::CkPgoOptimizerPlan>,
    scalar_analysis_cache: &mut std::collections::BTreeMap<
        crate::FunctionId,
        Result<super::ScalarAnalysisResult, super::ScalarDomainError>,
    >,
) -> LoopTripEstimate {
    let function = state
        .module()
        .functions
        .iter()
        .find(|function| function.id == candidate.function);
    let descriptor = function.and_then(|function| {
        super::analyze_canonical_loops_for_discovery(function)
            .loops
            .into_iter()
            .find(|descriptor| descriptor.id == candidate.loop_id)
    });
    if let Some(super::LoopTripCount::Exact { iterations }) =
        descriptor.as_ref().map(|descriptor| &descriptor.trip_count)
        && let Ok(iterations) = u32::try_from(*iterations)
    {
        return LoopTripEstimate::Exact { iterations };
    }

    let proven_bounded = if let (Some(function), Some(descriptor)) = (function, descriptor.as_ref())
        && let Some(induction) = descriptor.induction.as_ref()
        && induction.value == candidate.induction
        && induction.bound == candidate.bound
        && induction.type_node == super::IntegerType::U32
        && induction.start == num_bigint::BigInt::from(0)
        && induction.step == num_bigint::BigInt::from(1)
        && induction.comparison == crate::MirCompareOp::Lt
        && let super::LoopTripCount::Runtime { bound, .. } = &descriptor.trip_count
        && *bound == candidate.bound
    {
        let analysis = scalar_analysis_cache.entry(function.id).or_insert_with(|| {
            super::analyze_scalar_function(function, super::ScalarAnalysisConfig::default())
        });
        match analysis {
            Ok(analysis) if !analysis.exhausted() => analysis
                .values()
                .get(&candidate.bound)
                .filter(|value| {
                    value.type_node() == super::IntegerType::U32
                        && !value.is_unknown()
                        && value.failure() == super::ScalarFailure::None
                })
                .and_then(|value| {
                    let minimum = value.interval().lower().to_string().parse::<u32>().ok()?;
                    let maximum = value.interval().upper().to_string().parse::<u32>().ok()?;
                    (minimum <= maximum).then_some((minimum, maximum))
                }),
            Ok(_) | Err(_) => None,
        }
    } else {
        None
    };
    if let Some((minimum, maximum)) = proven_bounded {
        return LoopTripEstimate::ProvenBounded { minimum, maximum };
    }

    let profile_estimate = pgo.and_then(|profile| {
        let minimum = profile.loop_minimum_trip(candidate.function, candidate.header)?;
        let maximum = profile.loop_maximum_trip(candidate.function, candidate.header)?;
        Some(LoopTripEstimate::ProfileEstimated {
            minimum: minimum.min(maximum),
            maximum: minimum.max(maximum),
        })
    });
    profile_estimate.unwrap_or(LoopTripEstimate::Unknown)
}

// Only compare checked plans that can run at the longer horizon. Widening
// must not increase the price of a group at the same interleave factor.
fn native_steady_groups(
    width: u32,
    checked: impl Iterator<Item = (u16, u8, u32, u64)> + Clone,
) -> u32 {
    const EXTENDED: u32 = 16;
    let prices = checked.filter(|&(_, uf, minimum, _)| uf > 1 && minimum <= EXTENDED * width);
    let flat_cost = prices.clone().any(|(vf, uf, _, cost)| {
        prices
            .clone()
            .filter(|&(other_vf, other_uf, ..)| other_uf == uf && other_vf < vf)
            .map(|(_, _, _, other_cost)| other_cost)
            .min()
            .is_some_and(|narrow| cost <= narrow)
    });
    if flat_cost { EXTENDED } else { 4 }
}

fn loop_profitability_scenarios(
    estimate: LoopTripEstimate,
    representative: u32,
    width: u32,
    steady_groups: Option<u32>,
) -> Vec<u32> {
    match estimate {
        LoopTripEstimate::Exact { iterations } => vec![iterations],
        LoopTripEstimate::ProvenBounded { .. } | LoopTripEstimate::ProfileEstimated { .. } => {
            let (minimum, maximum) = estimate.endpoints().expect("bounded trip estimate");
            complete_residue_endpoint_scenarios(minimum, maximum, width)
        }
        LoopTripEstimate::Unknown => {
            // Include scalar fallback and every residue near the first profitable
            // trip. Here a wider plan can spend most of its time in fallback.
            let start = representative.saturating_sub(1);
            let end = representative.saturating_add(width - 1);
            let Some(groups) = steady_groups else {
                return (start..=end).collect();
            };
            let mut scenarios = Vec::with_capacity((2 * width + 1) as usize);
            scenarios.extend(start..=end);
            // Keep every remainder in the second shared window. At 16
            // full groups the worst scalar tail is below 1/16 of the trip.
            let steady = (groups * width).max(end.saturating_add(1));
            if steady > end {
                scenarios.extend(steady..=steady.saturating_add(width - 1));
            }
            scenarios
        }
    }
}

fn maximum_candidate_width(candidates: &[super::VectorizationCandidate]) -> u32 {
    candidates
        .iter()
        .map(|candidate| u32::from(candidate.vf).saturating_mul(u32::from(candidate.uf)))
        .max()
        .unwrap_or(1)
        .clamp(1, 64)
}

fn complete_residue_endpoint_scenarios(minimum: u32, maximum: u32, width: u32) -> Vec<u32> {
    if minimum >= maximum || maximum.saturating_sub(minimum) < width {
        return (minimum..=maximum).collect();
    }
    let mut scenarios = std::collections::BTreeSet::new();
    for iterations in minimum..minimum.saturating_add(width) {
        scenarios.insert(iterations);
    }
    for iterations in maximum.saturating_sub(width.saturating_sub(1))..=maximum {
        scenarios.insert(iterations);
    }
    scenarios.into_iter().collect()
}

fn loop_frontier_profile_cost(
    profile: &crate::KirTargetProfile,
    key: crate::KirCostKey,
    control: bool,
) -> Result<u32, String> {
    match profile.operation_availability(&key) {
        Some(crate::KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1 => {
            Ok(cost.cost)
        }
        Some(crate::KirOperationAvailability::Unavailable)
            if control && key.operation == crate::KirProfileOperation::Branch =>
        {
            Ok(1)
        }
        _ => Err(format!("loop frontier target cost is unavailable: {key:?}")),
    }
}

fn loop_frontier_cost_basis(
    candidate: &super::VectorizationCandidate,
    trip_estimate: LoopTripEstimate,
    profile: &crate::KirTargetProfile,
) -> Result<LoopCandidateCostBasis, String> {
    let chunk_width = u32::from(candidate.vf).saturating_mul(u32::from(candidate.uf));
    let exact_iterations = match trip_estimate {
        LoopTripEstimate::Exact { iterations } => Some(iterations),
        LoopTripEstimate::ProvenBounded { .. }
        | LoopTripEstimate::ProfileEstimated { .. }
        | LoopTripEstimate::Unknown => None,
    };
    let priced_iterations = exact_iterations.unwrap_or_else(|| {
        candidate
            .minimum_trip
            .saturating_add(chunk_width.saturating_sub(1))
    });
    let priced_groups = exact_iterations
        .map_or(candidate.minimum_trip / chunk_width, |iterations| {
            iterations / chunk_width
        });
    if priced_iterations == 0
        || priced_groups == 0
        || !candidate
            .predicted_cost
            .scalar
            .is_multiple_of(priced_iterations)
        || !candidate
            .predicted_cost
            .transformed_body
            .is_multiple_of(priced_groups)
    {
        return Err("loop frontier cost basis is not a closed iteration cost".to_string());
    }
    let branch_key = crate::KirCostKey {
        operation: crate::KirProfileOperation::Branch,
        lane: crate::KirLaneType::U32,
        lanes: 1,
        semantics: crate::KirCostSemantics::NotApplicable,
        alignment: crate::KirAlignmentClass::NotApplicable,
    };
    let epilogue_entry = match profile.operation_availability(&branch_key) {
        Some(crate::KirOperationAvailability::Legal(cost)) if cost.legalization_parts == 1 => {
            u64::from(cost.cost)
        }
        Some(crate::KirOperationAvailability::Unavailable) => 1,
        _ => return Err("loop frontier epilogue cost is unavailable".to_string()),
    };
    let persistent_add = candidate.reduction.as_ref().filter(|reduction| {
        super::vector_plan::uses_persistent_modular_i32_add(
            profile,
            candidate.vf,
            candidate.uf,
            reduction.operation,
            reduction.lane_type,
        )
    });
    let vector_only_finalizer = if let Some(reduction) = persistent_add {
        u64::from(loop_frontier_profile_cost(
            profile,
            crate::KirCostKey {
                operation: crate::KirProfileOperation::ReduceAdd,
                lane: reduction.lane_type,
                lanes: u8::try_from(candidate.vf)
                    .map_err(|_| "loop frontier reduction VF exceeds cost schema".to_string())?,
                semantics: crate::KirCostSemantics::Modular,
                alignment: crate::KirAlignmentClass::NotApplicable,
            },
            false,
        )?)
        .saturating_add(u64::from(loop_frontier_profile_cost(
            profile,
            crate::KirCostKey {
                operation: crate::KirProfileOperation::Add,
                lane: reduction.lane_type,
                lanes: 1,
                semantics: crate::KirCostSemantics::Modular,
                alignment: crate::KirAlignmentClass::NotApplicable,
            },
            false,
        )?))
        .saturating_add(epilogue_entry)
    } else {
        0
    };
    let fallback_predicate = u64::from(candidate.predicted_cost.predicates)
        .checked_sub(vector_only_finalizer)
        .ok_or_else(|| "loop frontier fallback predicate cost is not closed".to_string())?;
    Ok(LoopCandidateCostBasis {
        scalar_per_iteration: u64::from(candidate.predicted_cost.scalar / priced_iterations),
        vector_per_group: u64::from(candidate.predicted_cost.transformed_body / priced_groups),
        predicate: u64::from(candidate.predicted_cost.predicates),
        fallback_predicate,
        epilogue_entry,
    })
}

fn scenario_cost(
    candidate: &super::VectorizationCandidate,
    basis: LoopCandidateCostBasis,
    iterations: u32,
) -> (u64, u64, u64, u64) {
    let scalar_baseline = basis
        .scalar_per_iteration
        .saturating_mul(u64::from(iterations));
    if iterations < candidate.minimum_trip {
        return (
            scalar_baseline.saturating_add(basis.fallback_predicate),
            scalar_baseline,
            0,
            basis.fallback_predicate,
        );
    }
    let width = u32::from(candidate.vf).saturating_mul(u32::from(candidate.uf));
    let groups = iterations / width;
    let tail = iterations % width;
    let tail_cost = basis
        .scalar_per_iteration
        .saturating_mul(u64::from(tail))
        .saturating_add(basis.epilogue_entry.saturating_mul(u64::from(tail != 0)));
    let transformed = basis
        .vector_per_group
        .saturating_mul(u64::from(groups))
        .saturating_add(tail_cost)
        .saturating_add(basis.predicate);
    (transformed, scalar_baseline, tail_cost, 0)
}

fn rank_vector_candidate(
    profile: &crate::KirTargetProfile,
    candidate: &super::VectorizationCandidate,
    plan: &super::VectorizationPlan,
    basis: LoopCandidateCostBasis,
    scenarios: &[u32],
    trip_estimate: LoopTripEstimate,
    representative_iterations: u32,
) -> VectorCandidateProfitability {
    let added_units = plan
        .growth
        .transformed_units
        .saturating_sub(plan.growth.original_units);
    let expansion_proxy = u32::try_from(
        plan.operations
            .len()
            .saturating_add(plan.memory_groups.len())
            .saturating_add(plan.broadcast_groups.len()),
    )
    .unwrap_or(u32::MAX);
    // Charge one target-control cost unit per four added KIR units and per
    // four materialized operation/memory/broadcast expansion proxies. This is
    // a ranking penalty only; it does not affect plan validation.
    let growth_penalty = u64::from(added_units.div_ceil(4))
        .saturating_add(u64::from(expansion_proxy.div_ceil(4)))
        .saturating_mul(basis.epilogue_entry.max(1));
    let mut runtime_cost_sum = 0_u64;
    let mut scalar_baseline_sum = 0_u64;
    let mut tail_cost_sum = 0_u64;
    let mut fallback_overhead_sum = 0_u64;
    for iterations in scenarios {
        let (runtime_cost, scalar_baseline, tail_cost, fallback_overhead) =
            scenario_cost(candidate, basis, *iterations);
        let denominator = scalar_baseline.max(1);
        runtime_cost_sum = runtime_cost_sum.saturating_add(runtime_cost);
        scalar_baseline_sum = scalar_baseline_sum.saturating_add(denominator);
        tail_cost_sum = tail_cost_sum.saturating_add(tail_cost);
        fallback_overhead_sum = fallback_overhead_sum.saturating_add(fallback_overhead);
    }
    let runtime_score = (runtime_cost_sum, scalar_baseline_sum.max(1));
    let score = (
        runtime_cost_sum.saturating_add(
            growth_penalty.saturating_mul(u64::try_from(scenarios.len()).unwrap_or(u64::MAX)),
        ),
        scalar_baseline_sum.max(1),
    );
    let width = u32::from(candidate.vf).saturating_mul(u32::from(candidate.uf));
    let representative_is_scalar_fallback = representative_iterations < candidate.minimum_trip;
    let (representative_mode, representative_groups, representative_tail) =
        if representative_is_scalar_fallback {
            ("scalar-fallback", 0, 0)
        } else {
            (
                "vector",
                representative_iterations / width,
                representative_iterations % width,
            )
        };
    let explanation = format!(
        "trip={};scenarios={};representative={};mode={};groups={};tail={};scalar/iteration={};vector/group={};tail-cost={};fallback-overhead={};runtime={}/{};score={}/{};growth=+{};expansion={};penalty={}",
        trip_estimate.stable_text(),
        scenarios.len(),
        representative_iterations,
        representative_mode,
        representative_groups,
        representative_tail,
        basis.scalar_per_iteration,
        basis.vector_per_group,
        tail_cost_sum,
        fallback_overhead_sum,
        runtime_score.0,
        runtime_score.1,
        score.0,
        score.1,
        added_units,
        expansion_proxy,
        growth_penalty,
    );
    VectorCandidateProfitability {
        candidate_key: candidate.key.clone(),
        target_frontend_penalty: exceeds_x86_widening_cast_frontend_budget(profile, candidate),
        score,
        runtime_score,
        added_units,
        expansion_proxy,
        tail_cost_sum,
        explanation,
    }
}

fn rank_slp_candidate(
    candidate: &super::SlpCandidate,
    plan: &super::SlpPlan,
    scalar_per_iteration: u64,
    scenarios: &[u32],
    representative_iterations: u32,
    growth_unit: u64,
) -> VectorCandidateProfitability {
    let transformed_per_iteration = scalar_per_iteration
        .saturating_sub(u64::from(plan.cost.scalar))
        .saturating_add(u64::from(plan.cost.total));
    let added_units = plan
        .growth
        .transformed_units
        .saturating_sub(plan.growth.original_units);
    let expansion_proxy = u32::try_from(
        plan.vector_instructions
            .len()
            .saturating_add(plan.setup_instructions.len())
            .saturating_add(plan.extracts.len()),
    )
    .unwrap_or(u32::MAX);
    let growth_penalty = u64::from(added_units.div_ceil(4))
        .saturating_add(u64::from(expansion_proxy.div_ceil(4)))
        .saturating_mul(growth_unit.max(1));
    let mut runtime_cost_sum = 0_u64;
    let mut scalar_baseline_sum = 0_u64;
    for iterations in scenarios {
        runtime_cost_sum = runtime_cost_sum
            .saturating_add(transformed_per_iteration.saturating_mul(u64::from(*iterations)));
        scalar_baseline_sum = scalar_baseline_sum.saturating_add(
            scalar_per_iteration
                .saturating_mul(u64::from(*iterations))
                .max(1),
        );
    }
    let runtime_score = (runtime_cost_sum, scalar_baseline_sum.max(1));
    let score = (
        runtime_cost_sum.saturating_add(
            growth_penalty.saturating_mul(u64::try_from(scenarios.len()).unwrap_or(u64::MAX)),
        ),
        scalar_baseline_sum.max(1),
    );
    VectorCandidateProfitability {
        candidate_key: candidate.key.clone(),
        target_frontend_penalty: false,
        score,
        runtime_score,
        added_units,
        expansion_proxy,
        tail_cost_sum: 0,
        explanation: format!(
            "trip={};scenarios={};representative={};runtime={}/{};score={}/{};growth=+{};expansion={};penalty={}",
            "shared-loop-scenarios",
            scenarios.len(),
            representative_iterations,
            runtime_score.0,
            runtime_score.1,
            score.0,
            score.1,
            added_units,
            expansion_proxy,
            growth_penalty,
        ),
    }
}

fn ratio_cmp(left: (u64, u64), right: (u64, u64)) -> std::cmp::Ordering {
    u128::from(left.0)
        .saturating_mul(u128::from(right.1))
        .cmp(&u128::from(right.0).saturating_mul(u128::from(left.1)))
}

fn compare_vector_profitability(
    left: &VectorCandidateProfitability,
    right: &VectorCandidateProfitability,
) -> std::cmp::Ordering {
    left.target_frontend_penalty
        .cmp(&right.target_frontend_penalty)
        .then_with(|| ratio_cmp(left.score, right.score))
        .then_with(|| ratio_cmp(left.runtime_score, right.runtime_score))
        .then_with(|| left.added_units.cmp(&right.added_units))
        .then_with(|| left.expansion_proxy.cmp(&right.expansion_proxy))
        .then_with(|| left.candidate_key_uf().cmp(&right.candidate_key_uf()))
        .then_with(|| left.candidate_key_vf().cmp(&right.candidate_key_vf()))
        .then_with(|| left.candidate_key.cmp(&right.candidate_key))
}

impl VectorCandidateProfitability {
    fn nonwinner_reason(&self, winner: &Self) -> &'static str {
        if ratio_cmp(self.runtime_score, winner.runtime_score).is_le()
            && ratio_cmp(self.score, winner.score).is_gt()
        {
            "code-growth"
        } else if ratio_cmp(self.runtime_score, winner.runtime_score).is_gt()
            && self.tail_cost_sum > winner.tail_cost_sum
            && self.runtime_score.0.saturating_sub(self.tail_cost_sum)
                <= winner.runtime_score.0.saturating_sub(winner.tail_cost_sum)
        {
            "tail-cost"
        } else {
            "higher-cost-loop-alternative"
        }
    }

    fn candidate_key_uf(&self) -> u8 {
        match &self.candidate_key {
            super::CandidateKey::LoopFrontier { uf, .. } => *uf,
            _ => u8::MAX,
        }
    }

    fn candidate_key_vf(&self) -> u16 {
        match &self.candidate_key {
            super::CandidateKey::LoopFrontier { vf, .. } => *vf,
            _ => u16::MAX,
        }
    }
}

fn exceeds_x86_widening_cast_frontend_budget(
    profile: &crate::KirTargetProfile,
    candidate: &super::VectorizationCandidate,
) -> bool {
    matches!(
        profile.target_identity(),
        crate::KirTargetIdentity::Native { triple } if triple.starts_with("x86_64-")
    ) && candidate.uf > 2
        && candidate.operations.iter().any(|operation| {
            operation.operation == crate::KirProfileOperation::Cast
                && operation.lane_type == crate::KirLaneType::U32
                && operation.result_lane_type == crate::KirLaneType::F64
        })
}

#[derive(Default)]
struct StencilPeelFrontierResult {
    accepted: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn run_stencil_peel_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<StencilPeelFrontierResult, String> {
    let mut result = StencilPeelFrontierResult::default();
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let mut candidates = discover_stencil_peel_candidates(state);
        candidates.sort_by_key(|candidate| (candidate.function, candidate.header));
        let Some(candidate) = candidates
            .into_iter()
            .find(|candidate| processed.insert((candidate.function, candidate.header)))
        else {
            break;
        };
        let key = super::CandidateKey::LoopFrontier {
            function: candidate.function,
            loop_id: candidate.loop_id,
            kind: super::LoopCandidateKind::BoundaryPeel,
            variant: super::LoopCandidateVariant::Scalar,
            vf: 1,
            uf: 1,
        };
        let prepared = match prepare_stencil_peel_trial(state, &candidate) {
            Ok(prepared) => prepared,
            Err(reason) => {
                audit.record_noncommitting_attempt(
                    key,
                    CandidateBudgetCharge::single(candidate.function, 16, 32),
                    CandidateDisposition::Rejected,
                    &reason,
                )?;
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "stencil-boundary-peel".to_string(),
                    reason,
                });
                continue;
            }
        };
        let plan = prepared.plan;
        let charge = prepared.charge;
        let proposed = prepared.trial;
        match execute_verified_transaction_with_disposition(
            state,
            audit,
            key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_stencil_peel_independently(pre, trial, &plan, &charge),
        ) {
            TransactionOutcome::Committed => {
                result.accepted = result.accepted.saturating_add(1);
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "stencil-boundary-peel".to_string(),
                    reason: "independent-check-or-budget-rejected".to_string(),
                });
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    Ok(result)
}

#[derive(Default)]
struct WasmInvariantLoadFrontierResult {
    accepted: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn run_wasm_invariant_load_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<WasmInvariantLoadFrontierResult, String> {
    let mut result = WasmInvariantLoadFrontierResult::default();
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let discovery = discover_wasm_invariant_load_candidates(state);
        result
            .fallbacks
            .extend(
                discovery
                    .fallbacks
                    .into_iter()
                    .map(|fallback| KirAnalysisFallback {
                        function: fallback.function,
                        pass: "wasm-invariant-load".to_string(),
                        reason: fallback.reason,
                    }),
            );
        let Some(candidate) = discovery
            .candidates
            .into_iter()
            .find(|candidate| processed.insert(candidate.key.clone()))
        else {
            break;
        };
        let key = candidate.key.clone();
        let prepared = match prepare_wasm_invariant_load_trial(state, &candidate) {
            Ok(prepared) => prepared,
            Err(reason) => {
                audit.record_noncommitting_attempt(
                    key,
                    CandidateBudgetCharge::single(candidate.function, 16, 32),
                    CandidateDisposition::Rejected,
                    &reason,
                )?;
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-invariant-load".to_string(),
                    reason,
                });
                continue;
            }
        };
        let plan = prepared.plan;
        let charge = prepared.charge;
        let proposed = prepared.trial;
        match execute_verified_transaction_with_disposition(
            state,
            audit,
            key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_wasm_invariant_load_trial_independently(pre, trial, &plan, &charge),
        ) {
            TransactionOutcome::Committed => {
                result.accepted = result.accepted.saturating_add(1);
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-invariant-load".to_string(),
                    reason: "independent-check-or-budget-rejected".to_string(),
                });
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

#[derive(Default)]
struct WasmRuntimeScalarUnrollFrontierResult {
    accepted: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn run_wasm_runtime_scalar_unroll_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<WasmRuntimeScalarUnrollFrontierResult, String> {
    let mut result = WasmRuntimeScalarUnrollFrontierResult::default();
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let mut candidates = Vec::new();
        for function in &state.module().functions {
            let loops = analyze_canonical_loops_for_discovery(function);
            let discovery = discover_wasm_runtime_scalar_unroll_candidates(state, &loops.loops);
            result
                .fallbacks
                .extend(
                    discovery
                        .fallbacks
                        .into_iter()
                        .map(|fallback| KirAnalysisFallback {
                            function: fallback.function,
                            pass: "wasm-runtime-scalar-unroll".to_string(),
                            reason: fallback.reason,
                        }),
                );
            candidates.extend(discovery.candidates);
        }
        candidates.sort_by(|left, right| left.key.cmp(&right.key));
        let Some(candidate) = candidates
            .into_iter()
            .find(|candidate| processed.insert(candidate.key.clone()))
        else {
            break;
        };
        let key = candidate.key.clone();
        let prepared = match prepare_wasm_runtime_scalar_unroll_trial(state, &candidate) {
            Ok(prepared) => prepared,
            Err(reason) => {
                audit.record_noncommitting_attempt(
                    key,
                    CandidateBudgetCharge::single(candidate.function, 16, 32),
                    CandidateDisposition::Rejected,
                    &reason,
                )?;
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-runtime-scalar-unroll".to_string(),
                    reason,
                });
                continue;
            }
        };
        let plan = prepared.plan;
        let charge = prepared.charge;
        let proposed = prepared.trial;
        match execute_verified_transaction_with_disposition(
            state,
            audit,
            key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_wasm_runtime_scalar_unroll_independently(pre, trial, &plan, &charge),
        ) {
            TransactionOutcome::Committed => {
                result.accepted = result.accepted.saturating_add(1);
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-runtime-scalar-unroll".to_string(),
                    reason: "independent-check-or-budget-rejected".to_string(),
                });
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

#[derive(Default)]
struct DecisionTreeVectorFrontierResult {
    accepted: u32,
    rejected: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn run_decision_tree_vector_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<DecisionTreeVectorFrontierResult, String> {
    let mut result = DecisionTreeVectorFrontierResult::default();
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let discovery = discover_wasm_decision_tree_candidates(state);
        result
            .fallbacks
            .extend(
                discovery
                    .fallbacks
                    .into_iter()
                    .map(|fallback| KirAnalysisFallback {
                        function: fallback.function,
                        pass: "wasm-decision-tree-vector".to_string(),
                        reason: fallback.reason,
                    }),
            );
        let Some(candidate) = discovery
            .candidates
            .into_iter()
            .find(|candidate| processed.insert(candidate.key.clone()))
        else {
            break;
        };
        let key = candidate.key.clone();
        let prepared = match prepare_decision_tree_vector_trial(state, &candidate) {
            Ok(prepared) => prepared,
            Err(reason) => {
                audit.record_noncommitting_attempt(
                    key,
                    CandidateBudgetCharge::single(candidate.function, 16, 32),
                    CandidateDisposition::Rejected,
                    &reason,
                )?;
                result.rejected = result.rejected.saturating_add(1);
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-decision-tree-vector".to_string(),
                    reason,
                });
                continue;
            }
        };
        let plan = prepared.plan;
        let charge = prepared.charge;
        let proposed = prepared.trial;
        match execute_verified_transaction_with_disposition(
            state,
            audit,
            key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_decision_tree_vector_trial_independently(pre, trial, &plan, &charge),
        ) {
            TransactionOutcome::Committed => {
                result.accepted = result.accepted.saturating_add(1);
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.rejected = result.rejected.saturating_add(1);
                result.fallbacks.push(KirAnalysisFallback {
                    function: candidate.function,
                    pass: "wasm-decision-tree-vector".to_string(),
                    reason: "independent-check-or-budget-rejected".to_string(),
                });
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

fn run_loop_simd_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
    pgo: Option<&super::CkPgoOptimizerPlan>,
    defer_to_llvm: bool,
) -> Result<VectorFrontierResult, String> {
    let mut result = VectorFrontierResult::default();
    let native_consumer = matches!(
        state.module().config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    );
    let wasm_simd128_consumer = state.module().config.consumer == crate::KirConsumer::WebAssembly
        && state.module().profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128)
        && state.module().profile.vector_operations_enabled();
    if !native_consumer && !wasm_simd128_consumer {
        return Ok(result);
    }
    if defer_to_llvm && native_consumer {
        for function in &state.module().functions {
            let loops = analyze_canonical_loops_for_discovery(function);
            result.fallbacks.extend(
                loops
                    .loops
                    .iter()
                    .filter(|descriptor| descriptor.innermost)
                    .map(|_descriptor| KirAnalysisFallback {
                        function: function.id,
                        pass: "loop-simd".to_string(),
                        reason: "multiversion-loop-deferred-to-native-loop-vectorizer".to_string(),
                    }),
            );
        }
        return Ok(result);
    }
    let mut processed = std::collections::BTreeSet::new();
    let mut scalar_analysis_cache = std::collections::BTreeMap::new();
    loop {
        let discovery = discover_vectorization_candidates(state);
        result
            .fallbacks
            .extend(
                discovery
                    .fallbacks
                    .into_iter()
                    .map(|fallback| KirAnalysisFallback {
                        function: fallback.function,
                        pass: "loop-simd".to_string(),
                        reason: fallback.reason,
                    }),
            );
        let cost_failures = discovery.cost_failures;
        let Some(loop_identity) = discovery
            .candidates
            .iter()
            .map(|candidate| (candidate.function, candidate.header))
            .chain(
                cost_failures
                    .iter()
                    .filter_map(|failure| match &failure.key {
                        super::CandidateKey::LoopFrontier { function, .. } => {
                            Some((*function, failure.header))
                        }
                        _ => None,
                    }),
            )
            .filter(|identity| !processed.contains(identity))
            .min()
        else {
            break;
        };
        processed.insert(loop_identity);
        let loop_candidates = discovery
            .candidates
            .into_iter()
            .filter(|candidate| (candidate.function, candidate.header) == loop_identity)
            .collect::<Vec<_>>();
        for failure in cost_failures
            .into_iter()
            .filter(|failure| match &failure.key {
                super::CandidateKey::LoopFrontier { function, .. } => {
                    (*function, failure.header) == loop_identity
                }
                _ => false,
            })
        {
            if !audit.contains_key(&failure.key) {
                audit.record_noncommitting_attempt(
                    failure.key.clone(),
                    CandidateBudgetCharge::single(loop_identity.0, 1, 1),
                    CandidateDisposition::Rejected,
                    &failure.reason,
                )?;
                result.rejected = result.rejected.saturating_add(1);
            }
        }
        if loop_candidates.is_empty() {
            continue;
        }
        let trip_estimate = classify_loop_trip_estimate(
            state,
            &loop_candidates[0],
            pgo,
            &mut scalar_analysis_cache,
        );
        let profile_scalar_reason = if matches!(
            trip_estimate,
            LoopTripEstimate::Exact { .. } | LoopTripEstimate::ProvenBounded { .. }
        ) {
            None
        } else {
            pgo.and_then(|profile| {
                let below_every_vector_threshold = |maximum: u32| {
                    loop_candidates
                        .iter()
                        .all(|candidate| maximum < candidate.minimum_trip)
                };
                if profile
                    .loop_maximum_trip(loop_identity.0, loop_identity.1)
                    .is_some_and(below_every_vector_threshold)
                {
                    return Some("profile-short-trip-retains-scalar");
                }
                loop_candidates.first().and_then(|candidate| {
                    profile
                        .slice_length_maximum(state.module(), candidate.function, candidate.bound)
                        .filter(|maximum| below_every_vector_threshold(*maximum))
                        .map(|_| "profile-short-slice-retains-scalar")
                })
            })
        };
        if let Some(profile_scalar_reason) = profile_scalar_reason {
            for candidate in loop_candidates {
                let charge = CandidateBudgetCharge::single(
                    candidate.function,
                    candidate.predicted_cost.scalar.saturating_add(8),
                    candidate
                        .predicted_cost
                        .scalar
                        .saturating_mul(2)
                        .saturating_add(16),
                );
                audit.record_noncommitting_attempt(
                    candidate.key,
                    charge,
                    CandidateDisposition::NonWinner,
                    profile_scalar_reason,
                )?;
            }
            result.scalar_fallbacks = result.scalar_fallbacks.saturating_add(1);
            result.fallbacks.push(KirAnalysisFallback {
                function: loop_identity.0,
                pass: "loop-simd".to_string(),
                reason: profile_scalar_reason.to_string(),
            });
            continue;
        }
        let width = maximum_candidate_width(&loop_candidates);
        let representative_iterations = trip_estimate.representative(&loop_candidates);
        let scalar_cost_basis =
            loop_frontier_cost_basis(&loop_candidates[0], trip_estimate, &state.module().profile)?;
        let growth_unit = scalar_cost_basis.epilogue_entry;
        let scalar_body_cost = u32::try_from(scalar_cost_basis.scalar_per_iteration)
            .map_err(|_| "loop frontier scalar body cost exceeds cost schema".to_string())?;
        let mut checked = Vec::new();
        for candidate in loop_candidates {
            let prepared = match kir_passes::materialize_vectorization_trial(state, &candidate) {
                Ok(prepared) => prepared,
                Err(reason) => {
                    let charge = CandidateBudgetCharge::single(
                        candidate.function,
                        candidate.predicted_cost.scalar.saturating_add(8),
                        candidate
                            .predicted_cost
                            .scalar
                            .saturating_mul(2)
                            .saturating_add(16),
                    );
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "loop-simd".to_string(),
                        reason,
                    });
                    continue;
                }
            };
            match check_vectorization_trial_independently(
                state,
                &prepared.trial,
                &prepared.plan,
                &prepared.charge,
            ) {
                Ok(()) => {
                    let basis = loop_frontier_cost_basis(
                        &candidate,
                        trip_estimate,
                        &state.module().profile,
                    )?;
                    checked.push((basis, candidate, prepared));
                }
                Err(super::TransactionCheckError::Reject(reason)) => {
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        prepared.charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "loop-simd".to_string(),
                        reason,
                    });
                }
                Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
            }
        }
        // Keep the original frontier anchors. Only checked trials contribute
        // group prices when deciding whether to extend the common window.
        let steady_groups =
            (native_consumer && trip_estimate == LoopTripEstimate::Unknown).then(|| {
                native_steady_groups(
                    width,
                    checked
                        .iter()
                        .map(|(basis, c, _)| (c.vf, c.uf, c.minimum_trip, basis.vector_per_group)),
                )
            });
        let scenarios = loop_profitability_scenarios(
            trip_estimate,
            representative_iterations,
            width,
            steady_groups,
        );
        let mut vector_alternatives = Vec::with_capacity(checked.len());
        for (basis, candidate, prepared) in checked {
            let rank = rank_vector_candidate(
                &state.module().profile,
                &candidate,
                &prepared.plan,
                basis,
                &scenarios,
                trip_estimate,
                representative_iterations,
            );
            vector_alternatives.push((
                rank,
                candidate,
                prepared,
                scalar_body_cost,
                representative_iterations,
            ));
        }
        vector_alternatives.sort_by(|left, right| compare_vector_profitability(&left.0, &right.0));
        let Some((_, representative, _, scalar_body_cost, iterations)) =
            vector_alternatives.first()
        else {
            continue;
        };
        let loop_slp = if native_consumer {
            let protected = state.proofs().instruction_dependencies();
            state
                .module()
                .functions
                .iter()
                .find(|function| function.id == representative.function)
                .into_iter()
                .flat_map(|function| discover_slp_candidates(function, &protected).candidates)
                .filter(|slp| slp.block == representative.body)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut slp_alternatives = Vec::new();
        for slp_candidate in loop_slp {
            let slp = match kir_passes::materialize_slp_trial(state, &slp_candidate) {
                Ok(slp) => slp,
                Err(reason) => {
                    audit.record_noncommitting_attempt(
                        slp_candidate.key.clone(),
                        slp_fallback_charge(&slp_candidate),
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.slp_rejected = result.slp_rejected.saturating_add(1);
                    continue;
                }
            };
            match check_slp_plan_independently(state, &slp.trial, &slp.plan, &slp.charge) {
                Ok(()) => {
                    let rank = rank_slp_candidate(
                        &slp_candidate,
                        &slp.plan,
                        u64::from(*scalar_body_cost),
                        &scenarios,
                        *iterations,
                        growth_unit,
                    );
                    slp_alternatives.push((rank, slp_candidate, slp));
                }
                Err(super::TransactionCheckError::Reject(reason)) => {
                    audit.record_noncommitting_attempt(
                        slp_candidate.key,
                        slp.charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.slp_rejected = result.slp_rejected.saturating_add(1);
                }
                Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
            }
        }
        slp_alternatives.sort_by(|left, right| compare_vector_profitability(&left.0, &right.0));
        let (vector_rank, _, _, _, _) = vector_alternatives
            .first()
            .expect("non-empty vector frontier");
        let slp_wins = slp_alternatives.first().is_some_and(|(slp_rank, _, _)| {
            compare_vector_profitability(slp_rank, vector_rank).is_lt()
        });
        if slp_wins {
            let (winner_rank, winner_candidate, winner) = slp_alternatives.remove(0);
            for (rank, nonwinner_candidate, nonwinner) in slp_alternatives {
                audit.record_noncommitting_attempt(
                    nonwinner_candidate.key,
                    nonwinner.charge,
                    CandidateDisposition::NonWinner,
                    rank.nonwinner_reason(&winner_rank),
                )?;
                result.slp_nonwinners = result.slp_nonwinners.saturating_add(1);
            }
            for (rank, candidate, prepared, _, _) in vector_alternatives {
                let reason = rank.nonwinner_reason(&winner_rank);
                audit.record_noncommitting_attempt(
                    candidate.key.clone(),
                    prepared.charge.clone(),
                    CandidateDisposition::NonWinner,
                    reason,
                )?;
                result.explanations.push(vector_plan_explanation(
                    candidate.key,
                    &prepared.plan,
                    CandidateDisposition::NonWinner,
                    reason,
                    &rank.explanation,
                ));
            }
            let plan = winner.plan.clone();
            let charge = winner.charge.clone();
            let proposed = winner.trial;
            let outcome = execute_verified_transaction_with_disposition(
                state,
                audit,
                winner_candidate.key,
                charge.clone(),
                CandidateDisposition::Accepted,
                move |trial| {
                    *trial = proposed;
                    Ok(())
                },
                |pre, trial| check_slp_plan_independently(pre, trial, &plan, &charge),
            );
            match outcome {
                TransactionOutcome::Committed => {
                    scalar_analysis_cache.clear();
                    result.changed = true;
                    result.slp_winners = result.slp_winners.saturating_add(1);
                }
                TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                    result.slp_rejected = result.slp_rejected.saturating_add(1);
                }
                TransactionOutcome::CompilerError(error) => return Err(error),
            }
            continue;
        }
        for (_, slp_candidate, slp) in slp_alternatives {
            audit.record_noncommitting_attempt(
                slp_candidate.key,
                slp.charge,
                CandidateDisposition::NonWinner,
                "higher-cost-loop-alternative",
            )?;
            result.slp_nonwinners = result.slp_nonwinners.saturating_add(1);
        }
        let (winner_rank, candidate, prepared, _, _) = vector_alternatives.remove(0);
        for (rank, nonwinner_candidate, nonwinner, _, _) in vector_alternatives {
            let reason = rank.nonwinner_reason(&winner_rank);
            audit.record_noncommitting_attempt(
                nonwinner_candidate.key.clone(),
                nonwinner.charge,
                CandidateDisposition::NonWinner,
                reason,
            )?;
            result.explanations.push(vector_plan_explanation(
                nonwinner_candidate.key,
                &nonwinner.plan,
                CandidateDisposition::NonWinner,
                reason,
                &rank.explanation,
            ));
        }
        let plan = prepared.plan.clone();
        let charge = prepared.charge.clone();
        let proposed = prepared.trial;
        let candidate_key = candidate.key.clone();
        let outcome = execute_verified_transaction_with_disposition(
            state,
            audit,
            candidate.key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_vectorization_trial_independently(pre, trial, &plan, &charge),
        );
        match outcome {
            TransactionOutcome::Committed => {
                scalar_analysis_cache.clear();
                result.changed = true;
                result.accepted = result.accepted.saturating_add(1);
                result.scalar_fallbacks = result.scalar_fallbacks.saturating_add(1);
                result.explanations.push(vector_plan_explanation(
                    candidate_key,
                    &plan,
                    CandidateDisposition::Accepted,
                    "accepted",
                    &winner_rank.explanation,
                ));
            }
            TransactionOutcome::Rejected => {
                result.rejected = result.rejected.saturating_add(1);
                result.explanations.push(vector_plan_explanation(
                    candidate_key,
                    &plan,
                    CandidateDisposition::Rejected,
                    "independent-check-rejected",
                    &winner_rank.explanation,
                ));
            }
            TransactionOutcome::BudgetExhausted => {
                result.rejected = result.rejected.saturating_add(1);
                result.explanations.push(vector_plan_explanation(
                    candidate_key,
                    &plan,
                    CandidateDisposition::BudgetExhausted,
                    "budget-exhausted",
                    &winner_rank.explanation,
                ));
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

fn run_unroll_frontier(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<UnrollFrontierResult, String> {
    let mut result = UnrollFrontierResult::default();
    let native_consumer = matches!(
        state.module().config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    );
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let mut candidates = Vec::new();
        for function in &state.module().functions {
            let loops = super::analyze_canonical_loops_for_discovery(function);
            let discovery = discover_unroll_candidates(function, &loops.loops);
            result
                .fallbacks
                .extend(
                    discovery
                        .fallbacks
                        .into_iter()
                        .map(|fallback| KirAnalysisFallback {
                            function: fallback.function,
                            pass: "unroll".to_string(),
                            reason: fallback.reason,
                        }),
                );
            candidates.extend(discovery.candidates);
        }
        candidates.sort_by(|left, right| left.key.cmp(&right.key));
        let Some(next) = candidates
            .iter()
            .find(|candidate| !processed.contains(&(candidate.function, candidate.header)))
            .map(|candidate| (candidate.function, candidate.header, candidate.loop_id))
        else {
            break;
        };
        processed.insert((next.0, next.1));
        let group = candidates
            .into_iter()
            .filter(|candidate| {
                candidate.function == next.0
                    && candidate.header == next.1
                    && candidate.loop_id == next.2
            })
            .collect::<Vec<_>>();
        let mut accepted = Vec::<UnrollFrontierAlternative>::new();
        for candidate in group {
            let prepared = match kir_passes::materialize_unroll_trial(state, &candidate) {
                Ok(prepared) => prepared,
                Err(reason)
                    if matches!(
                        reason.as_str(),
                        "unroll-certificate-dependency"
                            | "partial-unroll-requires-strict-unit-induction"
                    ) =>
                {
                    let charge = unroll_fallback_charge(&candidate);
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "unroll".to_string(),
                        reason,
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            match super::check_unroll_structure_independently(
                state,
                &prepared.trial,
                &prepared.plan,
                &prepared.charge,
            ) {
                Ok(()) => {}
                Err(super::TransactionCheckError::Reject(reason)) => {
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        prepared.charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "unroll".to_string(),
                        reason,
                    });
                    continue;
                }
                Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
            }
            match check_unroll_plan_independently(
                state,
                &prepared.trial,
                &prepared.plan,
                &prepared.charge,
            ) {
                Ok(()) => {
                    let final_units = prepared
                        .trial
                        .module()
                        .functions
                        .iter()
                        .find(|function| function.id == candidate.function)
                        .map(kir_function_units)
                        .ok_or_else(|| "unroll trial function disappeared".to_string())?;
                    accepted.push(UnrollFrontierAlternative {
                        candidate: candidate.clone(),
                        unroll: prepared.clone(),
                        slp: None,
                        key: candidate.key.clone(),
                        cost: prepared.plan.cost,
                        charge: prepared.charge.clone(),
                        final_units,
                    });
                }
                Err(super::TransactionCheckError::Reject(reason)) => {
                    audit.record_noncommitting_attempt(
                        candidate.key.clone(),
                        prepared.charge.clone(),
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                }
                Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
            }

            let protected = prepared.trial.proofs().instruction_dependencies();
            let function = prepared
                .trial
                .module()
                .functions
                .iter()
                .find(|function| function.id == candidate.function)
                .ok_or_else(|| "unroll trial function disappeared before SLP".to_string())?;
            let mut slp_candidates = if native_consumer {
                discover_slp_candidates(function, &protected).candidates
            } else {
                Vec::new()
            };
            slp_candidates.sort_by(|left, right| left.key.cmp(&right.key));
            let mut seen_lanes = std::collections::BTreeSet::new();
            for slp_candidate in slp_candidates
                .into_iter()
                .filter(|slp| seen_lanes.insert(slp.lanes))
            {
                let kind = if candidate.full {
                    super::LoopCandidateKind::FullUnroll
                } else {
                    super::LoopCandidateKind::PartialUnroll
                };
                let combined_key = super::CandidateKey::LoopFrontier {
                    function: candidate.function,
                    loop_id: candidate.loop_id,
                    kind,
                    variant: super::LoopCandidateVariant::Slp,
                    vf: slp_candidate.lanes,
                    uf: candidate.factor,
                };
                let slp = match kir_passes::materialize_slp_trial(&prepared.trial, &slp_candidate) {
                    Ok(slp) => slp,
                    Err(reason) => {
                        audit.record_noncommitting_attempt(
                            combined_key,
                            slp_fallback_charge(&slp_candidate),
                            CandidateDisposition::Rejected,
                            &reason,
                        )?;
                        result.rejected = result.rejected.saturating_add(1);
                        continue;
                    }
                };
                let combined_cost = super::combined_unroll_slp_cost(&prepared.plan, &slp.plan);
                let combined_charge = CandidateBudgetCharge::single(
                    candidate.function,
                    prepared
                        .charge
                        .proposer_units
                        .saturating_add(slp.charge.proposer_units),
                    prepared
                        .charge
                        .checker_units
                        .saturating_add(slp.charge.checker_units),
                );
                match super::check_unroll_slp_trial_independently(
                    state,
                    &prepared.trial,
                    &slp.trial,
                    &prepared.plan,
                    &prepared.charge,
                    &slp.plan,
                    &slp.charge,
                    combined_cost,
                    &combined_charge,
                ) {
                    Ok(()) => accepted.push(UnrollFrontierAlternative {
                        candidate: candidate.clone(),
                        unroll: prepared.clone(),
                        slp: Some(slp.clone()),
                        key: combined_key,
                        cost: combined_cost,
                        charge: combined_charge,
                        final_units: slp.plan.growth.transformed_units,
                    }),
                    Err(super::TransactionCheckError::Reject(reason)) => {
                        audit.record_noncommitting_attempt(
                            combined_key,
                            combined_charge,
                            CandidateDisposition::Rejected,
                            &reason,
                        )?;
                        result.rejected = result.rejected.saturating_add(1);
                    }
                    Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
                }
            }
        }
        accepted.sort_by(|left, right| {
            (
                left.cost.total,
                left.final_units,
                left.candidate.factor,
                &left.key,
            )
                .cmp(&(
                    right.cost.total,
                    right.final_units,
                    right.candidate.factor,
                    &right.key,
                ))
        });
        let Some(winner) = accepted.first().cloned() else {
            continue;
        };
        for alternative in accepted.into_iter().skip(1) {
            audit.record_noncommitting_attempt(
                alternative.key,
                alternative.charge,
                CandidateDisposition::NonWinner,
                "higher-cost-unroll-alternative",
            )?;
        }
        let combined = winner.slp.is_some();
        let outcome = if let Some(slp) = winner.slp.clone() {
            let intermediate = winner.unroll.trial.clone();
            let final_state = slp.trial;
            let unroll_plan = winner.unroll.plan.clone();
            let unroll_charge = winner.unroll.charge.clone();
            let slp_plan = slp.plan;
            let slp_charge = slp.charge;
            let combined_cost = winner.cost;
            let combined_charge = winner.charge.clone();
            execute_verified_transaction_with_disposition(
                state,
                audit,
                winner.key.clone(),
                combined_charge.clone(),
                CandidateDisposition::Accepted,
                move |trial| {
                    *trial = final_state;
                    Ok(())
                },
                move |pre, trial| {
                    super::check_unroll_slp_trial_independently(
                        pre,
                        &intermediate,
                        trial,
                        &unroll_plan,
                        &unroll_charge,
                        &slp_plan,
                        &slp_charge,
                        combined_cost,
                        &combined_charge,
                    )
                },
            )
        } else {
            let plan = winner.unroll.plan.clone();
            let charge = winner.charge.clone();
            let proposed = winner.unroll.trial.clone();
            execute_verified_transaction_with_disposition(
                state,
                audit,
                winner.key.clone(),
                charge.clone(),
                CandidateDisposition::Accepted,
                move |trial| {
                    *trial = proposed;
                    Ok(())
                },
                |pre, trial| check_unroll_plan_independently(pre, trial, &plan, &charge),
            )
        };
        match outcome {
            TransactionOutcome::Committed => {
                result.changed = true;
                if combined {
                    result.slp = result.slp.saturating_add(1);
                }
                if winner.candidate.full {
                    result.full = result.full.saturating_add(1);
                } else if winner.candidate.factor == 2 {
                    result.factor_2 = result.factor_2.saturating_add(1);
                } else {
                    result.factor_4 = result.factor_4.saturating_add(1);
                }
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.rejected = result.rejected.saturating_add(1);
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

fn cached_frontier_loop_analysis<'a>(
    function: &KirFunction,
    index: usize,
    cached: Option<&'a [super::CanonicalLoopAnalysis]>,
) -> Option<&'a super::CanonicalLoopAnalysis> {
    cached?
        .get(index)
        .filter(|analysis| analysis.function == Some(function.id))
}

fn no_op_native_frontiers(
    module: &KirModule,
    cached_loop_analyses: Option<&[super::CanonicalLoopAnalysis]>,
) -> Option<Vec<KirAnalysisFallback>> {
    let native = matches!(
        module.config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    );
    let wasm_simd128_frontier_enabled = module.config.consumer == crate::KirConsumer::WebAssembly
        && module.profile.wasm_features() == Some(crate::KirWasmFeatures::Simd128)
        && module.profile.vector_operations_enabled();
    let vector_and_slp_are_noops = !wasm_simd128_frontier_enabled
        && (!native
            || (module.config.sanitizer_mode == crate::KirSanitizerMode::Disabled
                && module.config.overflow_mode == crate::KirOverflowMode::Unchecked
                && module.config.bounds_mode == crate::KirBoundsMode::Unchecked
                && !module.profile.vector_operations_enabled()));
    if !vector_and_slp_are_noops {
        return None;
    }

    let mut fallbacks = Vec::new();
    for (index, function) in module.functions.iter().enumerate() {
        let recomputed;
        let loops = if let Some(cached) =
            cached_frontier_loop_analysis(function, index, cached_loop_analyses)
        {
            cached
        } else {
            recomputed = super::analyze_canonical_loops_for_discovery(function);
            &recomputed
        };
        let discovery = discover_unroll_candidates(function, &loops.loops);
        if !discovery.candidates.is_empty() {
            return None;
        }
        fallbacks.extend(
            discovery
                .fallbacks
                .into_iter()
                .map(|fallback| KirAnalysisFallback {
                    function: fallback.function,
                    pass: "unroll".to_string(),
                    reason: fallback.reason,
                }),
        );
    }
    fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    fallbacks.dedup();
    Some(fallbacks)
}

fn unroll_fallback_charge(candidate: &super::UnrollCandidate) -> CandidateBudgetCharge {
    let emitted_iterations = if candidate.full {
        candidate.trip_count
    } else {
        u32::from(candidate.factor).saturating_add(u32::from(candidate.remainder))
    };
    let mappings = emitted_iterations.saturating_mul(candidate.body_units);
    CandidateBudgetCharge::single(
        candidate.function,
        8_u32
            .saturating_add(candidate.body_units.saturating_add(2))
            .saturating_add(mappings),
        16_u32
            .saturating_add(candidate.body_units.saturating_add(2))
            .saturating_add(mappings.saturating_mul(2)),
    )
}

#[derive(Debug, Default)]
struct SlpStagingResult {
    changed: bool,
    accepted: u32,
    rejected: u32,
    fallbacks: Vec<KirAnalysisFallback>,
}

fn run_residual_slp_staging(
    state: &mut KirVerifiedProgramState,
    audit: &mut KirOptimizationAuditState,
) -> Result<SlpStagingResult, String> {
    let mut result = SlpStagingResult::default();
    if !matches!(
        state.module().config.consumer,
        crate::KirConsumer::NativeLibrary | crate::KirConsumer::NativeExecutable
    ) {
        return Ok(result);
    }
    let mut processed = std::collections::BTreeSet::new();
    loop {
        let protected = state.proofs().instruction_dependencies();
        let mut candidates = state
            .module()
            .functions
            .iter()
            .flat_map(|function| {
                let mut committed_loop_blocks = function
                    .vector_regions
                    .iter()
                    .flat_map(|region| region.blocks.iter().copied())
                    .collect::<std::collections::BTreeSet<_>>();
                if !function.vector_regions.is_empty() {
                    committed_loop_blocks.extend(
                        super::analyze_canonical_loops_for_discovery(function)
                            .loops
                            .into_iter()
                            .flat_map(|descriptor| descriptor.blocks),
                    );
                }
                discover_slp_candidates(function, &protected)
                    .candidates
                    .into_iter()
                    .filter(move |candidate| !committed_loop_blocks.contains(&candidate.block))
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|left, right| left.key.cmp(&right.key));
        let Some(first) = candidates
            .iter()
            .find(|candidate| !processed.contains(&candidate.key))
            .cloned()
        else {
            break;
        };
        let group = candidates
            .into_iter()
            .filter(|candidate| {
                candidate.function == first.function
                    && candidate.block == first.block
                    && candidate.root == first.root
                    && !processed.contains(&candidate.key)
            })
            .collect::<Vec<_>>();
        for candidate in &group {
            processed.insert(candidate.key.clone());
        }
        let mut accepted = Vec::new();
        for candidate in group {
            let prepared = match kir_passes::materialize_slp_trial(state, &candidate) {
                Ok(prepared) => prepared,
                Err(reason) if reason == "SLP target operation is unavailable" => {
                    let charge = slp_fallback_charge(&candidate);
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        charge,
                        CandidateDisposition::Rejected,
                        "slp-target-operation-unavailable",
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "residual-slp".to_string(),
                        reason: "slp-target-operation-unavailable".to_string(),
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            match check_slp_plan_independently(
                state,
                &prepared.trial,
                &prepared.plan,
                &prepared.charge,
            ) {
                Ok(()) => accepted.push((candidate, prepared)),
                Err(super::TransactionCheckError::Reject(reason)) => {
                    audit.record_noncommitting_attempt(
                        candidate.key,
                        prepared.charge,
                        CandidateDisposition::Rejected,
                        &reason,
                    )?;
                    result.rejected = result.rejected.saturating_add(1);
                    result.fallbacks.push(KirAnalysisFallback {
                        function: candidate.function,
                        pass: "residual-slp".to_string(),
                        reason,
                    });
                }
                Err(super::TransactionCheckError::Compiler(error)) => return Err(error),
            }
        }
        accepted.sort_by(|(left_candidate, left), (right_candidate, right)| {
            let left_savings = left.plan.cost.scalar.saturating_sub(left.plan.cost.total);
            let right_savings = right.plan.cost.scalar.saturating_sub(right.plan.cost.total);
            right_savings
                .cmp(&left_savings)
                .then_with(|| left.plan.cost.total.cmp(&right.plan.cost.total))
                .then_with(|| {
                    left.plan
                        .growth
                        .transformed_units
                        .cmp(&right.plan.growth.transformed_units)
                })
                .then_with(|| left_candidate.key.cmp(&right_candidate.key))
        });
        let Some((candidate, prepared)) = accepted.first().cloned() else {
            continue;
        };
        for (alternative, prepared) in accepted.into_iter().skip(1) {
            audit.record_noncommitting_attempt(
                alternative.key,
                prepared.charge,
                CandidateDisposition::NonWinner,
                "higher-cost-slp-alternative",
            )?;
        }
        let plan = prepared.plan.clone();
        let charge = prepared.charge.clone();
        let proposed = prepared.trial;
        let outcome = execute_verified_transaction_with_disposition(
            state,
            audit,
            candidate.key,
            charge.clone(),
            CandidateDisposition::Accepted,
            move |trial| {
                *trial = proposed;
                Ok(())
            },
            |pre, trial| check_slp_plan_independently(pre, trial, &plan, &charge),
        );
        match outcome {
            TransactionOutcome::Committed => {
                result.changed = true;
                result.accepted = result.accepted.saturating_add(1);
            }
            TransactionOutcome::Rejected | TransactionOutcome::BudgetExhausted => {
                result.rejected = result.rejected.saturating_add(1);
            }
            TransactionOutcome::CompilerError(error) => return Err(error),
        }
    }
    result.fallbacks.sort_by(|left, right| {
        (left.function, left.pass.as_str(), left.reason.as_str()).cmp(&(
            right.function,
            right.pass.as_str(),
            right.reason.as_str(),
        ))
    });
    result.fallbacks.dedup();
    Ok(result)
}

fn slp_fallback_charge(candidate: &super::SlpCandidate) -> CandidateBudgetCharge {
    let (scalar, emitted) = if candidate.memory.is_some() {
        (u32::from(candidate.lanes).saturating_mul(4), 5)
    } else {
        (
            u32::try_from(candidate.scalar_instructions.len()).unwrap_or(u32::MAX),
            u32::from(candidate.lanes)
                .saturating_mul(3)
                .saturating_add(1),
        )
    };
    CandidateBudgetCharge::single(
        candidate.function,
        8_u32.saturating_add(scalar).saturating_add(emitted),
        16_u32
            .saturating_add(scalar)
            .saturating_add(emitted)
            .saturating_add(emitted.saturating_mul(2)),
    )
}

fn add_scalar_analysis_stats(
    stats: &mut KirOptimizationStats,
    cache: Option<&kir_passes::ScalarAnalysisCache>,
) {
    let analyzed = cache.map_or(0, |cache| {
        u32::try_from(cache.analyzed_functions()).unwrap_or(u32::MAX)
    });
    stats.scalar_functions_analyzed = stats.scalar_functions_analyzed.saturating_add(analyzed);
}

fn refresh_pre_guard_cfg(
    module: &KirModule,
    contracts: &mut Option<ContractFactSet>,
) -> Result<(), String> {
    let validation = validate_kir_module(module);
    if let Some(error) = validation.errors.first() {
        return Err(error.message.clone());
    }
    if let Some(contracts) = contracts {
        contracts
            .retain_cfg_imports(module)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn run_pre_guard_sccp(
    module: &mut KirModule,
    contracts: &mut Option<ContractFactSet>,
) -> Result<bool, String> {
    // Transient scalar certificates are consumed against each immutable pre-state.
    // CFG edits happen before guard elimination, so no persistent ProofId or
    // guard-rewrite record can refer to the retired edges, parameters or FactIds.
    let proofs = ProofArena::new(0);
    let mut changed = false;
    loop {
        changed |= kir_passes::run_integer_constant_folding(module, contracts.as_ref(), &proofs)?;
        let cfg_changed = kir_passes::run_cfg_canonicalize(module, contracts.as_ref());
        if !cfg_changed {
            return Ok(changed);
        }
        changed = true;
        refresh_pre_guard_cfg(module, contracts)?;
        // Every further round removes a branch, block or scalar block parameter;
        // no pre-guard stage adds any. Scalar analysis keeps its fixed KIR budget.
    }
}

fn verified_program_state_from_pass_cache(
    module: &KirModule,
    result: &KirPassManagerResult,
    generation: u32,
    optimization_entry_module_units: Option<u32>,
) -> Result<KirVerifiedProgramState, String> {
    let cache_matches = result.verification_cache.as_ref().is_some_and(|cached| {
        cached.module == *module
            && cached.proofs == result.proofs
            && cached.eliminated_guards == result.eliminated_guards
            && cached.contract_facts == result.contract_facts
    });
    if !cache_matches {
        return Err(
            "verified KIR pass cache does not match the requested program state".to_string(),
        );
    }
    let module_units = optimization_entry_module_units.unwrap_or_else(|| {
        module.functions.iter().fold(0_u32, |total, function| {
            total.saturating_add(kir_function_units(function))
        })
    });
    KirVerifiedProgramState::from_verified_parts(
        module.clone(),
        result.contract_facts.clone(),
        result.proofs.clone(),
        result.eliminated_guards.clone(),
        generation,
        module_units,
    )
}

fn record_verified_pass(
    module: &KirModule,
    name: &str,
    changed: bool,
    result: &mut KirPassManagerResult,
    generation: u32,
) -> bool {
    // A pass's preservation declaration is untrusted in every build profile.
    // Reuse evidence only after independently checking the entire verified state.
    let cache_hit = !changed
        && result.verification_cache.as_ref().is_some_and(|cached| {
            cached.module == *module
                && cached.proofs == result.proofs
                && cached.eliminated_guards == result.eliminated_guards
                && cached.contract_facts == result.contract_facts
        });
    if cache_hit {
        result.records.push(KirPassRecord {
            name: name.to_string(),
            changed,
            verified: true,
        });
        return true;
    }
    let evidence = result.verification_cache.as_ref().map_or_else(
        || {
            validate_kir_optimization_evidence(
                module,
                result.contract_facts.as_ref(),
                &result.proofs,
                &result.eliminated_guards,
                generation,
            )
        },
        |cached| {
            validate_kir_optimization_evidence_incremental(
                module,
                &cached.module,
                result.contract_facts.as_ref(),
                &result.proofs,
                &result.eliminated_guards,
                generation,
            )
        },
    );
    let verified = evidence.errors.is_empty();
    result.records.push(KirPassRecord {
        name: name.to_string(),
        changed,
        verified,
    });
    result
        .errors
        .extend(evidence.errors.into_iter().map(|error| error.message));
    if verified {
        result.verification_cache = Some(VerifiedKirState {
            module: module.clone(),
            proofs: result.proofs.clone(),
            eliminated_guards: result.eliminated_guards.clone(),
            contract_facts: result.contract_facts.clone(),
        });
    }
    verified
}

fn record_current_pass(
    module: &KirModule,
    name: &str,
    changed: bool,
    result: &mut KirPassManagerResult,
    generation: u32,
) -> bool {
    record_verified_pass(module, name, changed, result, generation)
}

/// Rechecks the rewritten KIR, all fact/proof certificates, and each rewrite-to-proof binding.
#[must_use]
pub fn validate_kir_optimization_evidence(
    module: &KirModule,
    contracts: Option<&ContractFactSet>,
    proofs: &ProofArena,
    eliminations: &[KirGuardElimination],
    generation: u32,
) -> EvidenceValidationResult {
    validate_kir_optimization_evidence_with_kir_errors(
        module,
        contracts,
        proofs,
        eliminations,
        generation,
        validate_kir_module(module).errors,
    )
}

fn validate_kir_optimization_evidence_incremental(
    module: &KirModule,
    previous: &KirModule,
    contracts: Option<&ContractFactSet>,
    proofs: &ProofArena,
    eliminations: &[KirGuardElimination],
    generation: u32,
) -> EvidenceValidationResult {
    validate_kir_optimization_evidence_with_kir_errors(
        module,
        contracts,
        proofs,
        eliminations,
        generation,
        crate::validate_kir_module_incremental(module, previous).errors,
    )
}

fn validate_kir_optimization_evidence_with_kir_errors(
    module: &KirModule,
    contracts: Option<&ContractFactSet>,
    proofs: &ProofArena,
    eliminations: &[KirGuardElimination],
    generation: u32,
    kir_errors: Vec<crate::KirValidationError>,
) -> EvidenceValidationResult {
    let mut errors = Vec::new();
    for error in kir_errors {
        let authorized_missing_guard = error.instruction.is_some_and(|instruction| {
            eliminations.iter().any(|elimination| {
                elimination.condition_instruction == instruction && elimination.proof.is_some()
            })
        }) && matches!(
            error.message.as_str(),
            "checked arithmetic result is not followed by its required overflow guard"
                | "check condition is not followed by its required guard"
        );
        if !authorized_missing_guard {
            errors.push(EvidenceValidationError {
                message: error.message,
                fact: None,
                proof: None,
                step: None,
            });
        }
    }

    let empty_facts = FactArena::new(generation);
    let facts = contracts.map_or(&empty_facts, ContractFactSet::facts);
    errors.extend(verify_proof_arena(module, facts, contracts, proofs, generation).errors);
    for function in &module.functions {
        for block in &function.blocks {
            for instruction in &block.instructions {
                let proof = match &instruction.kind {
                    crate::KirInstructionKind::VectorBinary {
                        no_failure_proof, ..
                    }
                    | crate::KirInstructionKind::VectorUnary {
                        no_failure_proof, ..
                    } => *no_failure_proof,
                    _ => None,
                };
                let Some(proof_id) = proof else {
                    continue;
                };
                let Some(certificate) = proofs.get(proof_id) else {
                    errors.push(rewrite_error(
                        "missing vector no-failure proof certificate",
                        Some(proof_id),
                    ));
                    continue;
                };
                if certificate.use_site.function != function.id
                    || certificate.use_site.block != block.id
                    || certificate.use_site.instruction != Some(instruction.id)
                {
                    errors.push(rewrite_error(
                        "vector no-failure proof certificate belongs to a different instruction",
                        Some(proof_id),
                    ));
                }
            }
        }
    }
    for elimination in eliminations {
        let Some(proof_id) = elimination.proof else {
            errors.push(rewrite_error(
                "guard elimination has no proof certificate",
                None,
            ));
            continue;
        };
        let Some(certificate) = proofs.get(proof_id) else {
            errors.push(rewrite_error(
                "guard elimination names a missing proof certificate",
                Some(proof_id),
            ));
            continue;
        };
        let matches_rewrite = certificate
            .steps
            .get(certificate.root.index() as usize)
            .is_some_and(|root| {
                matches!(
                    root,
                    ProofStep::GuardSafety {
                        condition_instruction,
                        ..
                    } if *condition_instruction == elimination.condition_instruction
                )
            });
        if !matches_rewrite
            || certificate.use_site.function != elimination.function
            || certificate.use_site.block != elimination.block
        {
            errors.push(rewrite_error(
                "guard elimination does not match its proof certificate",
                Some(proof_id),
            ));
        }
    }
    EvidenceValidationResult { errors }
}

fn rewrite_error(message: &str, proof: Option<ProofId>) -> EvidenceValidationError {
    EvidenceValidationError {
        message: message.to_string(),
        fact: None,
        proof,
        step: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlockId, FactId, KirBoundsMode, KirBuildConfig, KirConsumer, KirInstructionKind,
        KirOptimizationLevel, KirOverflowMode, KirSanitizerMode, KirTargetProfile, KirWasmFeatures,
        SourceFile, ValueId, build_kir_module, build_kir_module_with_profile, check,
        import_contract_facts, lower_to_mir,
    };

    #[test]
    fn steady_window_requires_cost_neutral_widening_at_the_same_interleave() {
        let horizon = |prices: &[(u16, u8, u32, u64)]| {
            super::native_steady_groups(16, prices.iter().copied())
        };
        assert_eq!(horizon(&[(2, 2, 8, 10), (4, 2, 16, 10)]), 16);
        assert_eq!(horizon(&[(4, 2, 16, 9), (2, 2, 8, 10)]), 16);
        assert_eq!(horizon(&[(2, 2, 8, 10), (4, 2, 16, 11)]), 4);
        assert_eq!(horizon(&[(2, 2, 8, 10), (4, 4, 16, 10)]), 4);
        assert_eq!(horizon(&[(2, 1, 4, 8), (4, 1, 8, 8)]), 4);
        assert_eq!(horizon(&[(2, 2, 8, 10), (4, 2, 257, 1)]), 4);
        let mut three = [(2, 2, 8, 4), (4, 2, 16, 40), (8, 2, 32, 30)];
        assert_eq!(horizon(&three), 4);
        three.reverse();
        assert_eq!(horizon(&three), 4);
    }

    fn verified_result() -> KirPassManagerResult {
        let checked = check(&SourceFile::new(
            "verification-cache.ck",
            "export unsafe fn answer(n: u32) -> u32 contract { requires n < 8; } { return n + 1; }",
        ));
        assert!(checked.diagnostics.is_empty());
        let mir = lower_to_mir(&checked.checked_program).expect("valid MIR");
        let kir = build_kir_module(
            &mir,
            KirBuildConfig {
                consumer: KirConsumer::Inspection,
                overflow_mode: KirOverflowMode::Checked,
                bounds_mode: KirBoundsMode::Checked,
                sanitizer_mode: KirSanitizerMode::Disabled,
            },
        )
        .expect("valid KIR");
        let contracts =
            import_contract_facts(&kir, &checked.checked_program, 0).expect("valid contract facts");
        let result = run_kir_pass_pipeline(kir, KirOptimizationLevel::O1, Some(&contracts));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.eliminated_guards.len(), 1);
        result
    }

    #[test]
    fn loop_simplify_failure_should_restore_the_last_verified_pipeline_snapshot() {
        let checked = check(&SourceFile::new(
            "loop-simplify-rollback.ck",
            "export fn repeated(flag: bool, a: u32, b: u32, n: u32) -> u32 { let i: u32 = 0; let total: u32 = 0; while i < n { if flag { i = i + 1; continue; } total = total + a; i = i + 1; } let j: u32 = 0; while j < n { if !flag { j = j + 1; continue; } total = total + b; j = j + 1; } return total; }",
        ));
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let mut module = build_kir_module(
            &lower_to_mir(&checked.checked_program).expect("MIR"),
            KirBuildConfig {
                consumer: KirConsumer::Inspection,
                overflow_mode: KirOverflowMode::Unchecked,
                bounds_mode: KirBoundsMode::Unchecked,
                sanitizer_mode: KirSanitizerMode::Disabled,
            },
        )
        .expect("KIR");
        let loop_analysis = crate::optimizer::analyze_natural_loops(&module.functions[0]);
        assert_eq!(loop_analysis.loops.len(), 2);
        assert!(
            loop_analysis
                .loops
                .iter()
                .all(|loop_info| loop_info.latches.len() >= 2)
        );
        // Two loop-latch bridges are needed. The first can take MAX-1, and
        // the second allocation then fails when its counter would overflow.
        module.functions[0].blocks[0].id = BlockId::from_index(u32::MAX - 2);
        assert!(crate::validate_kir_module(&module).errors.is_empty());

        let mut partial = module.clone();
        let transaction_error =
            crate::optimizer::kir_passes::canonicalize_kir_loops_transaction(&mut partial)
                .expect_err("second bridge allocation must exhaust block IDs");
        assert_eq!(transaction_error, "KIR block identity space is exhausted");
        assert!(
            partial.functions[0]
                .blocks
                .iter()
                .any(|block| block.id == BlockId::from_index(u32::MAX - 1))
        );
        let mut transaction = module.clone();
        let wrapper_error = crate::optimizer::kir_passes::canonicalize_kir_loops(&mut transaction)
            .expect_err("standalone loop transaction must propagate the error");
        assert_eq!(wrapper_error, "KIR block identity space is exhausted");
        assert_eq!(
            transaction, module,
            "standalone loop transaction must restore its input"
        );

        let result = run_kir_pass_pipeline(module, KirOptimizationLevel::O3, None);
        assert_eq!(result.errors, vec!["KIR block identity space is exhausted"]);
        assert_eq!(
            result.records.last().map(|record| record.name.as_str()),
            Some("sccp-range")
        );
        let verified = &result
            .verification_cache
            .as_ref()
            .expect("sccp-range snapshot")
            .module;
        assert_eq!(&result.module, verified);
        assert!(crate::validate_kir_module(&result.module).errors.is_empty());
    }

    fn rejects_false_preservation(mut result: KirPassManagerResult) {
        let module = result.module.clone();
        assert!(
            !record_current_pass(&module, "fault-injected-pass", false, &mut result, 0),
            "a pass's false no-change claim must not bypass evidence validation"
        );
        assert!(!result.errors.is_empty());
        assert!(!result.records.last().expect("failed pass record").verified);
    }

    #[test]
    fn verifier_cache_should_reject_unreported_ir_mutation() {
        let mut result = verified_result();
        let binary = result.module.functions[0].blocks[0]
            .instructions
            .iter_mut()
            .find(|instruction| matches!(instruction.kind, KirInstructionKind::Binary { .. }))
            .expect("arithmetic instruction");
        let KirInstructionKind::Binary { left, .. } = &mut binary.kind else {
            unreachable!();
        };
        *left = ValueId::from_index(u32::MAX);
        rejects_false_preservation(result);
    }

    #[test]
    fn verifier_cache_should_reject_unreported_proof_mutation() {
        let mut result = verified_result();
        result
            .proofs
            .get_mut(ProofId::from_index(0))
            .expect("proof")
            .generation = 1;
        rejects_false_preservation(result);
    }

    #[test]
    fn verifier_cache_should_reject_unreported_rewrite_mutation() {
        let mut result = verified_result();
        result.eliminated_guards[0].proof = None;
        rejects_false_preservation(result);
    }

    #[test]
    fn verifier_cache_should_reject_unreported_contract_mutation() {
        let mut result = verified_result();
        result
            .contract_facts
            .as_mut()
            .expect("contracts")
            .facts_mut()
            .get_mut(FactId::from_index(0))
            .expect("fact")
            .generation = 1;
        rejects_false_preservation(result);
    }

    #[test]
    fn verifier_cache_should_accept_identical_verified_state() {
        let mut result = verified_result();
        let module = result.module.clone();
        assert!(record_current_pass(
            &module,
            "unchanged-pass",
            false,
            &mut result,
            0
        ));
        assert!(result.errors.is_empty());
    }

    #[test]
    fn trusted_artifact_accessor_should_return_matching_snapshot() {
        let result = verified_result();
        let (artifact, Some(contracts)) = result
            .verified_artifact_and_contracts()
            .expect("untampered verified result")
        else {
            panic!("verified contract facts should be returned");
        };

        assert_eq!(artifact, &result.module);
        assert_eq!(Some(contracts), result.contract_facts.as_ref());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_mutated_artifact() {
        let mut result = verified_result();
        result.artifact.as_mut().expect("artifact").functions[0]
            .name
            .push_str("_tampered");

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_mutated_module() {
        let mut result = verified_result();
        result.module.functions[0].name.push_str("_tampered");

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_matching_but_unverified_public_modules() {
        let mut result = verified_result();
        result.module.functions[0].name.push_str("_tampered");
        result.artifact = Some(result.module.clone());

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_mutated_contract_facts() {
        let mut result = verified_result();
        result
            .contract_facts
            .as_mut()
            .expect("contracts")
            .facts_mut()
            .get_mut(FactId::from_index(0))
            .expect("fact")
            .generation = 1;

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_mutated_proofs() {
        let mut result = verified_result();
        result
            .proofs
            .get_mut(ProofId::from_index(0))
            .expect("proof")
            .generation = 1;

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn trusted_artifact_accessor_should_reject_result_with_errors() {
        let mut result = verified_result();
        result.errors.push("synthetic error".to_string());

        assert!(result.verified_artifact_and_contracts().is_none());
    }

    #[test]
    fn incremental_module_validation_should_preserve_cross_function_identity_checks() {
        let result = verified_result();
        let previous = result.module.clone();
        let mut current = previous.clone();
        let mut duplicate = current.functions[0].clone();
        duplicate.id = FunctionId::from_index(1);
        duplicate.name = "duplicate-identities".to_string();
        current.functions.push(duplicate);

        let full = crate::validate_kir_module(&current)
            .errors
            .into_iter()
            .map(|error| error.message)
            .collect::<Vec<_>>();
        let incremental = crate::validate_kir_module_incremental(&current, &previous)
            .errors
            .into_iter()
            .map(|error| error.message)
            .collect::<Vec<_>>();
        for required in [
            "duplicate memory region id",
            "duplicate memory version definition",
            "duplicate value definition",
            "duplicate block id",
            "duplicate instruction id",
        ] {
            assert!(full.iter().any(|message| message == required));
            assert!(incremental.iter().any(|message| message == required));
        }
    }

    #[test]
    fn no_op_frontier_analysis_cache_should_require_matching_function_identity() {
        let checked = check(&SourceFile::new(
            "frontier-cache.ck",
            "export fn sum(n: u32) -> u32 { let i: u32 = 0; let total: u32 = 0; while i < n { total = total + i; i = i + 1; } return total; }",
        ));
        assert!(checked.diagnostics.is_empty());
        let mir = lower_to_mir(&checked.checked_program).expect("valid MIR");
        let module = build_kir_module(
            &mir,
            KirBuildConfig {
                consumer: KirConsumer::NativeLibrary,
                overflow_mode: KirOverflowMode::Unchecked,
                bounds_mode: KirBoundsMode::Unchecked,
                sanitizer_mode: KirSanitizerMode::Disabled,
            },
        )
        .expect("valid KIR");
        let analyses = module
            .functions
            .iter()
            .map(crate::optimizer::analyze_canonical_loops_for_discovery)
            .collect::<Vec<_>>();

        assert!(cached_frontier_loop_analysis(&module.functions[0], 0, Some(&analyses)).is_some());

        let mut stale = analyses.clone();
        stale[0].function = Some(FunctionId::from_index(u32::MAX));
        assert!(cached_frontier_loop_analysis(&module.functions[0], 0, Some(&stale)).is_none());

        assert_eq!(
            no_op_native_frontiers(&module, None),
            no_op_native_frontiers(&module, Some(&analyses)),
            "reusing a matching pre-frontier loop analysis must preserve discovery output"
        );
    }

    #[test]
    fn simd128_profile_should_enter_only_the_loop_vector_frontier() {
        let checked = check(&SourceFile::new(
            "wasm-simd-frontier.ck",
            "export fn map(n: u32) -> u32 { let i: u32 = 0; let total: u32 = 0; while i < n { total = total + i; i = i + 1; } return total; }",
        ));
        assert!(checked.diagnostics.is_empty());
        let mir = lower_to_mir(&checked.checked_program).expect("valid MIR");
        let module = build_kir_module_with_profile(
            &mir,
            KirBuildConfig {
                consumer: KirConsumer::WebAssembly,
                overflow_mode: KirOverflowMode::Unchecked,
                bounds_mode: KirBoundsMode::Unchecked,
                sanitizer_mode: KirSanitizerMode::Disabled,
            },
            KirTargetProfile::webassembly_with_features(KirWasmFeatures::Simd128),
        )
        .expect("valid Wasm SIMD128 KIR");

        assert!(
            no_op_native_frontiers(&module, None).is_none(),
            "an enabled Wasm SIMD128 profile must enter Loop SIMD discovery"
        );
        assert!(
            module.config.consumer == KirConsumer::WebAssembly,
            "the fixture should use the Wasm-only Loop SIMD pipeline"
        );
        let result = run_kir_pass_pipeline(module, KirOptimizationLevel::O3, None);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.stats.vectorized_loops, 0);
        assert_eq!(result.stats.full_unrolled_loops, 0);
        assert_eq!(result.stats.partial_unrolled_loops_factor_2, 0);
        assert_eq!(result.stats.partial_unrolled_loops_factor_4, 0);
        assert_eq!(result.stats.slp_packs, 0);
        assert_eq!(result.stats.staged_native_slp_candidates, 0);
    }
}
