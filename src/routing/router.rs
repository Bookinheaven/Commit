//! Deterministic single-model router and optional sequential multi-model planner.
//!
//! Does NOT execute inference, download models, or load/unload models.

use crate::context::ContextCost;
use crate::environment::EnvironmentAssessment;
use crate::policy::EffectivePolicyInputs;
use crate::routing::evaluator::{evaluate_all_candidates, evaluate_model_capability};
use crate::routing::model::{
    ModelCandidate, ModelCapabilityAssessment, RouteDecision, RoutePlan, RouteStage,
    RoutingConstraints, RoutingExplanation, RoutingPreferences, RoutingWarning, TaskPurpose,
    TaskRequirements,
};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

/// Produce a deterministic, explainable [`RouteDecision`] without executing inference.
pub fn plan_route(
    task: &TaskRequirements,
    prefs: &RoutingPreferences,
    constraints: &RoutingConstraints,
    context_cost: &ContextCost,
    assessment: &EnvironmentAssessment,
    policy_inputs: &EffectivePolicyInputs,
    now: SystemTime,
) -> RouteDecision {
    if prefs.enable_multi_model {
        return plan_sequential_multi_model(
            task,
            prefs,
            constraints,
            context_cost,
            assessment,
            policy_inputs,
            now,
        );
    }

    let mut global_warnings = Vec::new();
    if !prefs.sequential_stages.is_empty() {
        global_warnings.push(RoutingWarning {
            code: "multi_model_disabled_default",
            model_id: None,
            message: "sequential_stages ignored because enable_multi_model is false (single-model is the default)".to_string(),
        });
    }

    let candidates = evaluate_all_candidates(
        task,
        constraints,
        context_cost,
        assessment,
        policy_inputs,
        now,
    );

    let resource_notes = collect_resource_notes(assessment, context_cost);

    // Check provider availability explicitly first.
    match &assessment.ollama {
        None => {
            return RouteDecision::Unavailable {
                reason: "no provider environment snapshot available".to_string(),
                explanation: RoutingExplanation {
                    evaluated_candidates: candidates,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: Vec::new(),
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons: vec![
                        "cannot route without provider environment assessment".to_string(),
                    ],
                    warnings: global_warnings,
                },
            };
        }
        Some(env) if !env.available => {
            return RouteDecision::Unavailable {
                reason: "local provider is unavailable".to_string(),
                explanation: RoutingExplanation {
                    evaluated_candidates: candidates,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: Vec::new(),
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons: vec![
                        "provider health check failed; no remote fallback or download attempted"
                            .to_string(),
                    ],
                    warnings: global_warnings,
                },
            };
        }
        Some(_) => {}
    }

    let selectable: Vec<&ModelCapabilityAssessment> = candidates
        .iter()
        .filter(|c| c.eligibility.is_selectable())
        .collect();
    let fallback_ids: Vec<String> = selectable.iter().map(|c| c.model_id.clone()).collect();

    // 1. Explicit user-pinned model preference (never silently substituted).
    if let Some(pin) = &prefs.pinned_model {
        let Some(found) = candidates.iter().find(|c| &c.model_id == pin) else {
            return RouteDecision::Unavailable {
                reason: format!(
                    "explicitly pinned model '{pin}' is not installed (no automatic download or silent substitution)"
                ),
                explanation: RoutingExplanation {
                    evaluated_candidates: candidates,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: fallback_ids,
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons: vec![format!(
                        "pinned model '{pin}' missing from installed models"
                    )],
                    warnings: global_warnings,
                },
            };
        };

        if !found.eligibility.is_selectable() {
            let mut reasons = vec![format!(
                "explicitly pinned model '{pin}' is not eligible ({:?}); refusing silent substitution",
                found.eligibility
            )];
            reasons.extend(found.reasons.clone());
            return RouteDecision::Unavailable {
                reason: format!("explicitly pinned model '{pin}' is {:?}", found.eligibility),
                explanation: RoutingExplanation {
                    evaluated_candidates: candidates,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: fallback_ids,
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons,
                    warnings: global_warnings,
                },
            };
        }

        let plan = build_single_stage_plan(task, found, context_cost);
        let alternatives: Vec<String> = fallback_ids.into_iter().filter(|id| id != pin).collect();
        return RouteDecision::Selected {
            plan,
            explanation: RoutingExplanation {
                evaluated_candidates: candidates,
                selected_model_ids: vec![pin.clone()],
                fallback_alternatives: alternatives,
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons: vec![format!("selected explicitly pinned model '{pin}'")],
                warnings: global_warnings,
            },
        };
    }

    // 2. No explicit pin: 0 eligible -> Unavailable; 1 eligible -> Selected.
    if selectable.is_empty() {
        let reasons = if candidates.is_empty() {
            vec!["no models installed on local provider (will not download models)".to_string()]
        } else {
            candidates
                .iter()
                .map(|c| {
                    format!(
                        "{}: {:?} ({})",
                        c.model_id,
                        c.eligibility,
                        c.reasons.join("; ")
                    )
                })
                .collect()
        };
        return RouteDecision::Unavailable {
            reason: "no eligible local model satisfied task and policy requirements".to_string(),
            explanation: RoutingExplanation {
                evaluated_candidates: candidates,
                selected_model_ids: Vec::new(),
                fallback_alternatives: Vec::new(),
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons,
                warnings: global_warnings,
            },
        };
    }

    if selectable.len() == 1 {
        let chosen = selectable[0];
        let plan = build_single_stage_plan(task, chosen, context_cost);
        let selected_id = chosen.model_id.clone();
        return RouteDecision::Selected {
            plan,
            explanation: RoutingExplanation {
                evaluated_candidates: candidates,
                selected_model_ids: vec![selected_id.clone()],
                fallback_alternatives: Vec::new(),
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons: vec![format!(
                    "selected '{selected_id}' because it is the sole eligible candidate"
                )],
                warnings: global_warnings,
            },
        };
    }

    // 3. Multiple eligible candidates: compare objective eligibility + context tiers first.
    // When `prefer_loaded_tie_breaker` is disabled, do not let a `model_not_loaded`-only warning
    // unconditionally demote an otherwise-identical unloaded model below a loaded one.
    let selection_tier = |c: &ModelCapabilityAssessment| {
        let eff_elig = if !prefs.prefer_loaded_tie_breaker
            && c.eligibility == crate::routing::ModelEligibility::EligibleWithWarnings
            && !c.loaded
            && c.warnings.iter().all(|w| w.code == "model_not_loaded")
        {
            crate::routing::ModelEligibility::Eligible
        } else {
            c.eligibility
        };
        (eff_elig, c.context_compatibility)
    };
    let best_tier = selectable
        .iter()
        .map(|c| selection_tier(c))
        .min()
        .expect("non-empty selectable");
    let top_equivalent: Vec<&ModelCapabilityAssessment> = selectable
        .iter()
        .copied()
        .filter(|c| selection_tier(c) == best_tier)
        .collect();

    if top_equivalent.len() == 1 {
        let chosen = top_equivalent[0];
        let selected_id = chosen.model_id.clone();
        let alternatives: Vec<String> = fallback_ids
            .into_iter()
            .filter(|id| id != &selected_id)
            .collect();
        let beaten_only_by_loaded = chosen.loaded
            && selectable.iter().any(|c| {
                c.model_id != selected_id
                    && !c.loaded
                    && c.context_compatibility == chosen.context_compatibility
                    && c.warnings.iter().all(|w| w.code == "model_not_loaded")
            });
        let loaded_influenced = beaten_only_by_loaded && prefs.prefer_loaded_tie_breaker;
        let reason_text = if loaded_influenced {
            format!(
                "selected '{selected_id}' as tie-breaker because it is already loaded while equivalent alternative(s) require loading"
            )
        } else {
            format!(
                "selected '{selected_id}' with highest objective eligibility/context tier ({:?}, {:?})",
                chosen.eligibility, chosen.context_compatibility
            )
        };
        let plan = build_single_stage_plan(task, chosen, context_cost);
        return RouteDecision::Selected {
            plan,
            explanation: RoutingExplanation {
                evaluated_candidates: candidates,
                selected_model_ids: vec![selected_id],
                fallback_alternatives: alternatives,
                loaded_status_influenced_decision: loaded_influenced,
                resource_constraints_considered: resource_notes,
                reasons: vec![reason_text],
                warnings: global_warnings,
            },
        };
    }

    // 4. Tie-break strictly on currently loaded status when candidates are otherwise equivalent.
    if prefs.prefer_loaded_tie_breaker {
        let loaded_top: Vec<&ModelCapabilityAssessment> = top_equivalent
            .iter()
            .copied()
            .filter(|c| c.loaded)
            .collect();
        if loaded_top.len() == 1 {
            let chosen = loaded_top[0];
            let selected_id = chosen.model_id.clone();
            let alternatives: Vec<String> = fallback_ids
                .into_iter()
                .filter(|id| id != &selected_id)
                .collect();
            let plan = build_single_stage_plan(task, chosen, context_cost);
            return RouteDecision::Selected {
                plan,
                explanation: RoutingExplanation {
                    evaluated_candidates: candidates,
                    selected_model_ids: vec![selected_id.clone()],
                    fallback_alternatives: alternatives,
                    loaded_status_influenced_decision: true,
                    resource_constraints_considered: resource_notes,
                    reasons: vec![format!(
                        "selected '{selected_id}' as tie-breaker among equivalent candidates because it is already loaded"
                    )],
                    warnings: global_warnings,
                },
            };
        }
    }

    // 5. Still ambiguous: require explicit user selection rather than claiming an arbitrary winner.
    let choices: Vec<ModelCandidate> = selectable
        .iter()
        .copied()
        .map(ModelCandidate::from)
        .collect();
    RouteDecision::RequiresSelection {
        candidates: choices,
        explanation: RoutingExplanation {
            evaluated_candidates: candidates,
            selected_model_ids: Vec::new(),
            fallback_alternatives: fallback_ids,
            loaded_status_influenced_decision: false,
            resource_constraints_considered: resource_notes,
            reasons: vec![
                "multiple equivalent eligible models available with no distinguishing preference or quality benchmark evidence; user selection required".to_string(),
            ],
            warnings: global_warnings,
        },
    }
}

fn plan_sequential_multi_model(
    default_task: &TaskRequirements,
    prefs: &RoutingPreferences,
    constraints: &RoutingConstraints,
    context_cost: &ContextCost,
    assessment: &EnvironmentAssessment,
    policy_inputs: &EffectivePolicyInputs,
    now: SystemTime,
) -> RouteDecision {
    let resource_notes = collect_resource_notes(assessment, context_cost);

    if prefs.sequential_stages.is_empty() {
        return RouteDecision::Unavailable {
            reason: "multi-model routing enabled without any configured sequential_stages"
                .to_string(),
            explanation: RoutingExplanation {
                evaluated_candidates: Vec::new(),
                selected_model_ids: Vec::new(),
                fallback_alternatives: Vec::new(),
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons: vec![
                    "no stages supplied for optional sequential multi-model plan".to_string(),
                ],
                warnings: Vec::new(),
            },
        };
    }

    let Some(ollama) = &assessment.ollama else {
        return RouteDecision::Unavailable {
            reason: "no provider environment snapshot available".to_string(),
            explanation: RoutingExplanation {
                evaluated_candidates: Vec::new(),
                selected_model_ids: Vec::new(),
                fallback_alternatives: Vec::new(),
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons: vec![
                    "cannot validate multi-model stages without provider snapshot".to_string(),
                ],
                warnings: Vec::new(),
            },
        };
    };

    if !ollama.available {
        return RouteDecision::Unavailable {
            reason: "local provider is unavailable".to_string(),
            explanation: RoutingExplanation {
                evaluated_candidates: Vec::new(),
                selected_model_ids: Vec::new(),
                fallback_alternatives: Vec::new(),
                loaded_status_influenced_decision: false,
                resource_constraints_considered: resource_notes,
                reasons: vec![
                    "provider unavailable for sequential multi-model validation".to_string(),
                ],
                warnings: Vec::new(),
            },
        };
    }

    let installed_map: BTreeMap<&str, &crate::environment::InstalledModelSummary> = ollama
        .installed_models
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();
    let loaded_map: BTreeMap<&str, &crate::provider::LoadedModel> = ollama
        .loaded_models
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();

    let mut stages = Vec::with_capacity(prefs.sequential_stages.len());
    let mut evaluated = Vec::new();
    let mut selected_ids = Vec::new();
    let mut warnings = Vec::new();
    let mut total_est_in = 0u64;
    let mut total_res_out = 0u64;
    let mut max_deadline = Duration::ZERO;

    for (idx, spec) in prefs.sequential_stages.iter().enumerate() {
        let Some(inst) = installed_map.get(spec.model_id.as_str()).copied() else {
            return RouteDecision::Unavailable {
                reason: format!(
                    "multi-model stage #{idx} ({:?}) references missing model '{}'",
                    spec.purpose, spec.model_id
                ),
                explanation: RoutingExplanation {
                    evaluated_candidates: evaluated,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: Vec::new(),
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons: vec![format!(
                        "stage #{idx} model '{}' is not installed",
                        spec.model_id
                    )],
                    warnings,
                },
            };
        };

        let stage_req = spec.requirements.clone().unwrap_or_else(|| {
            let mut r = default_task.clone();
            r.purpose = spec.purpose;
            r
        });
        let loaded = loaded_map.get(spec.model_id.as_str()).copied();
        let stage_assess = evaluate_model_capability(
            inst,
            loaded,
            ollama.available,
            &stage_req,
            constraints,
            context_cost,
            assessment,
            policy_inputs,
            now,
        );

        warnings.extend(stage_assess.warnings.clone());
        if !stage_assess.eligibility.is_selectable() {
            let reason = format!(
                "multi-model stage #{idx} ({:?}) model '{}' is {:?}",
                spec.purpose, spec.model_id, stage_assess.eligibility
            );
            let mut reasons = vec![reason.clone()];
            reasons.extend(stage_assess.reasons.clone());
            evaluated.push(stage_assess);
            return RouteDecision::Unavailable {
                reason,
                explanation: RoutingExplanation {
                    evaluated_candidates: evaluated,
                    selected_model_ids: Vec::new(),
                    fallback_alternatives: Vec::new(),
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: resource_notes,
                    reasons,
                    warnings,
                },
            };
        }

        total_est_in = total_est_in.saturating_add(context_cost.estimated_input_tokens);
        total_res_out = total_res_out.saturating_add(stage_assess.final_policy.max_output_tokens);
        if stage_assess.final_policy.request_deadline > max_deadline {
            max_deadline = stage_assess.final_policy.request_deadline;
        }
        selected_ids.push(spec.model_id.clone());
        evaluated.push(stage_assess.clone());

        stages.push(RouteStage {
            stage_id: idx,
            purpose: spec.purpose,
            role_name: role_name(spec.purpose).to_string(),
            model_id: spec.model_id.clone(),
            depends_on_stages: if idx == 0 { Vec::new() } else { vec![idx - 1] },
            requirements: stage_req,
            assessment: stage_assess,
        });
    }

    let is_multi_model = stages.len() > 1;
    RouteDecision::Selected {
        plan: RoutePlan {
            is_multi_model,
            stages,
            total_estimated_input_tokens: total_est_in,
            total_reserved_output_tokens: total_res_out,
            max_request_deadline: max_deadline,
            // Sequential execution only (no parallel inference).
            allowed_concurrency: 1,
        },
        explanation: RoutingExplanation {
            evaluated_candidates: evaluated,
            selected_model_ids: selected_ids,
            fallback_alternatives: Vec::new(),
            loaded_status_influenced_decision: false,
            resource_constraints_considered: resource_notes,
            reasons: vec![
                "validated explicit sequential multi-model route plan (stages not executed in M5.3)".to_string(),
            ],
            warnings,
        },
    }
}

fn build_single_stage_plan(
    task: &TaskRequirements,
    chosen: &ModelCapabilityAssessment,
    context_cost: &ContextCost,
) -> RoutePlan {
    let stage = RouteStage {
        stage_id: 0,
        purpose: task.purpose,
        role_name: role_name(task.purpose).to_string(),
        model_id: chosen.model_id.clone(),
        depends_on_stages: Vec::new(),
        requirements: task.clone(),
        assessment: chosen.clone(),
    };
    RoutePlan {
        is_multi_model: false,
        total_estimated_input_tokens: context_cost.estimated_input_tokens,
        total_reserved_output_tokens: chosen.final_policy.max_output_tokens,
        max_request_deadline: chosen.final_policy.request_deadline,
        allowed_concurrency: chosen.final_policy.allowed_concurrency.max(1),
        stages: vec![stage],
    }
}

fn role_name(purpose: TaskPurpose) -> &'static str {
    match purpose {
        TaskPurpose::Analyzer => "analyzer",
        TaskPurpose::PrimaryGenerator => "primary_generator",
        TaskPurpose::Reviewer => "reviewer",
        TaskPurpose::Specialist => "specialist",
        TaskPurpose::Synthesizer => "synthesizer",
    }
}

fn collect_resource_notes(
    assessment: &EnvironmentAssessment,
    context_cost: &ContextCost,
) -> Vec<String> {
    let mut notes = vec![
        format!(
            "estimated_input_tokens={} (method={})",
            context_cost.estimated_input_tokens, context_cost.estimation_method
        ),
        format!(
            "telemetry_reliability={:?}",
            assessment.capability.telemetry_reliability
        ),
        "quality and speed rankings are unknown until M3.3 empirical benchmarks exist".to_string(),
    ];
    if let Some(avail_ram) = assessment.runtime.available_system_ram_bytes.value {
        notes.push(format!(
            "available_system_ram_mib={}",
            avail_ram / (1024 * 1024)
        ));
    } else {
        notes.push("available_system_ram=unknown".to_string());
    }
    if assessment.hardware.gpus.is_empty() {
        notes.push("gpu_hardware=none_or_unreported".to_string());
    } else {
        notes.push(format!("gpu_count={}", assessment.hardware.gpus.len()));
    }
    notes
}
