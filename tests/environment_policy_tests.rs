//! Deterministic mock-probe and mock-provider tests for M5.2 Environment Assessment & Policy Manager.
//!
//! No test depends on an actual GPU, NVIDIA driver, or running Ollama instance.

use commit::context::ContextCost;
use commit::environment::{
    AccelerationBackend, CommandOutput, EnvironmentAssessment, ObservationStatus, Observed,
    ProbeError, ResourceMonitor, SystemProbe, TelemetryReliability, collect_ollama_environment,
    discover_hardware, parse_nvidia_smi_hardware, parse_nvidia_smi_runtime, parse_proc_cpuinfo,
    parse_proc_meminfo, sanitize_text,
};
use commit::policy::{
    AnalysisEffort, EffectivePolicyInputs, ExecutionDisposition, FinalPolicyInput,
    HardSafetyLimits, ModelExecutionRequirements, PolicyPreferences, ResourcePressureLevel,
    ResourceProfile, evaluate_final_policy, evaluate_preliminary_policy,
};
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderErrorKind, ProviderEvent,
    ProviderHealth, ProviderModel, ProviderModelInfo, ProviderRequest, ProviderResponse,
};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

fn fixed_time(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

#[derive(Clone)]
struct MockProbe {
    os: String,
    arch: String,
    logical_cpus: Option<usize>,
    now: SystemTime,
    files: BTreeMap<String, Result<String, ProbeError>>,
    commands: BTreeMap<String, Result<CommandOutput, ProbeError>>,
}

impl MockProbe {
    fn linux_default(now: SystemTime) -> Self {
        let mut files = BTreeMap::new();
        files.insert(
            "/proc/cpuinfo".to_string(),
            Ok(concat!(
                "vendor_id\t: GenuineIntel\n",
                "model name\t: Test CPU 1234\n",
                "physical id\t: 0\n",
                "core id\t: 0\n\n",
                "vendor_id\t: GenuineIntel\n",
                "model name\t: Test CPU 1234\n",
                "physical id\t: 0\n",
                "core id\t: 1\n\n",
                "vendor_id\t: GenuineIntel\n",
                "model name\t: Test CPU 1234\n",
                "physical id\t: 0\n",
                "core id\t: 0\n"
            )
            .to_string()),
        );
        files.insert(
            "/proc/meminfo".to_string(),
            Ok("MemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n".to_string()),
        );
        Self {
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            logical_cpus: Some(4),
            now,
            files,
            commands: BTreeMap::new(),
        }
    }
}

impl SystemProbe for MockProbe {
    fn os_name(&self) -> String {
        self.os.clone()
    }
    fn os_arch(&self) -> String {
        self.arch.clone()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        self.logical_cpus
    }
    fn now(&self) -> SystemTime {
        self.now
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        self.files
            .get(path)
            .cloned()
            .unwrap_or(Err(ProbeError::NotFound))
    }
    async fn run_command(
        &self,
        program: &str,
        args: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        let key = format!("{program} {}", args.join(" "));
        self.commands
            .get(&key)
            .cloned()
            .unwrap_or(Err(ProbeError::NotFound))
    }
}

#[derive(Clone)]
struct MockProvider {
    health: Result<ProviderHealth, ProviderErrorKind>,
    models: Vec<ProviderModel>,
    infos: BTreeMap<String, ProviderModelInfo>,
    loaded: Vec<LoadedModel>,
}

impl AiProvider for MockProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }
    async fn health_check(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<ProviderHealth, ProviderError> {
        self.health
            .clone()
            .map_err(|k| ProviderError::simple(k, "mock unavailable"))
    }
    async fn list_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(self.models.clone())
    }
    async fn inspect_model(
        &self,
        model_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        self.infos
            .get(model_id)
            .cloned()
            .ok_or_else(|| ProviderError::simple(ProviderErrorKind::ModelNotFound, "missing"))
    }
    async fn list_loaded_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(self.loaded.clone())
    }
    async fn stream_chat(
        &self,
        _request: &ProviderRequest,
        _cancel: &CancellationToken,
        _on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        Err(ProviderError::simple(
            ProviderErrorKind::ProviderFailure,
            "not used in M5.2 tests",
        ))
    }
}

fn sample_cost(est_tokens: u64) -> ContextCost {
    ContextCost {
        estimated_input_tokens: est_tokens,
        estimated_serialized_bytes: (est_tokens as usize) * 4,
        estimation_method: "approx_chars_ceil_div_4".to_string(),
        effective_input_token_budget: 6000,
        effective_byte_budget: 24_000,
        reserved_output_tokens: 384,
        safety_margin_tokens: 384,
        is_within_token_budget: true,
        is_within_byte_budget: true,
        actual_provider_input_tokens: None,
        actual_provider_output_tokens: None,
    }
}

#[tokio::test]
async fn test_01_and_02_cpu_memory_discovery_and_missing_gpu() {
    let now = fixed_time(1_000);
    let probe = MockProbe::linux_default(now);
    let cpu = parse_proc_cpuinfo(&probe.read_text("/proc/cpuinfo").unwrap());
    assert_eq!(cpu.vendor.as_deref(), Some("GenuineIntel"));
    assert_eq!(cpu.model.as_deref(), Some("Test CPU 1234"));
    assert_eq!(cpu.physical_cores, Some(2));

    let mem = parse_proc_meminfo(&probe.read_text("/proc/meminfo").unwrap());
    assert_eq!(mem.total_bytes, Some(16_384_000 * 1024));
    assert_eq!(mem.available_bytes, Some(8_192_000 * 1024));
    assert_ne!(mem.total_bytes, mem.available_bytes);

    let hw = discover_hardware(&probe, Duration::from_secs(1)).await;
    assert_eq!(hw.os_name, "linux");
    assert_eq!(hw.logical_cpu_cores.value, Some(4));
    assert_eq!(hw.physical_cpu_cores.value, Some(2));
    assert!(hw.gpus.is_empty());
    assert_eq!(hw.acceleration_backends, vec![AccelerationBackend::CpuOnly]);
}

#[test]
fn test_03_04_05_nvidia_multi_gpu_and_missing_temperature() {
    let now = fixed_time(2_000);
    let hw_csv = "0, NVIDIA RTX 2050, 4096\n1, NVIDIA RTX 4090, 24576\n";
    let hw_gpus = parse_nvidia_smi_hardware(hw_csv, now);
    assert_eq!(hw_gpus.len(), 2);
    assert_eq!(hw_gpus[0].model, "NVIDIA RTX 2050");
    assert_eq!(hw_gpus[0].total_vram_bytes.value, Some(4096 * 1024 * 1024));
    assert_eq!(hw_gpus[1].index, 1);
    assert_eq!(hw_gpus[1].total_vram_bytes.value, Some(24576 * 1024 * 1024));

    // GPU 0 has temp 62; GPU 1 has [N/A] temp -> must be None, NOT 0.0.
    let rt_csv = "0, 15, 3200, 896, 62\n1, 5, 22000, 2576, [N/A]\n";
    let rt_gpus = parse_nvidia_smi_runtime(rt_csv, now);
    assert_eq!(rt_gpus.len(), 2);
    assert_eq!(rt_gpus[0].temperature_c.value, Some(62.0));
    assert_eq!(rt_gpus[1].temperature_c.value, None);
    assert_eq!(
        rt_gpus[1].temperature_c.status,
        ObservationStatus::Unavailable
    );
    assert_eq!(
        rt_gpus[0].available_vram_bytes.value,
        Some(3200 * 1024 * 1024)
    );
}

#[tokio::test]
async fn test_06_07_08_missing_nvidia_timeout_and_stale_detection() {
    let now = fixed_time(3_000);
    let mut probe = MockProbe::linux_default(now);
    probe.commands.insert(
        "nvidia-smi --query-gpu=index,name,memory.total --format=csv,noheader,nounits".to_string(),
        Err(ProbeError::Timeout),
    );
    let hw = discover_hardware(&probe, Duration::from_secs(1)).await;
    assert!(hw.gpus.is_empty());
    assert!(hw.telemetry_notes.iter().any(|n| n.contains("timed out")));

    // Missing nvidia-smi handled gracefully via ResourceMonitor.
    let monitor = ResourceMonitor::new(MockProbe::linux_default(now))
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(10));
    let assessment: EnvironmentAssessment = monitor
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;
    assert!(!monitor.is_stale(&assessment.runtime));

    let later_monitor = ResourceMonitor::new(MockProbe::linux_default(fixed_time(3_060)))
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(10));
    assert!(later_monitor.is_stale(&assessment.runtime));
}

#[tokio::test]
async fn test_09_10_11_12_ollama_env_integration_and_context_distinction() {
    let cancel = CancellationToken::new();

    // 9. Ollama unavailable
    let down = MockProvider {
        health: Err(ProviderErrorKind::ConnectionFailed),
        models: Vec::new(),
        infos: BTreeMap::new(),
        loaded: Vec::new(),
    };
    let env_down = collect_ollama_environment(&down, &cancel).await;
    assert!(!env_down.available);
    assert!(env_down.installed_models.is_empty());
    assert!(env_down.loaded_models.is_empty());

    // 10. No installed models
    let empty = MockProvider {
        health: Ok(ProviderHealth {
            available: true,
            version: Some("0.40.16".to_string()),
        }),
        models: Vec::new(),
        infos: BTreeMap::new(),
        loaded: Vec::new(),
    };
    let env_empty = collect_ollama_environment(&empty, &cancel).await;
    assert!(env_empty.available);
    assert!(env_empty.installed_models.is_empty());

    // 11 & 12. Installed vs loaded, architecture vs configured vs runtime context.
    let mut infos = BTreeMap::new();
    infos.insert(
        "qwen3.5:2b".to_string(),
        ProviderModelInfo {
            name: "qwen3.5:2b".to_string(),
            digest: Some("sha256:aaa".to_string()),
            parameter_size: Some("2B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen35".to_string()),
            families: vec!["qwen35".to_string()],
            format: Some("gguf".to_string()),
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_completion: Some(true),
                supports_thinking: Some(true),
                ..Default::default()
            },
            thinking_controls: None,
            architecture_context_length: Some(262_144),
            configured_context_length: Some(8_192),
        },
    );
    let full = MockProvider {
        health: Ok(ProviderHealth {
            available: true,
            version: Some("0.40.16".to_string()),
        }),
        models: vec![
            ProviderModel {
                name: "qwen3.5:2b".to_string(),
                model: Some("qwen3.5:2b".to_string()),
                digest: Some("sha256:aaa".to_string()),
                size_bytes: Some(1_500_000_000),
                modified_at: None,
                parameter_size: Some("2B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen35".to_string()),
                families: vec!["qwen35".to_string()],
                format: Some("gguf".to_string()),
            },
            ProviderModel {
                name: "qwen2.5-coder:3b".to_string(),
                model: Some("qwen2.5-coder:3b".to_string()),
                digest: Some("sha256:bbb".to_string()),
                size_bytes: Some(1_900_000_000),
                modified_at: None,
                parameter_size: Some("3B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen2".to_string()),
                families: vec!["qwen2".to_string()],
                format: Some("gguf".to_string()),
            },
        ],
        infos,
        loaded: vec![LoadedModel {
            name: "qwen3.5:2b".to_string(),
            digest: Some("sha256:aaa".to_string()),
            size_bytes: Some(1_800_000_000),
            size_vram_bytes: Some(1_600_000_000),
            runtime_context_length: Some(4_096),
            expires_at: None,
            parameter_size: Some("2B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen35".to_string()),
        }],
    };
    let env_full = collect_ollama_environment(&full, &cancel).await;
    assert_eq!(env_full.installed_models.len(), 2);
    assert_eq!(env_full.loaded_models.len(), 1);
    assert_eq!(
        env_full.installed_models[0].architecture_context_length,
        Some(262_144)
    );
    assert_eq!(
        env_full.installed_models[0].configured_context_length,
        Some(8_192)
    );
    assert_eq!(
        env_full.loaded_models[0].runtime_context_length,
        Some(4_096)
    );
}

#[tokio::test]
async fn test_13_14_15_profiles_preliminary_and_final_policy() {
    let now = fixed_time(4_000);
    let monitor = ResourceMonitor::new(MockProbe::linux_default(now));
    let assessment = monitor
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;

    let simple = evaluate_preliminary_policy(
        &EffectivePolicyInputs {
            global_prefs: PolicyPreferences {
                profile: Some(ResourceProfile::Simple),
                ..Default::default()
            },
            ..Default::default()
        },
        &assessment,
        now,
    );
    let balanced = evaluate_preliminary_policy(&EffectivePolicyInputs::default(), &assessment, now);
    let quality = evaluate_preliminary_policy(
        &EffectivePolicyInputs {
            global_prefs: PolicyPreferences {
                profile: Some(ResourceProfile::Quality),
                ..Default::default()
            },
            ..Default::default()
        },
        &assessment,
        now,
    );

    assert_eq!(balanced.profile, ResourceProfile::Balanced);
    assert_eq!(simple.analysis_effort, AnalysisEffort::Minimal);
    assert_eq!(balanced.analysis_effort, AnalysisEffort::Standard);
    assert_eq!(quality.analysis_effort, AnalysisEffort::Thorough);
    assert!(simple.max_estimated_input_tokens < balanced.max_estimated_input_tokens);
    assert!(balanced.max_estimated_input_tokens < quality.max_estimated_input_tokens);

    // Converts cleanly to M4.4 PreliminaryBudget without circular dependency.
    let budget = balanced.to_preliminary_budget();
    assert_eq!(
        budget.max_estimated_input_tokens,
        balanced.max_estimated_input_tokens
    );

    // Final execution policy Allow vs Reduce.
    let model_req = ModelExecutionRequirements {
        model_id: "qwen3.5:2b".to_string(),
        architecture_context_length: Some(262_144),
        configured_context_length: Some(8_192),
        runtime_context_length: Some(4_096),
        weight_size_bytes: Some(1_500_000_000),
        supports_streaming: true,
    };
    let inputs = EffectivePolicyInputs::default();
    let allow_pol = evaluate_final_policy(&FinalPolicyInput {
        model_requirements: &model_req,
        context_cost: &sample_cost(1_000),
        assessment: &assessment,
        inputs: &inputs,
        now,
    });
    assert_eq!(allow_pol.disposition, ExecutionDisposition::Allow);
    // Uses runtime_context_length (4096) minus output (384) minus safety margin (384) = 3328.
    assert_eq!(allow_pol.effective_input_context_budget, 3_328);
    assert!(!allow_pol.enforced_limits.is_empty());
    assert!(!allow_pol.external_observations.is_empty());

    let reduce_pol = evaluate_final_policy(&FinalPolicyInput {
        model_requirements: &model_req,
        context_cost: &sample_cost(3_800),
        assessment: &assessment,
        inputs: &inputs,
        now,
    });
    assert_eq!(reduce_pol.disposition, ExecutionDisposition::Reduce);
}

#[tokio::test]
async fn test_16_17_unknown_resources_and_pressure_adjustments() {
    let now = fixed_time(5_000);
    // 16. Unsupported OS with unknown RAM/GPU telemetry -> conservative cap, NOT unlimited.
    let mut unknown_probe = MockProbe::linux_default(now);
    unknown_probe.os = "freebsd".to_string();
    unknown_probe.files.clear();
    let unknown_assess = ResourceMonitor::new(unknown_probe)
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;
    assert_eq!(
        unknown_assess.capability.telemetry_reliability,
        TelemetryReliability::Unavailable
    );
    let unknown_pol = evaluate_preliminary_policy(
        &EffectivePolicyInputs {
            global_prefs: PolicyPreferences {
                profile: Some(ResourceProfile::Quality),
                ..Default::default()
            },
            ..Default::default()
        },
        &unknown_assess,
        now,
    );
    assert_eq!(unknown_pol.pressure_level, ResourcePressureLevel::Unknown);
    assert!(unknown_pol.reduce_advanced_analysis);
    assert!(unknown_pol.max_estimated_input_tokens <= 4_096);

    // 17. Critical thermal condition triggers Reject in final policy.
    let mut hot_probe = MockProbe::linux_default(now);
    hot_probe.commands.insert(
        "nvidia-smi --query-gpu=index,name,memory.total --format=csv,noheader,nounits".to_string(),
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: "0, NVIDIA RTX 2050, 4096\n".to_string(),
            stderr: String::new(),
        }),
    );
    hot_probe.commands.insert(
        "nvidia-smi --query-gpu=index,utilization.gpu,memory.free,memory.used,temperature.gpu --format=csv,noheader,nounits".to_string(),
        Ok(CommandOutput {
            status_code: Some(0),
            stdout: "0, 95, 200, 3896, 92\n".to_string(),
            stderr: String::new(),
        }),
    );
    let hot_assess = ResourceMonitor::new(hot_probe)
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;
    let model_req = ModelExecutionRequirements {
        model_id: "m".to_string(),
        architecture_context_length: Some(8192),
        configured_context_length: None,
        runtime_context_length: None,
        weight_size_bytes: None,
        supports_streaming: true,
    };
    let inputs = EffectivePolicyInputs::default();
    let reject_pol = evaluate_final_policy(&FinalPolicyInput {
        model_requirements: &model_req,
        context_cost: &sample_cost(100),
        assessment: &hot_assess,
        inputs: &inputs,
        now,
    });
    assert_eq!(reject_pol.pressure_level, ResourcePressureLevel::Critical);
    assert_eq!(reject_pol.disposition, ExecutionDisposition::Reject);
}

#[tokio::test]
async fn test_18_and_19_precedence_and_hard_safety_limits() {
    let now = fixed_time(6_000);
    let assessment = ResourceMonitor::new(MockProbe::linux_default(now))
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;

    let inputs = EffectivePolicyInputs {
        hard_limits: HardSafetyLimits {
            max_input_tokens: 4_096,
            max_output_tokens: 512,
            max_concurrency: 1,
            allow_remote_endpoint: false,
            require_secret_scan: true,
            ..Default::default()
        },
        global_prefs: PolicyPreferences {
            profile: Some(ResourceProfile::Balanced),
            max_input_tokens: Some(12_000), // exceeds hard limit -> clamped to 4096
            max_concurrency: Some(4),       // exceeds hard limit -> clamped to 1
            allow_remote_endpoint: Some(false),
            require_secret_scan: Some(true),
            ..Default::default()
        },
        repo_prefs: PolicyPreferences {
            profile: Some(ResourceProfile::Quality), // heavier than global -> ignored
            max_input_tokens: Some(8_000),           // weaker than global -> ignored
            allow_remote_endpoint: Some(true),       // cannot enable remote -> ignored
            require_secret_scan: Some(false),        // cannot disable scan -> ignored
            max_request_timeout: Some(Duration::from_secs(30)), // tighter -> honored!
            ..Default::default()
        },
    };

    let pol = evaluate_preliminary_policy(&inputs, &assessment, now);
    assert_eq!(pol.profile, ResourceProfile::Balanced);
    assert_eq!(pol.max_estimated_input_tokens, 4_096);
    assert_eq!(pol.max_concurrency, 1);
    assert!(!pol.allow_remote_endpoint);
    assert!(pol.require_secret_scan);
    assert_eq!(pol.max_request_timeout, Duration::from_secs(30));
    assert!(!pol.warnings.is_empty());
}

#[test]
fn test_20_privacy_sanitization() {
    let raw = "failed reading /home/alice/secret/repo with Authorization: Bearer sk-12345";
    let clean = sanitize_text(raw);
    assert!(!clean.contains("alice"));
    assert!(!clean.contains("sk-12345"));
    assert!(clean.contains("/home/<redacted>"));
    assert!(clean.contains("[redacted-auth]"));

    let mac = "error at /Users/bob/project";
    assert!(!sanitize_text(mac).contains("bob"));

    let win = r"error at C:\Users\carol\docs";
    assert!(!sanitize_text(win).contains("carol"));
}

#[tokio::test]
async fn test_21_and_22_unsupported_hardware_and_determinism() {
    let now = fixed_time(7_000);
    let mut probe = MockProbe::linux_default(now);
    probe.os = "solaris".to_string();
    probe.files.clear();
    let monitor = ResourceMonitor::new(probe);
    let a1 = monitor
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;
    let a2 = monitor
        .assess_environment::<MockProvider>(None, &CancellationToken::new())
        .await;
    assert_eq!(a1, a2);
    assert!(a1.privacy_sanitized);
    assert_eq!(
        a1.runtime.available_system_ram_bytes.status,
        ObservationStatus::Unsupported
    );

    let inputs = EffectivePolicyInputs::default();
    let p1 = evaluate_preliminary_policy(&inputs, &a1, now);
    let p2 = evaluate_preliminary_policy(&inputs, &a2, now);
    assert_eq!(p1, p2);

    // Ensure Observed<T> helper never treats None as available.
    let missing: Observed<u64> = Observed::unavailable(ObservationStatus::Unavailable, None, None);
    assert!(!missing.is_available());
    assert!(missing.is_stale(now, Duration::from_secs(10)));
}

#[path = "common/mod.rs"]
mod common;

#[test]
fn resident_model_vram_accounting_separates_self_from_external_contention() {
    use commit::policy::{
        assess_resource_pressure_for_model, evaluate_preliminary_policy_for_model,
    };

    let now = common::fixed_time();
    let hard = HardSafetyLimits::default();

    // Target model 7B occupies 2744 MiB on 4096 MiB GPU, leaving 400 MiB free.
    let resident_ok = common::make_gpu_assessment(
        Some(400),
        Some(2744),
        vec![common::make_loaded_model("qwen2.5-coder:7b", 2744)],
        Some(65.0),
    );
    let (lvl_naive, _, _) =
        assess_resource_pressure_for_model(&resident_ok, &hard, 88.0, None, now);
    assert_eq!(lvl_naive, ResourcePressureLevel::Elevated);

    let (lvl_aware, _, reasons_aware) = assess_resource_pressure_for_model(
        &resident_ok,
        &hard,
        88.0,
        Some("qwen2.5-coder:7b"),
        now,
    );
    assert_eq!(lvl_aware, ResourcePressureLevel::Normal);
    assert!(reasons_aware.iter().any(|r| r.contains("resident VRAM")));

    let pol_aware = evaluate_preliminary_policy_for_model(
        &EffectivePolicyInputs::default(),
        &resident_ok,
        Some("qwen2.5-coder:7b"),
        now,
    );
    assert_eq!(pol_aware.max_serialized_bytes, 24_576);

    // External GPU process holds 3,700 MiB -> Elevated.
    let external_pressure = common::make_gpu_assessment(
        Some(300),
        Some(3800),
        vec![common::make_loaded_model("qwen2.5-coder:3b", 100)],
        Some(65.0),
    );
    let (lvl_ext, warn_ext, _) = assess_resource_pressure_for_model(
        &external_pressure,
        &hard,
        88.0,
        Some("qwen2.5-coder:3b"),
        now,
    );
    assert_eq!(lvl_ext, ResourcePressureLevel::Elevated);
    assert!(warn_ext.iter().any(|w| w.contains("external VRAM")));

    // Free VRAM genuinely exhausted (< 128 MiB critical KV floor) -> Critical.
    let exhausted = common::make_gpu_assessment(
        Some(100),
        Some(3996),
        vec![common::make_loaded_model("qwen2.5-coder:7b", 3996)],
        Some(65.0),
    );
    let (lvl_crit, _, reasons_crit) =
        assess_resource_pressure_for_model(&exhausted, &hard, 88.0, Some("qwen2.5-coder:7b"), now);
    assert_eq!(lvl_crit, ResourcePressureLevel::Critical);
    assert!(
        reasons_crit
            .iter()
            .any(|r| r.contains("critical KV-cache headroom"))
    );

    // Unknown GPU telemetry stays conservative without crashing.
    let unknown_gpu = common::make_gpu_assessment(None, None, Vec::new(), None);
    let (lvl_unk, _, _) = assess_resource_pressure_for_model(
        &unknown_gpu,
        &hard,
        88.0,
        Some("qwen2.5-coder:7b"),
        now,
    );
    assert_eq!(lvl_unk, ResourcePressureLevel::Normal);
}

#[tokio::test]
async fn missing_cpu_sensor_reports_unavailable_and_warns_conservatively() {
    let probe = common::DynamicThermalProbe::new(BTreeMap::new(), true);
    let monitor = ResourceMonitor::new(probe.clone());
    let cancel = CancellationToken::new();
    let assessment = monitor
        .assess_environment::<MockProvider>(None, &cancel)
        .await;
    assert_eq!(assessment.runtime.cpu_temperature_c.value, None);
    assert_eq!(
        assessment.runtime.cpu_temperature_c.status,
        ObservationStatus::Unavailable
    );

    let inputs = EffectivePolicyInputs::default();
    let (_lvl, warnings, _reasons) = commit::policy::assess_resource_pressure(
        &assessment,
        &inputs.hard_limits,
        inputs.hard_limits.gpu_temp_stop_c,
        common::fixed_time(),
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("CPU temperature sensor unavailable")),
        "expected missing CPU temp warning, got {warnings:?}"
    );
    let rt = commit::environment::sample_runtime_resources(
        &probe,
        Duration::from_secs(1),
        Vec::new(),
        ObservationStatus::Available,
    )
    .await;
    assert_eq!(rt.cpu_temperature_c.value, None);
}
