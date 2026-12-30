//! Deterministic, conservative policy evaluation with strict safety precedence.

use crate::environment::EnvironmentAssessment;
use crate::policy::model::{
    AnalysisEffort, EffectivePolicyInputs, ExecutionDisposition, FinalExecutionPolicy,
    FinalPolicyInput, HardSafetyLimits, PreliminaryPolicy, ResourcePressureLevel, ResourceProfile,
};
use std::time::{Duration, SystemTime};

const UNKNOWN_RAM_CONSERVATIVE_INPUT_CAP: u64 = 4_096;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedPreferences {
    pub profile: ResourceProfile,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_serialized_bytes: usize,
    pub max_request_timeout: Duration,
    pub max_selected_files: Option<usize>,
    pub max_evidence_units: Option<usize>,
    pub max_concurrency: usize,
    pub gpu_temp_stop_c: f64,
    pub allow_remote_endpoint: bool,
    pub require_secret_scan: bool,
}

struct ProfileBaseline {
    effort: AnalysisEffort,
    input_tokens: u64,
    output_tokens: u64,
    safety_margin_tokens: u64,
    serialized_bytes: usize,
    max_selected_files: usize,
    max_evidence_units: usize,
    timeout: Duration,
}

fn baseline_for(profile: ResourceProfile) -> ProfileBaseline {
    match profile {
        ResourceProfile::Simple => ProfileBaseline {
            effort: AnalysisEffort::Minimal,
            input_tokens: 3_072,
            output_tokens: 256,
            safety_margin_tokens: 256,
            serialized_bytes: 12_288,
            max_selected_files: 6,
            max_evidence_units: 18,
            timeout: Duration::from_secs(45),
        },
        ResourceProfile::Balanced => ProfileBaseline {
            effort: AnalysisEffort::Standard,
            input_tokens: 6_144,
            output_tokens: 384,
            safety_margin_tokens: 384,
            serialized_bytes: 24_576,
            max_selected_files: 16,
            max_evidence_units: 64,
            timeout: Duration::from_secs(90),
        },
        ResourceProfile::Quality => ProfileBaseline {
            effort: AnalysisEffort::Thorough,
            input_tokens: 8_192,
            output_tokens: 512,
            safety_margin_tokens: 512,
            serialized_bytes: 32_768,
            max_selected_files: 32,
            max_evidence_units: 128,
            timeout: Duration::from_secs(180),
        },
    }
}

/// Resolve user + repository preferences clamped strictly by hard safety limits.
///
/// Precedence: `hard_limits > global_prefs > repo_prefs` (repo overrides may only tighten).
pub(crate) fn resolve_effective_preferences(
    inputs: &EffectivePolicyInputs,
) -> (ResolvedPreferences, Vec<String>, Vec<String>) {
    let hard = &inputs.hard_limits;
    let global = &inputs.global_prefs;
    let repo = &inputs.repo_prefs;
    let mut warnings = Vec::new();
    let mut reasons = Vec::new();

    // Profile selection: repo may override global profile only toward equal/lighter effort.
    let global_profile = global.profile.unwrap_or_default();
    let profile = match repo.profile {
        Some(rp) if profile_weight(rp) > profile_weight(global_profile) => {
            warnings.push(format!(
                "repo profile override {:?} ignored because it exceeds global profile {:?}",
                rp, global_profile
            ));
            global_profile
        }
        Some(rp) => rp,
        None => global_profile,
    };
    let base = baseline_for(profile);
    reasons.push(format!(
        "profile={profile:?} effort={:?} (controls analysis effort, not commit style)",
        base.effort
    ));

    let max_input_tokens = resolve_upper_u64(
        "max_input_tokens",
        base.input_tokens,
        global.max_input_tokens,
        repo.max_input_tokens,
        hard.max_input_tokens,
        &mut warnings,
    );
    let max_output_tokens = resolve_upper_u64(
        "max_output_tokens",
        base.output_tokens,
        global.max_output_tokens,
        repo.max_output_tokens,
        hard.max_output_tokens,
        &mut warnings,
    );
    let max_serialized_bytes = resolve_upper_usize(
        "max_serialized_bytes",
        base.serialized_bytes,
        global.max_serialized_bytes,
        repo.max_serialized_bytes,
        hard.max_serialized_bytes,
        &mut warnings,
    );
    let max_request_timeout = resolve_upper_duration(
        "max_request_timeout",
        base.timeout,
        global.max_request_timeout,
        repo.max_request_timeout,
        hard.max_request_timeout,
        &mut warnings,
    );
    let max_concurrency = resolve_upper_usize(
        "max_concurrency",
        1,
        global.max_concurrency,
        repo.max_concurrency,
        hard.max_concurrency.max(1),
        &mut warnings,
    )
    .max(1);

    let max_selected_files = Some(resolve_upper_usize(
        "max_selected_files",
        base.max_selected_files,
        global.max_selected_files,
        repo.max_selected_files,
        usize::MAX,
        &mut warnings,
    ));
    let max_evidence_units = Some(resolve_upper_usize(
        "max_evidence_units",
        base.max_evidence_units,
        global.max_evidence_units,
        repo.max_evidence_units,
        usize::MAX,
        &mut warnings,
    ));

    let global_temp_stop = global
        .gpu_temp_stop_c
        .unwrap_or(hard.gpu_temp_stop_c)
        .min(hard.gpu_temp_stop_c);
    let gpu_temp_stop_c = match repo.gpu_temp_stop_c {
        Some(rt) if !rt.is_finite() || rt <= 0.0 => {
            warnings.push(format!(
                "repo gpu_temp_stop_c ({rt}) ignored; must be a finite positive temperature"
            ));
            global_temp_stop
        }
        Some(rt) if rt > global_temp_stop => {
            warnings.push(format!(
                "repo gpu_temp_stop_c ({rt:.1}C) ignored; cannot weaken limit ({global_temp_stop:.1}C)"
            ));
            global_temp_stop
        }
        Some(rt) => rt,
        None => global_temp_stop,
    };

    // Privacy booleans: repo can NEVER enable remote endpoints or disable secret scanning.
    let global_remote = hard.allow_remote_endpoint && global.allow_remote_endpoint.unwrap_or(false);
    let allow_remote_endpoint = match repo.allow_remote_endpoint {
        Some(true) if !global_remote => {
            warnings.push(
                "repo allow_remote_endpoint=true ignored; repository config cannot enable remote inference".to_string(),
            );
            false
        }
        Some(false) => false,
        _ => global_remote,
    };

    let global_scan = hard.require_secret_scan || global.require_secret_scan.unwrap_or(true);
    let require_secret_scan = match repo.require_secret_scan {
        Some(false) if global_scan => {
            warnings.push(
                "repo require_secret_scan=false ignored; repository config cannot weaken secret scanning".to_string(),
            );
            true
        }
        Some(true) => true,
        _ => global_scan,
    };

    (
        ResolvedPreferences {
            profile,
            max_input_tokens,
            max_output_tokens,
            max_serialized_bytes,
            max_request_timeout,
            max_selected_files,
            max_evidence_units,
            max_concurrency,
            gpu_temp_stop_c,
            allow_remote_endpoint,
            require_secret_scan,
        },
        warnings,
        reasons,
    )
}

/// Evaluate current system resource pressure without treating missing telemetry as unlimited.
pub fn assess_resource_pressure(
    assessment: &EnvironmentAssessment,
    hard: &HardSafetyLimits,
    effective_gpu_temp_stop_c: f64,
    now: SystemTime,
) -> (ResourcePressureLevel, Vec<String>, Vec<String>) {
    assess_resource_pressure_for_model(assessment, hard, effective_gpu_temp_stop_c, None, now)
}

/// Evaluate system resource pressure while distinguishing the target model's own resident
/// GPU VRAM allocation from unrelated external GPU contention.
///
/// The target model's memory is still genuinely consumed: free VRAM is always checked
/// against conservative KV-cache/inference headroom floors (`256 MiB` warn, `128 MiB` critical)
/// even when the target model is already resident.
pub fn assess_resource_pressure_for_model(
    assessment: &EnvironmentAssessment,
    hard: &HardSafetyLimits,
    effective_gpu_temp_stop_c: f64,
    target_model: Option<&str>,
    now: SystemTime,
) -> (ResourcePressureLevel, Vec<String>, Vec<String>) {
    const MIB: u64 = 1024 * 1024;
    const RESIDENT_KV_WARN_BYTES: u64 = 256 * MIB;
    const RESIDENT_KV_CRITICAL_BYTES: u64 = 128 * MIB;

    let rt = &assessment.runtime;
    let mut warnings = Vec::new();
    let mut reasons = Vec::new();
    let mut level = ResourcePressureLevel::Normal;
    let mut any_observation = false;

    let resident_target_vram_bytes: u64 = match (target_model, &assessment.ollama) {
        (Some(target), Some(ollama)) if !target.trim().is_empty() => ollama
            .loaded_models
            .iter()
            .filter(|m| m.name.eq_ignore_ascii_case(target.trim()))
            .filter_map(|m| m.size_vram_bytes)
            .sum(),
        _ => 0,
    };
    if resident_target_vram_bytes > 0 {
        reasons.push(format!(
            "target model '{}' already occupies ~{} MiB resident VRAM (observed; excluded from external contention check only, still counted against free headroom)",
            target_model.unwrap_or(""),
            resident_target_vram_bytes / MIB
        ));
    }

    if rt.is_stale(now, hard.max_telemetry_age) {
        warnings.push(
            "runtime resource observation is stale; applying conservative pressure posture"
                .to_string(),
        );
        level = max_pressure(level, ResourcePressureLevel::Unknown);
    }

    if let Some(avail_ram) = rt.available_system_ram_bytes.value {
        any_observation = true;
        if avail_ram <= hard.critical_free_ram_bytes {
            level = max_pressure(level, ResourcePressureLevel::Critical);
            reasons.push(format!(
                "available system RAM ({} MiB) is at/below critical threshold ({} MiB)",
                avail_ram / (1024 * 1024),
                hard.critical_free_ram_bytes / (1024 * 1024)
            ));
        } else if avail_ram <= hard.min_free_ram_bytes {
            level = max_pressure(level, ResourcePressureLevel::High);
            reasons.push(format!(
                "available system RAM ({} MiB) is below warning threshold ({} MiB)",
                avail_ram / (1024 * 1024),
                hard.min_free_ram_bytes / (1024 * 1024)
            ));
        }
    } else {
        warnings
            .push("available system RAM unavailable; not assuming unlimited memory".to_string());
    }

    if let Some(cpu_temp) = rt.cpu_temperature_c.value {
        any_observation = true;
        let sensor = rt
            .cpu_temperature_c
            .source
            .as_deref()
            .unwrap_or("unknown sensor");
        if cpu_temp >= hard.cpu_temp_stop_c {
            level = max_pressure(level, ResourcePressureLevel::Critical);
            reasons.push(format!(
                "CPU temperature ({cpu_temp:.1}C from {sensor}) reached stop threshold ({:.1}C)",
                hard.cpu_temp_stop_c
            ));
        } else if cpu_temp >= hard.cpu_temp_warn_c {
            level = max_pressure(level, ResourcePressureLevel::Elevated);
            warnings.push(format!(
                "CPU temperature ({cpu_temp:.1}C from {sensor}) reached warning threshold ({:.1}C)",
                hard.cpu_temp_warn_c
            ));
        }
    } else {
        warnings.push(
            "CPU temperature sensor unavailable; CPU thermal stop threshold cannot be enforced from CPU telemetry"
                .to_string(),
        );
    }

    for gpu in &rt.gpus {
        if let Some(avail_vram) = gpu.available_vram_bytes.value {
            any_observation = true;
            if resident_target_vram_bytes > 0 && rt.gpus.len() == 1 {
                // Separate target model residency from external GPU consumption on single-GPU
                // hosts (Ollama /api/ps does not attribute residency per GPU on multi-GPU hosts).
                let external_used_vram = gpu
                    .used_vram_bytes
                    .value
                    .map(|used| used.saturating_sub(resident_target_vram_bytes));
                let avail_excl_target = external_used_vram.and_then(|ext| {
                    gpu.used_vram_bytes
                        .value
                        .map(|u| u.saturating_add(avail_vram).saturating_sub(ext))
                });

                if avail_vram < RESIDENT_KV_CRITICAL_BYTES {
                    level = max_pressure(level, ResourcePressureLevel::Critical);
                    reasons.push(format!(
                        "GPU #{} remaining free VRAM ({} MiB) is below critical KV-cache headroom ({} MiB) with target model resident",
                        gpu.index,
                        avail_vram / MIB,
                        RESIDENT_KV_CRITICAL_BYTES / MIB
                    ));
                } else if avail_vram < RESIDENT_KV_WARN_BYTES {
                    level = max_pressure(level, ResourcePressureLevel::Elevated);
                    warnings.push(format!(
                        "GPU #{} remaining free VRAM ({} MiB) is below recommended KV-cache headroom ({} MiB) with target model resident",
                        gpu.index,
                        avail_vram / MIB,
                        RESIDENT_KV_WARN_BYTES / MIB
                    ));
                }
                if let Some(avail_ext) = avail_excl_target
                    && avail_ext < hard.min_free_vram_bytes
                {
                    level = max_pressure(level, ResourcePressureLevel::Elevated);
                    warnings.push(format!(
                        "GPU #{} external VRAM usage leaves only {} MiB excluding target model (below {} MiB threshold)",
                        gpu.index,
                        avail_ext / MIB,
                        hard.min_free_vram_bytes / MIB
                    ));
                }
            } else if avail_vram < hard.min_free_vram_bytes {
                level = max_pressure(level, ResourcePressureLevel::Elevated);
                warnings.push(format!(
                    "GPU #{} available VRAM ({} MiB) is below threshold ({} MiB) (target model not reported resident)",
                    gpu.index,
                    avail_vram / MIB,
                    hard.min_free_vram_bytes / MIB
                ));
            }
        }
        if let Some(temp) = gpu.temperature_c.value {
            any_observation = true;
            if temp >= effective_gpu_temp_stop_c {
                level = max_pressure(level, ResourcePressureLevel::Critical);
                reasons.push(format!(
                    "GPU #{} temperature ({temp:.1}C) reached stop threshold ({effective_gpu_temp_stop_c:.1}C)",
                    gpu.index
                ));
            } else if temp >= hard.gpu_temp_warn_c {
                level = max_pressure(level, ResourcePressureLevel::Elevated);
                warnings.push(format!(
                    "GPU #{} temperature ({temp:.1}C) reached warning threshold ({:.1}C)",
                    gpu.index, hard.gpu_temp_warn_c
                ));
            }
        }
    }

    if !any_observation && level == ResourcePressureLevel::Normal {
        level = ResourcePressureLevel::Unknown;
        warnings.push("no live RAM/thermal/VRAM telemetry available; applying conservative unknown-resource policy".to_string());
    }

    (level, warnings, reasons)
}

/// Derive a model-independent [`PreliminaryPolicy`] before context compilation and model routing.
pub fn evaluate_preliminary_policy(
    inputs: &EffectivePolicyInputs,
    assessment: &EnvironmentAssessment,
    now: SystemTime,
) -> PreliminaryPolicy {
    evaluate_preliminary_policy_for_model(inputs, assessment, None, now)
}

/// Derive a [`PreliminaryPolicy`] optionally accounting for the selected model's already-resident
/// GPU VRAM allocation so self-residency is not misclassified as external GPU contention.
pub fn evaluate_preliminary_policy_for_model(
    inputs: &EffectivePolicyInputs,
    assessment: &EnvironmentAssessment,
    target_model: Option<&str>,
    now: SystemTime,
) -> PreliminaryPolicy {
    let (resolved, mut warnings, mut reasons) = resolve_effective_preferences(inputs);
    let base = baseline_for(resolved.profile);

    let (pressure_level, p_warnings, p_reasons) = assess_resource_pressure_for_model(
        assessment,
        &inputs.hard_limits,
        resolved.gpu_temp_stop_c,
        target_model,
        now,
    );
    warnings.extend(p_warnings);
    reasons.extend(p_reasons);

    let mut max_input = resolved.max_input_tokens;
    let mut max_bytes = resolved.max_serialized_bytes;
    let mut max_files = resolved.max_selected_files;
    let mut max_units = resolved.max_evidence_units;
    let mut reduce_advanced_analysis = false;

    // Conservative cap when available RAM is unknown (never assume unlimited memory).
    if assessment
        .runtime
        .available_system_ram_bytes
        .value
        .is_none()
        && max_input > UNKNOWN_RAM_CONSERVATIVE_INPUT_CAP
    {
        max_input = UNKNOWN_RAM_CONSERVATIVE_INPUT_CAP;
        reasons.push(format!(
            "capped preliminary input tokens to {UNKNOWN_RAM_CONSERVATIVE_INPUT_CAP} because available RAM is unknown"
        ));
    }

    match pressure_level {
        ResourcePressureLevel::Normal => {}
        ResourcePressureLevel::Unknown => {
            reduce_advanced_analysis = true;
            reasons.push(
                "unknown telemetry posture: reducing advanced analysis conservatively".to_string(),
            );
        }
        ResourcePressureLevel::Elevated => {
            max_input = (max_input * 3) / 4;
            max_bytes = (max_bytes * 3) / 4;
            reduce_advanced_analysis = true;
            reasons
                .push("elevated resource pressure: reduced input/byte budget by 25%".to_string());
        }
        ResourcePressureLevel::High => {
            max_input /= 2;
            max_bytes /= 2;
            max_units = max_units.map(|u| (u / 2).max(1));
            max_files = max_files.map(|f| (f / 2).max(1));
            reduce_advanced_analysis = true;
            reasons
                .push("high resource pressure: halved budget and evidence unit limits".to_string());
        }
        ResourcePressureLevel::Critical => {
            max_input /= 4;
            max_bytes /= 4;
            max_units = max_units.map(|u| (u / 4).max(1));
            max_files = max_files.map(|f| (f / 4).max(1));
            reduce_advanced_analysis = true;
            warnings.push(
                "critical resource pressure detected; execution may be rejected by final policy"
                    .to_string(),
            );
        }
    }

    if let Some(ollama) = &assessment.ollama
        && !ollama.available
    {
        warnings.push("local Ollama provider currently unavailable".to_string());
    }

    PreliminaryPolicy {
        profile: resolved.profile,
        analysis_effort: base.effort,
        max_estimated_input_tokens: max_input,
        reserved_output_tokens: resolved.max_output_tokens,
        safety_margin_tokens: base.safety_margin_tokens,
        max_serialized_bytes: max_bytes,
        max_selected_files: max_files,
        max_evidence_units: max_units,
        max_request_timeout: resolved.max_request_timeout,
        max_concurrency: resolved.max_concurrency,
        reduce_advanced_analysis,
        pressure_level,
        allow_remote_endpoint: resolved.allow_remote_endpoint,
        require_secret_scan: resolved.require_secret_scan,
        warnings,
        reasons,
    }
}

/// Evaluate the provider-neutral final execution policy using model context metadata,
/// compiled context cost, hardware capability, and live resource pressure.
pub fn evaluate_final_policy(input: &FinalPolicyInput<'_>) -> FinalExecutionPolicy {
    let prelim = evaluate_preliminary_policy_for_model(
        input.inputs,
        input.assessment,
        Some(&input.model_requirements.model_id),
        input.now,
    );
    let mut warnings = prelim.warnings.clone();
    let mut reasons = prelim.reasons.clone();

    let model_ctx = input
        .model_requirements
        .runtime_context_length
        .or(input.model_requirements.configured_context_length)
        .or(input.model_requirements.architecture_context_length);

    let max_output_tokens = prelim.reserved_output_tokens;
    let safety_margin_tokens = prelim.safety_margin_tokens;

    // `prelim.max_estimated_input_tokens` is ALREADY the input token budget.
    // Subtract output + safety reservations from the model's total context window FIRST,
    // then cap by the policy's input budget (never double-subtract reservations).
    let (raw_ceiling, net_input_signed) = match model_ctx {
        Some(ctx) => {
            let source = if input.model_requirements.runtime_context_length.is_some() {
                "runtime_context_length"
            } else if input.model_requirements.configured_context_length.is_some() {
                "configured_context_length"
            } else {
                "architecture_context_length"
            };
            let model_net =
                i128::from(ctx) - i128::from(max_output_tokens) - i128::from(safety_margin_tokens);
            let policy_cap = i128::from(prelim.max_estimated_input_tokens);
            let capped = model_net.min(policy_cap);
            reasons.push(format!(
                "model context ceiling derived from {source}={ctx} (net_input={model_net}), capped by policy_input={}",
                prelim.max_estimated_input_tokens
            ));
            (ctx, capped)
        }
        None => {
            warnings.push(
                "model context length unknown; applying conservative preliminary policy ceiling"
                    .to_string(),
            );
            (
                prelim.max_estimated_input_tokens,
                i128::from(prelim.max_estimated_input_tokens),
            )
        }
    };
    let effective_input_context_budget = if net_input_signed <= 0 {
        0
    } else {
        net_input_signed.min(i128::from(u64::MAX)) as u64
    };

    let disposition = if prelim.pressure_level == ResourcePressureLevel::Critical {
        reasons.push("rejecting execution due to critical resource/thermal pressure".to_string());
        ExecutionDisposition::Reject
    } else if net_input_signed <= 0 {
        reasons.push(format!(
            "rejecting execution: context ceiling ({raw_ceiling}) leaves no room after output ({max_output_tokens}) + safety margin ({safety_margin_tokens})"
        ));
        ExecutionDisposition::Reject
    } else if input.context_cost.estimated_input_tokens > effective_input_context_budget {
        reasons.push(format!(
            "reducing context required: estimated input ({}) exceeds effective budget ({effective_input_context_budget})",
            input.context_cost.estimated_input_tokens
        ));
        ExecutionDisposition::Reduce
    } else if matches!(
        prelim.pressure_level,
        ResourcePressureLevel::Elevated | ResourcePressureLevel::High
    ) {
        reasons.push(format!(
            "reducing analysis effort due to {:?} resource pressure",
            prelim.pressure_level
        ));
        ExecutionDisposition::Reduce
    } else {
        reasons.push("execution permitted within configured limits".to_string());
        ExecutionDisposition::Allow
    };

    let enforced_limits = vec![
        format!("effective_input_context_budget={effective_input_context_budget}"),
        format!("max_output_tokens={max_output_tokens}"),
        format!(
            "request_deadline_secs={}",
            prelim.max_request_timeout.as_secs()
        ),
        format!("allowed_concurrency={}", prelim.max_concurrency),
    ];

    let mut external_observations = vec![
        "external inference process RAM and GPU VRAM allocation are monitored only (not enforced by Commit)".to_string(),
        "physical CPU/GPU temperature and OS throttling are external conditions (not enforced by Commit)".to_string(),
    ];
    if let Some(avail_ram) = input.assessment.runtime.available_system_ram_bytes.value {
        external_observations.push(format!(
            "observed_available_system_ram_mib={}",
            avail_ram / (1024 * 1024)
        ));
    }
    for gpu in &input.assessment.runtime.gpus {
        external_observations.push(format!(
            "gpu_{}_vram_avail_mib={:?},temp_c={:?}",
            gpu.index,
            gpu.available_vram_bytes.value.map(|b| b / (1024 * 1024)),
            gpu.temperature_c.value
        ));
    }

    FinalExecutionPolicy {
        disposition,
        effective_input_context_budget,
        max_output_tokens,
        safety_margin_tokens,
        request_deadline: prelim.max_request_timeout,
        allowed_concurrency: prelim.max_concurrency,
        pressure_level: prelim.pressure_level,
        estimation_method: input.context_cost.estimation_method.clone(),
        enforced_limits,
        external_observations,
        warnings,
        reasons,
    }
}

fn profile_weight(p: ResourceProfile) -> u8 {
    match p {
        ResourceProfile::Simple => 0,
        ResourceProfile::Balanced => 1,
        ResourceProfile::Quality => 2,
    }
}

fn max_pressure(a: ResourcePressureLevel, b: ResourcePressureLevel) -> ResourcePressureLevel {
    let rank = |p: ResourcePressureLevel| match p {
        ResourcePressureLevel::Normal => 0,
        ResourcePressureLevel::Unknown => 1,
        ResourcePressureLevel::Elevated => 2,
        ResourcePressureLevel::High => 3,
        ResourcePressureLevel::Critical => 4,
    };
    if rank(b) > rank(a) { b } else { a }
}

fn resolve_upper_u64(
    name: &str,
    default: u64,
    global: Option<u64>,
    repo: Option<u64>,
    hard: u64,
    warnings: &mut Vec<String>,
) -> u64 {
    let g = match global {
        Some(v) if v > hard => {
            warnings.push(format!(
                "global {name} ({v}) clamped to hard safety limit ({hard})"
            ));
            hard
        }
        Some(v) => v,
        None => default.min(hard),
    };
    match repo {
        Some(v) if v > g => {
            warnings.push(format!(
                "repo {name} ({v}) ignored; cannot weaken limit ({g})"
            ));
            g
        }
        Some(v) => v,
        None => g,
    }
}

fn resolve_upper_usize(
    name: &str,
    default: usize,
    global: Option<usize>,
    repo: Option<usize>,
    hard: usize,
    warnings: &mut Vec<String>,
) -> usize {
    let g = match global {
        Some(v) if v > hard => {
            warnings.push(format!(
                "global {name} ({v}) clamped to hard safety limit ({hard})"
            ));
            hard
        }
        Some(v) => v,
        None => default.min(hard),
    };
    match repo {
        Some(v) if v > g => {
            warnings.push(format!(
                "repo {name} ({v}) ignored; cannot weaken limit ({g})"
            ));
            g
        }
        Some(v) => v,
        None => g,
    }
}

fn resolve_upper_duration(
    name: &str,
    default: Duration,
    global: Option<Duration>,
    repo: Option<Duration>,
    hard: Duration,
    warnings: &mut Vec<String>,
) -> Duration {
    let g = match global {
        Some(v) if v > hard => {
            warnings.push(format!(
                "global {name} ({}s) clamped to hard safety limit ({}s)",
                v.as_secs(),
                hard.as_secs()
            ));
            hard
        }
        Some(v) => v,
        None => default.min(hard),
    };
    match repo {
        Some(v) if v > g => {
            warnings.push(format!(
                "repo {name} ({}s) ignored; cannot weaken limit ({}s)",
                v.as_secs(),
                g.as_secs()
            ));
            g
        }
        Some(v) => v,
        None => g,
    }
}
