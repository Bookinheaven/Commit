//! Deterministic tests for M5.3 Model Capability Evaluator and Router.
//!
//! No test depends on a running Ollama instance, network, or real GPU.

use commit::context::ContextCost;
use commit::environment::{
    AccelerationBackend, EnvironmentAssessment, HardwareCapabilityProfile, HardwareProfile,
    InstalledModelSummary, ObservationStatus, Observed, OllamaEnvironment, RuntimeResourceSnapshot,
    TelemetryReliability,
};
use commit::policy::{EffectivePolicyInputs, HardSafetyLimits};
use commit::provider::{LoadedModel, ProviderCapabilities, ThinkingControlInfo};
use commit::routing::{
    CapabilityStatus, ContextCompatibility, MemoryFitStatus, ModelEligibility, RoleModelOverride,
    RouteDecision, RoutingConstraints, RoutingPreferences, TaskPurpose, TaskRequirements,
    evaluate_model_capability, plan_route,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(10_000)
}

fn sample_cost(est_tokens: u64) -> ContextCost {
    ContextCost {
        estimated_input_tokens: est_tokens,
        estimated_serialized_bytes: (est_tokens as usize) * 4,
        estimation_method: "approx_chars_ceil_div_4".to_string(),
        effective_input_token_budget: 6_000,
        effective_byte_budget: 24_000,
        reserved_output_tokens: 384,
        safety_margin_tokens: 384,
        is_within_token_budget: true,
        is_within_byte_budget: true,
        actual_provider_input_tokens: None,
        actual_provider_output_tokens: None,
    }
}

fn make_model(
    name: &str,
    caps: Option<ProviderCapabilities>,
    arch_ctx: Option<u64>,
    cfg_ctx: Option<u64>,
    thinking_controls: Option<ThinkingControlInfo>,
) -> InstalledModelSummary {
    InstalledModelSummary {
        name: name.to_string(),
        digest: Some(format!("sha256:{name}")),
        size_bytes: Some(1_500_000_000),
        parameter_size: Some("3B".to_string()),
        quantization_level: Some("Q4_K_M".to_string()),
        family: Some("qwen2".to_string()),
        capabilities: caps,
        thinking_controls,
        architecture_context_length: arch_ctx,
        configured_context_length: cfg_ctx,
    }
}

fn full_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_streaming: true,
        supports_completion: Some(true),
        supports_thinking: Some(true),
        supports_tools: Some(true),
        supports_vision: Some(false),
        supports_embedding: Some(false),
        raw_capabilities: vec![
            "completion".to_string(),
            "thinking".to_string(),
            "tools".to_string(),
        ],
    }
}

fn text_only_caps() -> ProviderCapabilities {
    ProviderCapabilities {
        supports_streaming: true,
        supports_completion: Some(true),
        supports_thinking: Some(false),
        supports_tools: Some(false),
        supports_vision: Some(false),
        supports_embedding: Some(false),
        raw_capabilities: vec!["completion".to_string()],
    }
}

fn loaded_entry(name: &str, runtime_ctx: Option<u64>, vram: Option<u64>) -> LoadedModel {
    LoadedModel {
        name: name.to_string(),
        digest: Some(format!("sha256:{name}")),
        size_bytes: Some(1_800_000_000),
        size_vram_bytes: vram,
        runtime_context_length: runtime_ctx,
        expires_at: None,
        parameter_size: Some("3B".to_string()),
        quantization_level: Some("Q4_K_M".to_string()),
        family: Some("qwen2".to_string()),
    }
}

fn make_assessment(
    installed: Vec<InstalledModelSummary>,
    loaded: Vec<LoadedModel>,
    available: bool,
    avail_ram_mib: Option<u64>,
) -> EnvironmentAssessment {
    let now = fixed_time();
    let ram = avail_ram_mib
        .map(|m| Observed::available(m * 1024 * 1024, "/proc/meminfo", now))
        .unwrap_or_else(|| Observed::unavailable(ObservationStatus::Unavailable, None, Some(now)));
    EnvironmentAssessment {
        hardware: HardwareProfile {
            os_name: "linux".to_string(),
            os_arch: "x86_64".to_string(),
            cpu_vendor: Observed::available("GenuineIntel".to_string(), "/proc/cpuinfo", now),
            cpu_model: Observed::available("Test CPU".to_string(), "/proc/cpuinfo", now),
            physical_cpu_cores: Observed::available(4, "/proc/cpuinfo", now),
            logical_cpu_cores: Observed::available(8, "os", now),
            total_system_ram_bytes: Observed::available(
                16 * 1024 * 1024 * 1024,
                "/proc/meminfo",
                now,
            ),
            gpus: Vec::new(),
            acceleration_backends: vec![AccelerationBackend::CpuOnly],
            telemetry_notes: Vec::new(),
        },
        runtime: RuntimeResourceSnapshot {
            observed_at: now,
            cpu_utilization_pct: Observed::unavailable(
                ObservationStatus::Unavailable,
                None,
                Some(now),
            ),
            available_system_ram_bytes: ram,
            used_system_ram_bytes: Observed::unavailable(
                ObservationStatus::Unavailable,
                None,
                Some(now),
            ),
            gpus: Vec::new(),
            cpu_temperature_c: Observed::unavailable(
                ObservationStatus::Unavailable,
                None,
                Some(now),
            ),
            active_models: loaded.clone(),
            active_models_status: ObservationStatus::Available,
        },
        capability: HardwareCapabilityProfile {
            has_reported_gpu: false,
            gpu_count: 0,
            max_single_gpu_vram_bytes: None,
            total_system_ram_bytes: Some(16 * 1024 * 1024 * 1024),
            available_system_ram_bytes: avail_ram_mib.map(|m| m * 1024 * 1024),
            logical_cpu_cores: Some(8),
            acceleration_backends: vec![AccelerationBackend::CpuOnly],
            telemetry_reliability: TelemetryReliability::Minimal,
            unknown_or_unsupported: Vec::new(),
            notes: Vec::new(),
        },
        ollama: Some(OllamaEnvironment {
            available,
            version: Some("0.40.16".to_string()),
            status: if available {
                ObservationStatus::Available
            } else {
                ObservationStatus::Unavailable
            },
            installed_models: installed,
            loaded_models: loaded,
            loaded_status: ObservationStatus::Available,
        }),
        privacy_sanitized: true,
    }
}

#[test]
fn test_01_02_03_04_05_06_07_capability_matrix_and_no_quality_scores() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let cost = sample_cost(500);
    let constraints = RoutingConstraints::default();

    // Supported text, thinking, tools; unsupported vision.
    let think_info = ThinkingControlInfo {
        advertised: true,
        supported_levels: Vec::new(),
        note: Some("advertised".to_string()),
    };
    let m_full = make_model(
        "m-full",
        Some(full_caps()),
        Some(32768),
        Some(8192),
        Some(think_info),
    );
    let lm = loaded_entry("m-full", Some(4096), Some(1_600_000_000));
    let assess = make_assessment(vec![m_full.clone()], vec![lm.clone()], true, Some(8192));

    let mut req = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
    req.require_tools = true;
    req.require_thinking = true;
    let ev = evaluate_model_capability(
        &m_full,
        Some(&lm),
        true,
        &req,
        &constraints,
        &cost,
        &assess,
        &policy,
        now,
    );
    assert_eq!(ev.eligibility, ModelEligibility::Eligible);
    assert_eq!(ev.capabilities.completion, CapabilityStatus::Supported);
    assert_eq!(ev.capabilities.tools, CapabilityStatus::Supported);
    assert_eq!(ev.capabilities.thinking, CapabilityStatus::Supported);
    assert_eq!(ev.capabilities.vision, CapabilityStatus::Unsupported);
    assert!(ev.capabilities.thinking_controls.is_some());
    // Must NEVER fabricate quality/performance rankings.
    assert_eq!(ev.quality_ranking, None);
    assert_eq!(ev.performance_estimate, None);

    // Require unsupported vision -> Ineligible.
    let mut vision_req = TaskRequirements::for_purpose(TaskPurpose::Specialist);
    vision_req.require_vision = true;
    let ev_vis = evaluate_model_capability(
        &m_full,
        Some(&lm),
        true,
        &vision_req,
        &constraints,
        &cost,
        &assess,
        &policy,
        now,
    );
    assert_eq!(ev_vis.eligibility, ModelEligibility::Ineligible);

    // Missing capability metadata -> InsufficientInformation unless accepted.
    let m_missing = make_model("m-unknown", None, None, None, None);
    let ev_unk = evaluate_model_capability(
        &m_missing,
        None,
        true,
        &TaskRequirements::for_purpose(TaskPurpose::Analyzer),
        &constraints,
        &cost,
        &assess,
        &policy,
        now,
    );
    assert_eq!(
        ev_unk.eligibility,
        ModelEligibility::InsufficientInformation
    );
    assert_eq!(ev_unk.capabilities.completion, CapabilityStatus::Unknown);
    assert_eq!(ev_unk.memory_fit, MemoryFitStatus::Unknown);
}

#[test]
fn test_08_09_10_11_context_distinction_and_unknown_vram_fit() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let constraints = RoutingConstraints::default();

    let model = make_model(
        "ctx-model",
        Some(text_only_caps()),
        Some(262_144),
        Some(8_192),
        None,
    );
    let loaded = loaded_entry("ctx-model", Some(4_096), Some(1_200_000_000));
    let assess = make_assessment(vec![model.clone()], vec![loaded.clone()], true, Some(8192));

    let ev_loaded = evaluate_model_capability(
        &model,
        Some(&loaded),
        true,
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &constraints,
        &sample_cost(500),
        &assess,
        &policy,
        now,
    );
    assert_eq!(ev_loaded.context.architecture_context_length, Some(262_144));
    assert_eq!(ev_loaded.context.configured_context_length, Some(8_192));
    assert_eq!(ev_loaded.context.runtime_context_length, Some(4_096));
    assert!(matches!(
        ev_loaded.memory_fit,
        MemoryFitStatus::ObservedLoaded { .. }
    ));

    // Unloaded model has MemoryFitStatus::Unknown (never inferred from param size).
    let ev_unloaded = evaluate_model_capability(
        &model,
        None,
        true,
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &constraints,
        &sample_cost(500),
        &assess,
        &policy,
        now,
    );
    assert_eq!(ev_unloaded.memory_fit, MemoryFitStatus::Unknown);
    assert_eq!(
        ev_unloaded.eligibility,
        ModelEligibility::EligibleWithWarnings
    );

    // Oversized cost with disallow reduction -> Ineligible (InsufficientBudget).
    let no_reduce = RoutingConstraints {
        allow_context_reduction: false,
        ..Default::default()
    };
    let ev_over = evaluate_model_capability(
        &model,
        Some(&loaded),
        true,
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &no_reduce,
        &sample_cost(5_000),
        &assess,
        &policy,
        now,
    );
    assert_eq!(
        ev_over.context_compatibility,
        ContextCompatibility::InsufficientBudget
    );
    assert_eq!(ev_over.eligibility, ModelEligibility::Ineligible);
}

#[test]
fn test_12_24_resource_pressure_and_policy_rejection() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs {
        hard_limits: HardSafetyLimits {
            critical_free_ram_bytes: 512 * 1024 * 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    let model = make_model("m1", Some(text_only_caps()), Some(8192), None, None);
    let assess = make_assessment(vec![model.clone()], Vec::new(), true, Some(200)); // below critical!
    let decision = plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &RoutingPreferences::default(),
        &RoutingConstraints::default(),
        &sample_cost(500),
        &assess,
        &policy,
        now,
    );
    assert!(matches!(decision, RouteDecision::Unavailable { .. }));
}

#[test]
fn test_13_14_15_explicit_pinned_model_behavior() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let constraints = RoutingConstraints::default();
    let m1 = make_model("alpha", Some(text_only_caps()), Some(8192), None, None);
    let m2 = make_model("beta", Some(full_caps()), Some(8192), None, None);
    let assess = make_assessment(
        vec![m1, m2],
        vec![loaded_entry("alpha", Some(8192), None)],
        true,
        Some(8192),
    );

    // 13. Valid pin selects exact model.
    let d_ok = plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &RoutingPreferences {
            pinned_model: Some("beta".to_string()),
            ..Default::default()
        },
        &constraints,
        &sample_cost(400),
        &assess,
        &policy,
        now,
    );
    match d_ok {
        RouteDecision::Selected { plan, explanation } => {
            assert_eq!(plan.stages[0].model_id, "beta");
            assert_eq!(explanation.fallback_alternatives, vec!["alpha"]);
        }
        other => panic!("expected Selected, got {other:?}"),
    }

    // 14. Missing pin refuses silent substitution and offers alternatives.
    let d_missing = plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &RoutingPreferences {
            pinned_model: Some("does-not-exist".to_string()),
            ..Default::default()
        },
        &constraints,
        &sample_cost(400),
        &assess,
        &policy,
        now,
    );
    match d_missing {
        RouteDecision::Unavailable { explanation, .. } => {
            assert!(explanation.selected_model_ids.is_empty());
            assert_eq!(explanation.fallback_alternatives, vec!["alpha", "beta"]);
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // 15. Ineligible pin (alpha lacks tools) refuses silent substitution and offers beta.
    let mut tool_task = TaskRequirements::for_purpose(TaskPurpose::Specialist);
    tool_task.require_tools = true;
    let d_inelig = plan_route(
        &tool_task,
        &RoutingPreferences {
            pinned_model: Some("alpha".to_string()),
            ..Default::default()
        },
        &constraints,
        &sample_cost(400),
        &assess,
        &policy,
        now,
    );
    match d_inelig {
        RouteDecision::Unavailable { explanation, .. } => {
            assert_eq!(explanation.fallback_alternatives, vec!["beta"]);
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[test]
fn test_16_17_18_19_20_single_requires_selection_unavailable_and_loaded_tie_breaker() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let constraints = RoutingConstraints::default();
    let task = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);

    // 18. Zero models -> Unavailable.
    let empty_assess = make_assessment(Vec::new(), Vec::new(), true, Some(8192));
    assert!(matches!(
        plan_route(
            &task,
            &RoutingPreferences::default(),
            &constraints,
            &sample_cost(200),
            &empty_assess,
            &policy,
            now
        ),
        RouteDecision::Unavailable { .. }
    ));

    // 16. Sole eligible model -> Selected automatically.
    let solo = make_model("solo", Some(text_only_caps()), Some(8192), None, None);
    let solo_assess = make_assessment(vec![solo], Vec::new(), true, Some(8192));
    match plan_route(
        &task,
        &RoutingPreferences::default(),
        &constraints,
        &sample_cost(200),
        &solo_assess,
        &policy,
        now,
    ) {
        RouteDecision::Selected { plan, explanation } => {
            assert!(!plan.is_multi_model);
            assert_eq!(plan.stages[0].model_id, "solo");
            assert_eq!(explanation.selected_model_ids, vec!["solo"]);
        }
        other => panic!("expected Selected, got {other:?}"),
    }

    // 17 & 20. Two equivalent unloaded models -> RequiresSelection deterministically sorted.
    let m1 = make_model("zeta", Some(text_only_caps()), Some(8192), None, None);
    let m2 = make_model("alpha", Some(text_only_caps()), Some(8192), None, None);
    let both_unloaded = make_assessment(vec![m1.clone(), m2.clone()], Vec::new(), true, Some(8192));
    let d1 = plan_route(
        &task,
        &RoutingPreferences::default(),
        &constraints,
        &sample_cost(200),
        &both_unloaded,
        &policy,
        now,
    );
    let d2 = plan_route(
        &task,
        &RoutingPreferences::default(),
        &constraints,
        &sample_cost(200),
        &both_unloaded,
        &policy,
        now,
    );
    assert_eq!(d1, d2);
    match d1 {
        RouteDecision::RequiresSelection { candidates, .. } => {
            let ids: Vec<&str> = candidates.iter().map(|c| c.model_id.as_str()).collect();
            assert_eq!(ids, vec!["alpha", "zeta"]);
        }
        other => panic!("expected RequiresSelection, got {other:?}"),
    }

    // 19. One loaded, one unloaded -> loaded model breaks tie with explicit flag.
    let one_loaded = make_assessment(
        vec![m1, m2],
        vec![loaded_entry("zeta", Some(8192), Some(1_500_000_000))],
        true,
        Some(8192),
    );
    match plan_route(
        &task,
        &RoutingPreferences::default(),
        &constraints,
        &sample_cost(200),
        &one_loaded,
        &policy,
        now,
    ) {
        RouteDecision::Selected { plan, explanation } => {
            assert_eq!(plan.stages[0].model_id, "zeta");
            assert!(explanation.loaded_status_influenced_decision);
        }
        other => panic!("expected Selected, got {other:?}"),
    }
}

#[test]
fn test_21_22_23_single_default_and_optional_sequential_multi_model_plans() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let constraints = RoutingConstraints::default();
    let m1 = make_model("analyzer-m", Some(text_only_caps()), Some(8192), None, None);
    let m2 = make_model("gen-m", Some(full_caps()), Some(8192), None, None);
    let assess = make_assessment(
        vec![m1, m2],
        vec![loaded_entry("gen-m", Some(8192), None)],
        true,
        Some(8192),
    );

    // 21. Single-model is default: sequential_stages ignored with warning when enable_multi_model=false.
    let default_prefs = RoutingPreferences {
        enable_multi_model: false,
        sequential_stages: vec![RoleModelOverride {
            purpose: TaskPurpose::Analyzer,
            model_id: "analyzer-m".to_string(),
            requirements: None,
        }],
        ..Default::default()
    };
    match plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &default_prefs,
        &constraints,
        &sample_cost(400),
        &assess,
        &policy,
        now,
    ) {
        RouteDecision::Selected { plan, explanation } => {
            assert!(!plan.is_multi_model);
            assert!(
                explanation
                    .warnings
                    .iter()
                    .any(|w| w.code == "multi_model_disabled_default")
            );
        }
        other => panic!("expected Selected, got {other:?}"),
    }

    // 22. Valid explicit sequential multi-model route plan.
    let multi_prefs = RoutingPreferences {
        enable_multi_model: true,
        sequential_stages: vec![
            RoleModelOverride {
                purpose: TaskPurpose::Analyzer,
                model_id: "analyzer-m".to_string(),
                requirements: None,
            },
            RoleModelOverride {
                purpose: TaskPurpose::PrimaryGenerator,
                model_id: "gen-m".to_string(),
                requirements: None,
            },
        ],
        ..Default::default()
    };
    match plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &multi_prefs,
        &constraints,
        &sample_cost(400),
        &assess,
        &policy,
        now,
    ) {
        RouteDecision::Selected { plan, explanation } => {
            assert!(plan.is_multi_model);
            assert_eq!(plan.allowed_concurrency, 1);
            assert_eq!(plan.stages.len(), 2);
            assert!(plan.stages[0].depends_on_stages.is_empty());
            assert_eq!(plan.stages[1].depends_on_stages, vec![0]);
            assert_eq!(explanation.selected_model_ids, vec!["analyzer-m", "gen-m"]);
        }
        other => panic!("expected Selected multi-model plan, got {other:?}"),
    }

    // 23. Invalid stage (analyzer-m lacks tools) rejects the multi-model plan cleanly.
    let mut tool_req = TaskRequirements::for_purpose(TaskPurpose::Analyzer);
    tool_req.require_tools = true;
    let bad_multi = RoutingPreferences {
        enable_multi_model: true,
        sequential_stages: vec![RoleModelOverride {
            purpose: TaskPurpose::Analyzer,
            model_id: "analyzer-m".to_string(),
            requirements: Some(tool_req),
        }],
        ..Default::default()
    };
    assert!(matches!(
        plan_route(
            &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
            &bad_multi,
            &constraints,
            &sample_cost(400),
            &assess,
            &policy,
            now,
        ),
        RouteDecision::Unavailable { .. }
    ));
}

#[test]
fn test_25_26_27_unsupported_provider_explanation_and_no_downloads() {
    let now = fixed_time();
    let policy = EffectivePolicyInputs::default();
    let constraints = RoutingConstraints::default();
    let m_no_stream = make_model(
        "nostream",
        Some(ProviderCapabilities {
            supports_streaming: false,
            supports_completion: Some(true),
            ..Default::default()
        }),
        Some(8192),
        None,
        None,
    );
    let assess = make_assessment(vec![m_no_stream], Vec::new(), true, Some(8192));
    match plan_route(
        &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
        &RoutingPreferences::default(),
        &constraints,
        &sample_cost(300),
        &assess,
        &policy,
        now,
    ) {
        RouteDecision::Unavailable { explanation, .. } => {
            assert_eq!(explanation.evaluated_candidates.len(), 1);
            assert_eq!(
                explanation.evaluated_candidates[0].eligibility,
                ModelEligibility::Ineligible
            );
            assert!(!explanation.resource_constraints_considered.is_empty());
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }

    // Provider unavailable -> Unavailable with zero silent fallback/download.
    let down = make_assessment(Vec::new(), Vec::new(), false, Some(8192));
    assert!(matches!(
        plan_route(
            &TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
            &RoutingPreferences::default(),
            &constraints,
            &sample_cost(300),
            &down,
            &policy,
            now,
        ),
        RouteDecision::Unavailable { .. }
    ));
}
