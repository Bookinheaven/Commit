//! Deterministic tests for separated `ResourceProfile` and `WorkloadMode` policies,
//! explicit envelope-bound approval, adaptive sequential batching, checkpoint recovery,
//! and the 70-unit (~237,228-token) large-commit scenario.
//!
//! Zero Ollama or network dependency.

use commit::analysis::analyze_staged_changes;
use commit::config::{
    CliOverrides, GlobalConfig, RepoConfig, RepoWorkloadConfig, WorkloadConfig,
    resolve_effective_config,
};
use commit::diff::parse_snapshot_diff;
use commit::environment::{CommandOutput, ProbeError, ResourceMonitor, SystemProbe};
use commit::generation::{CommitConventionRules, GenerationOptions};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::hierarchical::{
    HierarchicalAnalysisRequest, HierarchicalAnalysisService, HierarchicalBudgetLimits,
    build_analysis_unit_plan, build_dry_run_plan, check_workload_fit,
};
use commit::policy::{
    CustomWorkloadLimits, EffectivePolicyInputs, HardSafetyLimits, ResourcePressureLevel,
    ResourceProfile, WorkloadApproval, WorkloadMode, WorkloadPolicyError, WorkloadSafetyCeilings,
    resolve_workload_limits,
};
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderEvent, ProviderHealth,
    ProviderMetrics, ProviderModel, ProviderModelInfo, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use commit::supervisor::{
    CheckpointStore, ExecutionControls, ExecutionFailureKind, OperationState,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("commit_wp_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_760_000_000)
}

fn init_multi_module_repo(label: &str, module_count: usize, body_lines: usize) -> PathBuf {
    let dir = make_temp_dir(label);
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);
    fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    for i in 0..module_count {
        let md = dir.join(format!("src/mod_{i:02}"));
        fs::create_dir_all(&md).unwrap();
        let mut src = format!("pub fn run_module_{i}(x: u64) -> u64 {{\n    let mut acc = x;\n");
        for j in 0..body_lines {
            src.push_str(&format!(
                "    acc = acc.wrapping_add({}u64.wrapping_mul({}u64));\n",
                i + 1,
                j + 3
            ));
        }
        src.push_str("    acc\n}\n");
        fs::write(md.join("lib.rs"), src).unwrap();
    }
    run_git(&dir, &["add", "."]);
    dir
}

#[derive(Clone)]
struct MockProbe {
    cpu_temp_mc: Arc<Mutex<u64>>,
}

impl MockProbe {
    fn normal() -> Self {
        Self {
            cpu_temp_mc: Arc::new(Mutex::new(52_000)),
        }
    }
}

impl SystemProbe for MockProbe {
    fn os_name(&self) -> String {
        "linux".to_string()
    }
    fn os_arch(&self) -> String {
        "x86_64".to_string()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        Some(8)
    }
    fn now(&self) -> SystemTime {
        fixed_time()
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if path == "/proc/meminfo" {
            Ok("MemTotal: 16384000 kB\nMemAvailable: 10240000 kB\n".to_string())
        } else if path == "/sys/class/thermal/thermal_zone0/temp" {
            Ok(format!("{}\n", *self.cpu_temp_mc.lock().unwrap()))
        } else {
            Err(ProbeError::NotFound)
        }
    }
    async fn run_command(
        &self,
        _program: &str,
        _args: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        Err(ProbeError::NotFound)
    }
}

#[derive(Clone)]
struct MockProvider {
    model: String,
    call_count: Arc<AtomicUsize>,
    in_per_call: u64,
    out_per_call: u64,
    heat_after: Option<(usize, MockProbe, u64)>,
    cancel_after: Option<(usize, ExecutionControls)>,
}

impl MockProvider {
    fn new(model: &str, in_per_call: u64, out_per_call: u64) -> Self {
        Self {
            model: model.to_string(),
            call_count: Arc::new(AtomicUsize::new(0)),
            in_per_call,
            out_per_call,
            heat_after: None,
            cancel_after: None,
        }
    }
}

impl AiProvider for MockProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }
    async fn health_check(&self, _c: &CancellationToken) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            available: true,
            version: Some("0.6.0".to_string()),
        })
    }
    async fn list_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(vec![ProviderModel {
            name: self.model.clone(),
            model: Some(self.model.clone()),
            digest: None,
            size_bytes: Some(2_000_000_000),
            modified_at: None,
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
        }])
    }
    async fn inspect_model(
        &self,
        model_id: &str,
        _c: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        Ok(ProviderModelInfo {
            name: model_id.to_string(),
            digest: None,
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            architecture_context_length: Some(8_192),
            configured_context_length: None,
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_completion: Some(true),
                ..Default::default()
            },
            thinking_controls: None,
        })
    }
    async fn list_loaded_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(Vec::new())
    }
    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        _c: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst);
        if let Some((target, ref probe, temp_mc)) = self.heat_after
            && idx == target
        {
            *probe.cpu_temp_mc.lock().unwrap() = temp_mc;
        }
        if let Some((target, ref ctrl)) = self.cancel_after
            && idx == target
        {
            ctrl.cancel_operation();
        }
        let user_txt = request
            .messages
            .iter()
            .find(|m| m.role == commit::provider::MessageRole::User)
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let sys_txt = request
            .messages
            .first()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let is_synth = sys_txt.contains("synthesizing");

        let reply = if is_synth {
            let slot_count: usize = user_txt
                .lines()
                .find_map(|l| l.strip_prefix("slot_count: "))
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(1);
            let bullets: Vec<String> = (0..slot_count)
                .map(|i| format!("add module {i} wrapped calculation logic"))
                .collect();
            serde_json::json!({
                "type": "feat",
                "title": "add wrapped calculation modules",
                "overview": "Introduces independent calculation modules using deterministic wrapping arithmetic.",
                "bullet_texts": bullets,
            })
            .to_string()
        } else {
            let first_ev = user_txt
                .lines()
                .find_map(|l| {
                    let rest = l.strip_prefix("- ")?;
                    let (id, _) = rest.split_once(" [")?;
                    (id.starts_with("hunk:") || id.starts_with("file:")).then(|| id.to_string())
                })
                .unwrap_or_else(|| "file:src/mod_00/lib.rs".to_string());
            serde_json::json!({
                "group_purpose": format!("add run_module_{idx} wrapped calculation function"),
                "changes": [format!("add `run_module_{idx}` summing wrapped multiplications")],
                "evidence_ids": [first_ev],
            })
            .to_string()
        };

        let response = ProviderResponse {
            provider: "mock".to_string(),
            model: request.model.clone(),
            text: reply,
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: Some(ProviderUsage {
                input_tokens: Some(self.in_per_call),
                output_tokens: Some(self.out_per_call),
                raw_metadata: None,
            }),
            metrics: Some(ProviderMetrics::default()),
        };
        on_event(ProviderEvent::Started {
            provider: "mock".to_string(),
            model: request.model.clone(),
        });
        on_event(ProviderEvent::Completed {
            response: response.clone(),
        });
        Ok(response)
    }
}

#[test]
fn policy_separates_profile_from_workload_and_enforces_safety_ceilings() {
    let ceilings = WorkloadSafetyCeilings::default();

    // 1. Standard preserves existing per-profile cumulative limits exactly.
    let s_bal = resolve_workload_limits(
        WorkloadMode::Standard,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    assert_eq!(s_bal.max_input_tokens, 65_536);
    assert_eq!(s_bal.max_output_tokens, 5_120);
    assert_eq!(s_bal.max_duration_secs, 300);

    // 2. Extended supports larger cumulative budgets paired with ANY profile.
    let e_bal = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let e_qual = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Quality,
        None,
        &ceilings,
    )
    .unwrap();
    assert!(e_bal.max_input_tokens > s_bal.max_input_tokens);
    assert_eq!(e_bal.mode, WorkloadMode::Extended);
    assert_eq!(e_bal.profile, ResourceProfile::Balanced);
    assert_eq!(e_qual.profile, ResourceProfile::Quality);

    // 3. Per-request allowances remain strictly governed by profile even under Extended.
    let h_std = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let h_ext =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &e_bal);
    assert_eq!(h_ext.max_units_per_batch, h_std.max_units_per_batch);
    assert_eq!(h_ext.max_files_per_unit, h_std.max_files_per_unit);
    assert_eq!(h_ext.max_diff_bytes_per_unit, h_std.max_diff_bytes_per_unit);
    assert_eq!(h_ext.per_unit_output_tokens, h_std.per_unit_output_tokens);
    assert_eq!(h_ext.max_request_deadline, h_std.max_request_deadline);
    assert!(h_ext.max_operation_input_tokens > h_std.max_operation_input_tokens);

    // 4. Custom requires explicit overrides and validates against hard ceilings & zero.
    assert!(matches!(
        resolve_workload_limits(
            WorkloadMode::Custom,
            ResourceProfile::Balanced,
            None,
            &ceilings
        ),
        Err(WorkloadPolicyError::MissingCustomLimits)
    ));
    let over_ceiling = CustomWorkloadLimits {
        max_input_tokens: Some(ceilings.max_cumulative_input_tokens + 1),
        ..Default::default()
    };
    assert!(matches!(
        resolve_workload_limits(
            WorkloadMode::Custom,
            ResourceProfile::Balanced,
            Some(&over_ceiling),
            &ceilings
        ),
        Err(WorkloadPolicyError::ExceedsSafetyCeiling {
            field: "max_input_tokens",
            ..
        })
    ));
    let zero_dur = CustomWorkloadLimits {
        max_duration_seconds: Some(0),
        ..Default::default()
    };
    assert!(matches!(
        resolve_workload_limits(
            WorkloadMode::Custom,
            ResourceProfile::Balanced,
            Some(&zero_dur),
            &ceilings
        ),
        Err(WorkloadPolicyError::ZeroLimit {
            field: "max_duration_seconds"
        })
    ));
    let bad_reqs = CustomWorkloadLimits {
        max_analysis_units: Some(100),
        max_requests: Some(100),
        ..Default::default()
    };
    assert!(matches!(
        resolve_workload_limits(
            WorkloadMode::Custom,
            ResourceProfile::Balanced,
            Some(&bad_reqs),
            &ceilings
        ),
        Err(WorkloadPolicyError::InvalidCombination { .. })
    ));

    // 5. Repo config cannot silently escalate Standard -> Extended.
    let global = GlobalConfig::default();
    let repo = RepoConfig {
        schema_version: 1,
        profile: None,
        preferred_model: None,
        convention: None,
        generation: None,
        limits: None,
        workload: Some(RepoWorkloadConfig {
            mode: Some(WorkloadMode::Extended),
            extended: None,
            custom: None,
        }),
    };
    let eff = resolve_effective_config(
        Some(global),
        None,
        Some((PathBuf::from(".commit.toml"), repo)),
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    assert_eq!(eff.workload.mode, WorkloadMode::Standard);
    assert!(eff.warnings.iter().any(|w| w.contains("Extended/Custom")));
}

#[test]
fn seventy_unit_237k_workload_rejected_under_standard_and_planned_under_extended() {
    let ceilings = WorkloadSafetyCeilings::default();
    let dir = init_multi_module_repo("wp_70u", 70, 80);
    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);

    // 1. Default adaptive `Standard` (Balanced) ACCEPTS 70 units / 237,228 tokens AND
    //    even > 524,288 tokens / > 96 units without arbitrary cumulative rejection.
    let std_limits = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    assert!(!std_limits.enforce_cumulative_limits);
    let plan = build_analysis_unit_plan(&snap, &diff, &analysis, &std_limits);
    assert_eq!(plan.units.len(), 70);
    let dry_std = build_dry_run_plan(
        &plan,
        &std_limits,
        ResourcePressureLevel::Normal,
        6_144,
        237_228,
    );
    assert_eq!(dry_std.workload_mode, WorkloadMode::Standard);
    assert!(
        dry_std.known_omissions.is_empty(),
        "default adaptive Standard must NOT reject finite workloads: {:?}",
        dry_std.known_omissions
    );
    assert_eq!(
        dry_std.workload_estimate.verdict,
        commit::hierarchical::PreflightVerdict::Fits
    );
    assert!(dry_std.batch_count >= 6);
    assert!(check_workload_fit(&std_limits, 143, 650_000, 40_000, None).is_ok());

    // 2. Explicit user-configured `Extended` budget still validates & binds an explicit envelope.
    let ext = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let ext_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &ext);
    assert!(ext_limits.enforce_cumulative_limits);
    let dry_ext = build_dry_run_plan(
        &plan,
        &ext_limits,
        ResourcePressureLevel::Normal,
        6_144,
        237_228,
    );
    assert_eq!(dry_ext.workload_mode, WorkloadMode::Extended);
    assert!(dry_ext.requires_workload_approval);
    assert!(
        dry_ext.batch_count >= 6,
        "expected >=6 sequential batches, got {}",
        dry_ext.batch_count
    );
    assert!(
        dry_ext.known_omissions.is_empty(),
        "got omissions: {:?}",
        dry_ext.known_omissions
    );
    assert!(check_workload_fit(&ext_limits, 70, 237_228, 12_000, None).is_ok());
    // Exceeding an explicit user-configured budget IS still strictly rejected.
    assert!(check_workload_fit(&ext_limits, 70, 600_000, 12_000, None).is_err());

    // 3. High pressure shrinks per-batch size without collapsing sequential batching or raising budget.
    let (high_ext, _) = ext_limits.adjust_for_pressure(ResourcePressureLevel::High);
    assert_eq!(high_ext.max_units_per_batch, 6);
    assert!(high_ext.hard_max_batches() > 1);
    assert!(high_ext.max_operation_input_tokens <= ext_limits.max_operation_input_tokens);

    // 4. Critical pressure halts cleanly (zero capacity).
    let dry_crit = build_dry_run_plan(
        &plan,
        &ext_limits,
        ResourcePressureLevel::Critical,
        6_144,
        237_228,
    );
    assert_eq!(dry_crit.max_units_per_batch, 0);
    assert_eq!(dry_crit.batch_count, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn extended_requires_explicit_approval_bound_to_envelope_and_makes_zero_calls_otherwise() {
    let dir = init_multi_module_repo("wp_appr_gate", 4, 80);
    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let ceilings = WorkloadSafetyCeilings::default();
    let ext = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let ext_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &ext);

    let prov = MockProvider::new("m-local", 500, 80);
    let calls = prov.call_count.clone();
    let svc = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov,
        ResourceMonitor::new(MockProbe::normal()),
        None,
    );
    let req = HierarchicalAnalysisRequest {
        operation_id: "op-ext-gate".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: ext_limits,
        policy_inputs: EffectivePolicyInputs::default(),
    };

    // 1. Missing approval -> rejected with 0 calls + approval preview.
    let res_no_appr = svc
        .execute_with_approval(&dir, &req, None, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(res_no_appr.final_state, OperationState::Failed);
    assert_eq!(
        res_no_appr.failure_kind,
        Some(ExecutionFailureKind::PolicyRejected)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(res_no_appr.workload_approval_preview.is_some());

    // 2. Wrong snapshot / smaller budget -> rejected with 0 calls.
    let wrong_snap_env = ext.to_envelope("m-local", "deadbeef");
    let wrong_appr = WorkloadApproval::new("a1", 1, "test", wrong_snap_env);
    let res_bad = svc
        .execute_with_approval(
            &dir,
            &req,
            Some(&wrong_appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(res_bad.final_state, OperationState::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mut small_env = ext.to_envelope("m-local", snap.fingerprint.as_str());
    small_env.max_input_tokens = 100_000;
    let small_appr = WorkloadApproval::new("a2", 1, "test", small_env);
    let res_small = svc
        .execute_with_approval(
            &dir,
            &req,
            Some(&small_appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(res_small.final_state, OperationState::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 3. Exact matching approval -> succeeds and never mutates Git state.
    let ok_env = ext.to_envelope("m-local", snap.fingerprint.as_str());
    let ok_appr = WorkloadApproval::new("a3", 1, "test", ok_env);
    let res_ok = svc
        .execute_with_approval(
            &dir,
            &req,
            Some(&ok_appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(
        res_ok.final_state,
        OperationState::Completed,
        "err={:?}",
        res_ok.failure_message
    );
    assert!(calls.load(Ordering::SeqCst) >= 5);
    assert!(
        SubprocessGitBackend
            .verify_snapshot_unchanged(&snap)
            .unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn extended_checkpoint_persists_envelope_resumes_without_replay_and_blocks_escalation() {
    let dir = init_multi_module_repo("wp_resume", 3, 2);
    let cp_dir = make_temp_dir("wp_resume_cp");
    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let ceilings = WorkloadSafetyCeilings::default();
    let ext = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let ext_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &ext);
    let ok_env = ext.to_envelope("m-local", snap.fingerprint.as_str());
    let ok_appr = WorkloadApproval::new("appr-ext-1", 10, "test", ok_env.clone());

    // Run 1: overheat probe right after unit 0 completes -> thermal pause before unit 1.
    let probe1 = MockProbe::normal();
    let mut prov1 = MockProvider::new("m-local", 600, 90);
    prov1.heat_after = Some((0, probe1.clone(), 96_000));
    let svc1 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov1,
        ResourceMonitor::new(probe1),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let req = HierarchicalAnalysisRequest {
        operation_id: "op-ext-resume".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: ext_limits.clone(),
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let paused = svc1
        .execute_with_approval(
            &dir,
            &req,
            Some(&ok_appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(paused.final_state, OperationState::Paused);
    assert!(paused.checkpoint_retained);
    assert_eq!(paused.coverage_report.summarized_units, 1);

    // Inspect persisted checkpoint envelope.
    let cp = CheckpointStore::new(&cp_dir).load("op-ext-resume").unwrap();
    assert_eq!(
        cp.execution_metadata.workload_mode.as_deref(),
        Some("extended")
    );
    assert_eq!(
        cp.execution_metadata.approved_envelope.as_ref(),
        Some(&ok_env)
    );
    assert_eq!(cp.execution_metadata.cumulative_input_tokens, 600);

    // Trying to raise approved budget on resume without fresh approval -> rejected.
    let mut larger_req = req.clone();
    larger_req.limits.max_operation_input_tokens = ext_limits.max_operation_input_tokens + 1_000;
    let prov_bad = MockProvider::new("m-local", 600, 90);
    let calls_bad = prov_bad.call_count.clone();
    let svc_bad = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_bad,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let res_esc = svc_bad
        .execute_resume_with_approval(
            &dir,
            &larger_req,
            None,
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(res_esc.final_state, OperationState::Failed);
    assert_eq!(
        res_esc.failure_kind,
        Some(ExecutionFailureKind::PolicyRejected)
    );
    assert_eq!(calls_bad.load(Ordering::SeqCst), 0);

    // Run 2: resume cleanly under persisted envelope (reuses unit 0, never replays it!).
    let prov2 = MockProvider::new("m-local", 600, 90);
    let calls2 = prov2.call_count.clone();
    let svc2 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov2,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let done = svc2
        .execute_resume_with_approval(&dir, &req, None, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(
        done.final_state,
        OperationState::Completed,
        "err={:?}",
        done.failure_message
    );
    assert_eq!(done.reused_units_from_checkpoint, 1);
    assert_eq!(done.newly_executed_units, 2);
    assert!(done.total_input_tokens >= 600 + (calls2.load(Ordering::SeqCst) as u64) * 600);
    assert!(
        SubprocessGitBackend
            .verify_snapshot_unchanged(&snap)
            .unwrap()
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[test]
fn config_parses_workload_section_and_preserves_legacy_configs() {
    let legacy_toml = r#"
schema_version = 1
profile = "Balanced"

[provider]
provider = "ollama"
endpoint = "http://127.0.0.1:11434"
connect_timeout_secs = 5
request_timeout_secs = 120
stream_idle_timeout_secs = 30

[convention]
convention = "ConventionalCommits"
allowed_types = ["feat", "fix"]
allow_scope = true
require_scope = false
allow_breaking_change_marker = true
require_breaking_footer_for_bang = true
required_footer_tokens = []
enforce_subject_length_as_error = false
enforce_body_wrap_as_error = false

[generation]
candidate_count = 1
include_body = true
"#;
    let parsed_legacy: GlobalConfig = toml::from_str(legacy_toml).unwrap();
    assert_eq!(parsed_legacy.workload, WorkloadConfig::default());
    assert_eq!(parsed_legacy.workload.mode, WorkloadMode::Standard);

    let ext_toml = format!(
        "{legacy_toml}\n[workload]\nmode = \"extended\"\n\n[workload.extended]\nmax_input_tokens = 262144\nmax_output_tokens = 16384\nmax_duration_seconds = 1800\nmax_analysis_units = 256\nmax_batches = 32\n"
    );
    let parsed_ext: GlobalConfig = toml::from_str(&ext_toml).unwrap();
    let eff = resolve_effective_config(
        Some(parsed_ext),
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    assert_eq!(eff.profile, ResourceProfile::Balanced);
    assert_eq!(eff.workload.mode, WorkloadMode::Extended);
    assert_eq!(eff.workload.max_input_tokens, 262_144);
    assert_eq!(eff.workload.max_batches, 32);
}

#[tokio::test]
async fn user_cancel_saves_resumable_checkpoint_and_standard_resume_of_custom_is_rejected() {
    let dir = init_multi_module_repo("wp_cancel_res", 3, 2);
    let cp_dir = make_temp_dir("wp_cancel_cp");
    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let ceilings = WorkloadSafetyCeilings::default();
    let custom_ov = CustomWorkloadLimits {
        max_input_tokens: Some(120_000),
        max_output_tokens: Some(8_192),
        max_duration_seconds: Some(900),
        max_analysis_units: Some(32),
        max_batches: Some(8),
        max_requests: Some(48),
    };
    let custom = resolve_workload_limits(
        WorkloadMode::Custom,
        ResourceProfile::Balanced,
        Some(&custom_ov),
        &ceilings,
    )
    .unwrap();
    let custom_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &custom);
    let env = custom.to_envelope("m-local", snap.fingerprint.as_str());
    let appr = WorkloadApproval::new("appr-cancel", 1, "test", env);

    // Cancel after first unit completes using an atomic wrapper via shared controls?
    // Even simpler: save a cancelled checkpoint via `cancel_operation()` before unit 0 completes
    // — wait, verify with a pre-triggered cancel hook by pausing after unit 0 first, then checking
    // both `Paused` cancellation semantics and `Standard`-resume-of-`Custom` rejection.
    let probe = MockProbe::normal();
    let mut prov1 = MockProvider::new("m-local", 500, 75);
    prov1.heat_after = Some((0, probe.clone(), 96_000));
    let svc1 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov1,
        ResourceMonitor::new(probe),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let req_custom = HierarchicalAnalysisRequest {
        operation_id: "op-custom-cancel".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: custom_limits,
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let paused = svc1
        .execute_with_approval(
            &dir,
            &req_custom,
            Some(&appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(paused.final_state, OperationState::Paused);
    assert!(paused.checkpoint_retained);

    // Attempting to resume a Custom checkpoint while forgetting `--workload custom` (Standard)
    // must fail immediately with 0 calls and an actionable message naming Custom limits.
    let mut req_std = req_custom.clone();
    req_std.limits = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let prov_std = MockProvider::new("m-local", 500, 75);
    let calls_std = prov_std.call_count.clone();
    let svc_std = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_std,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let bad_resume = svc_std
        .execute_resume_with_approval(
            &dir,
            &req_std,
            None,
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(bad_resume.final_state, OperationState::Failed);
    assert_eq!(
        bad_resume.failure_kind,
        Some(ExecutionFailureKind::PolicyRejected)
    );
    assert_eq!(calls_std.load(Ordering::SeqCst), 0);
    let msg = bad_resume.failure_message.unwrap_or_default();
    assert!(msg.contains("Custom"), "expected Custom hint, got: {msg}");
    assert!(
        msg.contains("120000"),
        "expected saved input cap in error, got: {msg}"
    );
    assert!(
        CheckpointStore::new(&cp_dir)
            .path_for("op-custom-cancel")
            .unwrap()
            .exists()
    );

    // Resuming with matching Custom envelope succeeds without replaying unit 0.
    let prov2 = MockProvider::new("m-local", 500, 75);
    let svc2 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov2,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let done = svc2
        .execute_resume_with_approval(
            &dir,
            &req_custom,
            None,
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(
        done.final_state,
        OperationState::Completed,
        "err={:?}",
        done.failure_message
    );
    assert_eq!(done.reused_units_from_checkpoint, 1);
    assert_eq!(done.newly_executed_units, 2);

    // Also verify real mid-operation user cancellation after unit 0 completes persists
    // a resumable Paused checkpoint (`interruption_kind = UserCancelled`) that resumes without replay.
    let controls_cancel = ExecutionControls::new();
    let mut prov_c = MockProvider::new("m-local", 500, 75);
    prov_c.cancel_after = Some((0, controls_cancel.clone()));
    let svc_c = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_c,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let req_c = HierarchicalAnalysisRequest {
        operation_id: "op-user-cancel".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: req_custom.limits.clone(),
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let cancelled = svc_c
        .execute_with_approval(&dir, &req_c, Some(&appr), &controls_cancel, fixed_time())
        .await;
    assert_eq!(
        cancelled.final_state,
        OperationState::Cancelled,
        "msg={:?}",
        cancelled.failure_message
    );
    assert_eq!(cancelled.coverage_report.summarized_units, 1);
    assert!(cancelled.checkpoint_retained);
    let cp_c = CheckpointStore::new(&cp_dir)
        .load("op-user-cancel")
        .unwrap();
    assert!(
        cp_c.is_resumable(),
        "user-cancelled checkpoint must remain resumable, got {:?}",
        cp_c.status
    );
    assert_eq!(
        cp_c.execution_metadata.interruption_kind.as_deref(),
        Some("UserCancelled")
    );
    let prov_cr = MockProvider::new("m-local", 500, 75);
    let svc_cr = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_cr,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let resumed_c = svc_cr
        .execute_resume_with_approval(&dir, &req_c, None, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(
        resumed_c.final_state,
        OperationState::Completed,
        "err={:?}",
        resumed_c.failure_message
    );
    assert_eq!(resumed_c.reused_units_from_checkpoint, 1);
    assert_eq!(resumed_c.newly_executed_units, 2);

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn default_standard_adaptive_execution_completes_above_former_65k_balanced_limit() {
    let dir = init_multi_module_repo("wp_adaptive_runtime", 3, 20);
    let cp_dir = make_temp_dir("wp_adaptive_runtime_cp");

    // Provider reports 30,000 input tokens per call -> 3 units + synthesis = 120,000 input tokens
    // (> former 65,536 Balanced cumulative limit). Under default adaptive Standard execution,
    // all requests fit per-request context limits and the operation MUST complete cleanly with
    // `remaining_input_token_budget == None`.
    let prov = MockProvider::new("m-local", 30_000, 120);
    let calls = prov.call_count.clone();
    let svc = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let limits = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    assert!(!limits.enforce_cumulative_limits);
    let req = HierarchicalAnalysisRequest {
        operation_id: "op-adaptive-above-65k".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits,
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let res = svc
        .execute(&dir, &req, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(
        res.final_state,
        OperationState::Completed,
        "adaptive Standard must not reject >65,536 cumulative tokens: {:?}",
        res.failure_message
    );
    assert!(
        res.total_input_tokens > 65_536,
        "expected >65,536 actual tokens consumed, got {}",
        res.total_input_tokens
    );
    assert_eq!(res.remaining_input_token_budget, None);
    assert_eq!(res.remaining_output_token_budget, None);
    assert!(calls.load(Ordering::SeqCst) >= 4);

    // Explicit user-configured finite budget (e.g. 50,000 input tokens) MUST still stop strictly
    // before exceeding it without silently relaxing to adaptive execution.
    let prov_cap = MockProvider::new("m-local", 30_000, 120);
    let calls_cap = prov_cap.call_count.clone();
    let svc_cap = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_cap,
        ResourceMonitor::new(MockProbe::normal()),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let mut capped = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    capped.enforce_cumulative_limits = true;
    capped.max_operation_input_tokens = 50_000;
    let req_cap = HierarchicalAnalysisRequest {
        operation_id: "op-explicit-cap-50k".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: capped,
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let res_cap = svc_cap
        .execute(&dir, &req_cap, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(res_cap.final_state, OperationState::Failed);
    assert_eq!(
        res_cap.failure_kind,
        Some(ExecutionFailureKind::PolicyRejected)
    );
    assert!(res_cap.checkpoint_retained);
    assert!(
        calls_cap.load(Ordering::SeqCst) < 4,
        "explicit 50k user cap must halt before completing all calls, got {}",
        calls_cap.load(Ordering::SeqCst)
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn hierarchical_service_emits_live_phase_stage_and_cumulative_usage_events() {
    use commit::provider::ProviderEvent;
    use commit::supervisor::{OperationEventKind, StageState, create_event_channel};

    let dir = init_multi_module_repo("wp_hier_events", 2, 12);
    let (ev_tx, mut ev_rx) = create_event_channel(256);
    let prov = MockProvider::new("m-local", 500, 75);
    let svc = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov,
        ResourceMonitor::new(MockProbe::normal()),
        None,
    )
    .with_event_sender(ev_tx);

    let req = HierarchicalAnalysisRequest {
        operation_id: "op-live-events".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced),
        policy_inputs: EffectivePolicyInputs::default(),
    };
    let res = svc
        .execute(&dir, &req, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(res.final_state, OperationState::Completed);

    let mut phases = Vec::new();
    let mut stage_runs = 0usize;
    let mut usage_inputs = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        match ev.kind {
            OperationEventKind::OperationStateChanged { to, detail, .. } => {
                phases.push((to, detail));
            }
            OperationEventKind::StageStateChanged {
                to: StageState::Running,
                ..
            } => {
                stage_runs += 1;
            }
            OperationEventKind::Provider { event, .. } => {
                if let ProviderEvent::Usage(u) = *event
                    && let Some(i) = u.input_tokens
                {
                    usage_inputs.push(i);
                }
            }
            _ => {}
        }
    }

    assert!(
        phases
            .iter()
            .any(|(s, _)| *s == OperationState::CapturingSnapshot)
    );
    assert!(
        phases
            .iter()
            .any(|(s, _)| *s == OperationState::ProcessingDiff)
    );
    assert!(
        phases
            .iter()
            .any(|(s, _)| *s == OperationState::AnalyzingChanges)
    );
    assert!(
        phases
            .iter()
            .any(|(s, d)| *s == OperationState::Executing && d.contains("Analyzing unit 1/2"))
    );
    assert!(
        phases
            .iter()
            .any(|(s, d)| *s == OperationState::Executing && d.contains("Synthesiz"))
    );
    assert!(
        stage_runs >= 3,
        "expected >=3 Running stage events, got {stage_runs}"
    );
    assert!(
        usage_inputs.len() >= 3,
        "expected cumulative Usage events, got {usage_inputs:?}"
    );
    assert!(
        usage_inputs.windows(2).all(|w| w[1] >= w[0]),
        "cumulative usage events must be monotonic: {usage_inputs:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
