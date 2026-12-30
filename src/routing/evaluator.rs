//! Deterministic model capability and eligibility evaluator.
//!
//! Evaluates technical compatibility and policy eligibility strictly from
//! observed metadata — never infers capabilities from model names, families,
//! or parameter counts, and never assigns quality/speed scores.

use crate::context::ContextCost;
use crate::environment::{EnvironmentAssessment, InstalledModelSummary};
use crate::policy::{
    EffectivePolicyInputs, ExecutionDisposition, FinalPolicyInput, ModelExecutionRequirements,
    evaluate_final_policy,
};
use crate::provider::LoadedModel;
use crate::routing::model::{
    CapabilityReport, CapabilityStatus, ContextCompatibility, ContextMetadataView, MemoryFitStatus,
    ModelCapabilityAssessment, ModelEligibility, RoutingConstraints, RoutingWarning,
    TaskRequirements,
};
use std::collections::BTreeMap;
use std::time::SystemTime;

/// Evaluate all installed models from `assessment` deterministically (sorted by `model_id`).
pub fn evaluate_all_candidates(
    task: &TaskRequirements,
    constraints: &RoutingConstraints,
    context_cost: &ContextCost,
    assessment: &EnvironmentAssessment,
    policy_inputs: &EffectivePolicyInputs,
    now: SystemTime,
) -> Vec<ModelCapabilityAssessment> {
    let Some(ollama) = &assessment.ollama else {
        return Vec::new();
    };

    let loaded_map: BTreeMap<&str, &LoadedModel> = ollama
        .loaded_models
        .iter()
        .map(|m| (m.name.as_str(), m))
        .collect();

    let mut installed_sorted: Vec<&InstalledModelSummary> =
        ollama.installed_models.iter().collect();
    installed_sorted.sort_by(|a, b| a.name.cmp(&b.name));

    installed_sorted
        .into_iter()
        .map(|inst| {
            let loaded = loaded_map.get(inst.name.as_str()).copied();
            evaluate_model_capability(
                inst,
                loaded,
                ollama.available,
                task,
                constraints,
                context_cost,
                assessment,
                policy_inputs,
                now,
            )
        })
        .collect()
}

/// Evaluate one installed model against `task`, `constraints`, `context_cost`, and policy.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_model_capability(
    installed: &InstalledModelSummary,
    loaded: Option<&LoadedModel>,
    provider_available: bool,
    task: &TaskRequirements,
    constraints: &RoutingConstraints,
    context_cost: &ContextCost,
    assessment: &EnvironmentAssessment,
    policy_inputs: &EffectivePolicyInputs,
    now: SystemTime,
) -> ModelCapabilityAssessment {
    let mut warnings = Vec::new();
    let mut reasons = Vec::new();
    let mut ineligible = false;
    let mut insufficient_info = false;
    let mut has_warnings = false;

    let prelim = crate::policy::evaluate_preliminary_policy_for_model(
        policy_inputs,
        assessment,
        Some(&installed.name),
        now,
    );
    let runtime_ctx = loaded.and_then(|l| l.runtime_context_length);

    let cap_report = build_capability_report(installed);

    if !provider_available {
        ineligible = true;
        reasons.push("provider is currently unavailable".to_string());
    }

    // Check required capabilities strictly (never infer missing metadata).
    let allow_unknown = task.accept_unknown_capabilities || constraints.allow_unknown_capabilities;
    let checks = [
        ("streaming", task.require_streaming, cap_report.streaming),
        ("completion", task.require_completion, cap_report.completion),
        ("tools", task.require_tools, cap_report.tools),
        ("thinking", task.require_thinking, cap_report.thinking),
        ("vision", task.require_vision, cap_report.vision),
    ];

    for (cap_name, required, status) in checks {
        if !required {
            continue;
        }
        match status {
            CapabilityStatus::Supported => {
                reasons.push(format!("required capability '{cap_name}' is supported"));
            }
            CapabilityStatus::Unsupported => {
                ineligible = true;
                reasons.push(format!("required capability '{cap_name}' is unsupported"));
            }
            CapabilityStatus::Unknown | CapabilityStatus::NotApplicable => {
                if allow_unknown {
                    has_warnings = true;
                    warnings.push(RoutingWarning {
                        code: "unknown_required_capability",
                        model_id: Some(installed.name.clone()),
                        message: format!(
                            "required capability '{cap_name}' is unknown; accepted under policy"
                        ),
                    });
                } else {
                    insufficient_info = true;
                    reasons.push(format!(
                        "required capability '{cap_name}' is unknown and not accepted by policy"
                    ));
                }
            }
        }
    }

    // Installed vs loaded residency & memory fit (never infer VRAM fit from param count).
    let memory_fit = match loaded {
        Some(lm) => {
            reasons.push("model is currently loaded in runtime memory".to_string());
            MemoryFitStatus::ObservedLoaded {
                allocated_bytes: lm.size_bytes,
                vram_bytes: lm.size_vram_bytes,
            }
        }
        None => {
            if !constraints.allow_unloaded_models {
                ineligible = true;
                reasons.push(
                    "model is not currently loaded and unloaded models are disallowed".to_string(),
                );
            } else {
                has_warnings = true;
                warnings.push(RoutingWarning {
                    code: "model_not_loaded",
                    model_id: Some(installed.name.clone()),
                    message: "model is installed but not currently loaded; loading requires additional time and unknown memory overhead".to_string(),
                });
            }
            MemoryFitStatus::Unknown
        }
    };

    // Evaluate provider-neutral final execution policy for this candidate.
    let model_req = ModelExecutionRequirements {
        model_id: installed.name.clone(),
        architecture_context_length: installed.architecture_context_length,
        configured_context_length: installed.configured_context_length,
        runtime_context_length: runtime_ctx,
        weight_size_bytes: installed.size_bytes,
        supports_streaming: cap_report.streaming == CapabilityStatus::Supported,
    };
    let final_policy = evaluate_final_policy(&FinalPolicyInput {
        model_requirements: &model_req,
        context_cost,
        assessment,
        inputs: policy_inputs,
        now,
    });

    let known_model_ctx = runtime_ctx
        .or(installed.configured_context_length)
        .or(installed.architecture_context_length);

    let context_compatibility = match final_policy.disposition {
        ExecutionDisposition::Reject => {
            ineligible = true;
            reasons.push("final execution policy rejected candidate".to_string());
            ContextCompatibility::InsufficientBudget
        }
        ExecutionDisposition::Reduce => {
            if constraints.allow_context_reduction {
                has_warnings = true;
                warnings.push(RoutingWarning {
                    code: "context_or_effort_reduction_required",
                    model_id: Some(installed.name.clone()),
                    message: "final execution policy requires reduced context or analysis effort"
                        .to_string(),
                });
                ContextCompatibility::NeedsReduction
            } else {
                ineligible = true;
                reasons.push(
                    "final execution policy requires reduction, which is disallowed by routing constraints".to_string(),
                );
                ContextCompatibility::InsufficientBudget
            }
        }
        ExecutionDisposition::Allow => {
            if known_model_ctx.is_none() {
                has_warnings = true;
                warnings.push(RoutingWarning {
                    code: "unknown_model_context_length",
                    model_id: Some(installed.name.clone()),
                    message: "model context length metadata unavailable; relying on conservative policy ceiling".to_string(),
                });
                ContextCompatibility::UnknownContextLimit
            } else {
                ContextCompatibility::Compatible
            }
        }
    };

    if let Some(min_ctx) = task.min_context_tokens {
        match known_model_ctx {
            Some(ctx) if ctx < min_ctx => {
                ineligible = true;
                reasons.push(format!(
                    "model context limit ({ctx}) is below task minimum ({min_ctx})"
                ));
            }
            None if !allow_unknown => {
                insufficient_info = true;
                reasons.push(format!(
                    "model context limit is unknown; cannot verify task minimum ({min_ctx})"
                ));
            }
            _ => {}
        }
    }

    let eligibility = if ineligible {
        ModelEligibility::Ineligible
    } else if insufficient_info {
        ModelEligibility::InsufficientInformation
    } else if has_warnings {
        ModelEligibility::EligibleWithWarnings
    } else {
        ModelEligibility::Eligible
    };

    ModelCapabilityAssessment {
        model_id: installed.name.clone(),
        purpose: task.purpose,
        installed: true,
        loaded: loaded.is_some(),
        parameter_size: installed.parameter_size.clone(),
        quantization_level: installed.quantization_level.clone(),
        family: installed.family.clone(),
        runtime_vram_bytes: loaded.and_then(|l| l.size_vram_bytes),
        capabilities: cap_report,
        context: ContextMetadataView {
            architecture_context_length: installed.architecture_context_length,
            configured_context_length: installed.configured_context_length,
            runtime_context_length: runtime_ctx,
            preliminary_budget_tokens: prelim.max_estimated_input_tokens,
            final_effective_input_budget: final_policy.effective_input_context_budget,
            estimated_input_tokens: context_cost.estimated_input_tokens,
            estimation_method: context_cost.estimation_method.clone(),
        },
        context_compatibility,
        memory_fit,
        // Never invent quality or performance rankings prior to M3.3 evidence.
        quality_ranking: None,
        performance_estimate: None,
        final_policy,
        eligibility,
        warnings,
        reasons,
    }
}

fn build_capability_report(installed: &InstalledModelSummary) -> CapabilityReport {
    let map_opt = |opt: Option<bool>| match opt {
        Some(true) => CapabilityStatus::Supported,
        Some(false) => CapabilityStatus::Unsupported,
        None => CapabilityStatus::Unknown,
    };

    match &installed.capabilities {
        Some(caps) => CapabilityReport {
            streaming: if caps.supports_streaming {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            },
            completion: map_opt(caps.supports_completion),
            thinking: map_opt(caps.supports_thinking),
            tools: map_opt(caps.supports_tools),
            vision: map_opt(caps.supports_vision),
            thinking_controls: installed.thinking_controls.clone(),
            raw_capabilities: caps.raw_capabilities.clone(),
        },
        None => CapabilityReport {
            streaming: CapabilityStatus::Unknown,
            completion: CapabilityStatus::Unknown,
            thinking: CapabilityStatus::Unknown,
            tools: CapabilityStatus::Unknown,
            vision: CapabilityStatus::Unknown,
            thinking_controls: installed.thinking_controls.clone(),
            raw_capabilities: Vec::new(),
        },
    }
}
