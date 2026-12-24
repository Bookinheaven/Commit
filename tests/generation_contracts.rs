//! Layer D — Deterministic generation contract and regression tests.
//!
//! Covers thinking-mode capability gating, change-direction grounding,
//! convention-aware response schemas, application-owned deterministic scope
//! stripping, prompt-leak/ungrounded scope rejection, candidate quality gates,
//! and feedback-regeneration scope grounding. Zero live Ollama dependency.

#[path = "common/mod.rs"]
mod common;

use commit::context::{ApproxCharsPerTokenEstimator, render_context_package};
use commit::generation::prompt::{
    CONVENTIONAL_SCOPE_PATTERN, MAX_CONVENTIONAL_SCOPE_CHARS, commit_response_json_schema,
    conventional_scope_json_schema,
};
use commit::generation::{
    CommitConvention, CommitConventionRules, EvidenceCatalog, GenerationOptions, MessageStyle,
    PrimaryGeneratorRequestFactory, ValidationStatus, apply_deterministic_scope,
    resolve_deterministic_scope, resolve_scope_with_feedback, validate_candidate_with_style,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::policy::{
    EffectivePolicyInputs, ModelExecutionRequirements, evaluate_final_policy,
    evaluate_preliminary_policy,
};
use commit::provider::{OllamaProvider, ProviderMessage, ProviderRequest};
use commit::routing::{
    CapabilityReport, CapabilityStatus, ContextCompatibility, ContextMetadataView, MemoryFitStatus,
    ModelCapabilityAssessment, ModelEligibility, RouteStage, TaskPurpose, TaskRequirements,
};
use commit::supervisor::{StageRequestContext, StageRequestFactory};
use common::{TempRepo, compile_balanced_context, detailed_msg, fixed_time, make_gpu_assessment};

#[test]
fn thinking_mode_capability_aware_payload_and_factory() {
    // 1. Provider translates `thinking_mode` into Ollama JSON `think` field.
    let req_off = ProviderRequest::new("qwen3.5:2b", vec![ProviderMessage::user("hi")])
        .with_thinking_mode(Some(false));
    let (payload_off, _) = OllamaProvider::build_chat_payload(&req_off).unwrap();
    assert_eq!(payload_off["think"], serde_json::json!(false));

    let req_omit = ProviderRequest::new("qwen2.5-coder:3b", vec![ProviderMessage::user("hi")]);
    let (payload_omit, _) = OllamaProvider::build_chat_payload(&req_omit).unwrap();
    assert!(payload_omit.get("think").is_none());

    // 2. PrimaryGeneratorRequestFactory disables thinking ONLY when supported & not required.
    let repo = TempRepo::ds09_deletion_heavy();
    let pkg = compile_balanced_context(repo.path());
    let inputs = EffectivePolicyInputs::default();
    let assess = make_gpu_assessment(Some(1_300), Some(2_700), Vec::new(), Some(60.0));
    let prelim = evaluate_preliminary_policy(&inputs, &assess, fixed_time());
    let final_pol = evaluate_final_policy(&commit::policy::FinalPolicyInput {
        inputs: &inputs,
        assessment: &assess,
        context_cost: &pkg.cost,
        model_requirements: &ModelExecutionRequirements {
            model_id: "m".to_string(),
            configured_context_length: Some(6144),
            architecture_context_length: Some(32768),
            runtime_context_length: Some(6144),
            weight_size_bytes: None,
            supports_streaming: true,
        },
        now: fixed_time(),
    });

    let make_stage = |thinking_status: CapabilityStatus, req: &TaskRequirements| RouteStage {
        stage_id: 0,
        purpose: TaskPurpose::PrimaryGenerator,
        role_name: "PrimaryGenerator".to_string(),
        model_id: "test-model".to_string(),
        depends_on_stages: Vec::new(),
        requirements: req.clone(),
        assessment: ModelCapabilityAssessment {
            model_id: "test-model".to_string(),
            purpose: TaskPurpose::PrimaryGenerator,
            installed: true,
            loaded: true,
            parameter_size: None,
            quantization_level: None,
            family: None,
            runtime_vram_bytes: None,
            capabilities: CapabilityReport {
                streaming: CapabilityStatus::Supported,
                completion: CapabilityStatus::Supported,
                thinking: thinking_status,
                tools: CapabilityStatus::Unknown,
                vision: CapabilityStatus::Unknown,
                thinking_controls: None,
                raw_capabilities: Vec::new(),
            },
            context: ContextMetadataView {
                architecture_context_length: Some(32768),
                configured_context_length: Some(6144),
                runtime_context_length: Some(6144),
                preliminary_budget_tokens: prelim.max_estimated_input_tokens,
                final_effective_input_budget: final_pol.effective_input_context_budget,
                estimated_input_tokens: pkg.cost.estimated_input_tokens,
                estimation_method: pkg.cost.estimation_method.clone(),
            },
            context_compatibility: ContextCompatibility::Compatible,
            memory_fit: MemoryFitStatus::Unknown,
            quality_ranking: None,
            performance_estimate: None,
            final_policy: final_pol.clone(),
            eligibility: ModelEligibility::Eligible,
            warnings: Vec::new(),
            reasons: Vec::new(),
        },
    };

    let factory = PrimaryGeneratorRequestFactory::new(
        CommitConventionRules::default(),
        GenerationOptions::default(),
    );

    let task_no_think = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
    let r1 = factory
        .build_request(&StageRequestContext {
            stage: &make_stage(CapabilityStatus::Supported, &task_no_think),
            requirements: &task_no_think,
            context_package: &pkg,
            final_policy: &final_pol,
            completed_stages: &[],
        })
        .unwrap();
    assert_eq!(r1.thinking_mode, Some(false));

    let mut task_req_think = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
    task_req_think.require_thinking = true;
    let r2 = factory
        .build_request(&StageRequestContext {
            stage: &make_stage(CapabilityStatus::Supported, &task_req_think),
            requirements: &task_req_think,
            context_package: &pkg,
            final_policy: &final_pol,
            completed_stages: &[],
        })
        .unwrap();
    assert_eq!(r2.thinking_mode, None);

    for st in [CapabilityStatus::Unsupported, CapabilityStatus::Unknown] {
        let r = factory
            .build_request(&StageRequestContext {
                stage: &make_stage(st, &task_no_think),
                requirements: &task_no_think,
                context_package: &pkg,
                final_policy: &final_pol,
                completed_stages: &[],
            })
            .unwrap();
        assert_eq!(r.thinking_mode, None);
    }
}

#[test]
fn delete_only_renderer_marks_deletions_and_rejects_addition_hallucinations() {
    let repo = TempRepo::ds09_deletion_heavy();
    let pkg = compile_balanced_context(repo.path());
    let rendered = render_context_package(&pkg, &ApproxCharsPerTokenEstimator::default());
    assert!(rendered.text.contains("DELETE-ONLY [dir summary] legacy/"));
    assert!(rendered.text.contains("NO files or functions added"));
    assert!(rendered.text.contains("README.md"));
    assert!(rendered.text.contains("src/index.py"));

    let cat = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();

    let bad_cases = [
        detailed_msg(
            "refactor: modify main and legacy",
            "The code changes are limited to adding new functions in the legacy package.",
            &["Modified main function in src/index.py"],
        ),
        detailed_msg(
            "refactor: clean up README and add missing legacy functions",
            "Update README and restore missing functions in legacy packages.",
            &["Add missing function definitions to legacy packages"],
        ),
        detailed_msg(
            "refactor: codebase refactoring",
            "A new function has been added to the legacy package.",
            &["The fn_100 function has been added to the legacy package"],
        ),
    ];
    for (i, m) in bad_cases.iter().enumerate() {
        let (_, val) =
            validate_candidate_with_style(m, &[], &cat, &rules, &pkg, MessageStyle::Detailed);
        assert_eq!(val.status, ValidationStatus::Invalid, "case {i} must fail");
        assert!(
            val.issues
                .iter()
                .any(|iss| iss.code == "change_direction_mismatch"),
            "case {i} missing change_direction_mismatch: {:?}",
            val.issues
        );
    }

    let good = detailed_msg(
        "refactor: remove legacy packages and clean index",
        "Removed deprecated legacy directory and updated README and index imports.",
        &[
            "Deleted 150 files under legacy/ across 10 subdirs",
            "Removed legacy import from src/index.py",
        ],
    );
    let (_, val_good) =
        validate_candidate_with_style(&good, &[], &cat, &rules, &pkg, MessageStyle::Detailed);
    assert!(
        !val_good
            .issues
            .iter()
            .any(|iss| iss.code == "change_direction_mismatch")
    );
}

#[test]
fn conventional_commit_scope_prefix_and_type_hardening() {
    let repo_ds16 = TempRepo::ds16a_multi_module();
    let pkg16 = compile_balanced_context(repo_ds16.path());
    let rendered16 = render_context_package(&pkg16, &ApproxCharsPerTokenEstimator::default());
    assert!(
        rendered16
            .text
            .contains("MODULE CHANGE OVERVIEW (4 modules, 16 non-deleted files")
    );
    assert!(rendered16.text.contains("NOT compiler-verified"));
    for m in 0..4 {
        assert!(rendered16.text.contains(&format!("src/mod_{m}")));
    }

    let cat16 = EvidenceCatalog::from_context_package(&pkg16);
    let rules = CommitConventionRules::default();

    let prose_scope = detailed_msg(
        "style(This is a staged change set indicating the addition of new public API functions to Rust source files.): metric additions",
        "The Rust compiler has staged new metric functions across modules.",
        &["Added metric_0_0 through metric_3_3"],
    );
    let (_, v_prose) = validate_candidate_with_style(
        &prose_scope,
        &[],
        &cat16,
        &rules,
        &pkg16,
        MessageStyle::Detailed,
    );
    assert!(v_prose.issues.iter().any(|i| i.code == "invalid_scope"));
    assert!(
        v_prose
            .warnings
            .iter()
            .any(|w| w.code == "type_behavior_mismatch")
    );
    assert!(
        v_prose
            .warnings
            .iter()
            .any(|w| w.code == "unsupported_compiler_claim")
    );

    let path_scope = detailed_msg(
        "style(src/mod_0/file_0.rs): add metric function",
        "Added metric_3_3 function returning 1.",
        &["Added metric_3_3 in module 3"],
    );
    let (_, v_path) = validate_candidate_with_style(
        &path_scope,
        &[],
        &cat16,
        &rules,
        &pkg16,
        MessageStyle::Detailed,
    );
    assert!(v_path.issues.iter().any(|i| i.code == "invalid_scope"));
    assert!(
        v_path
            .warnings
            .iter()
            .any(|w| w.code == "type_behavior_mismatch")
    );

    let repo_ds01 = TempRepo::ds01_calc_fix();
    let pkg01 = compile_balanced_context(repo_ds01.path());
    let cat01 = EvidenceCatalog::from_context_package(&pkg01);

    let feat_for_fix = detailed_msg(
        "feat: add error handling for division by zero",
        "Added error handling for division by zero",
        &["Added error handling for division by zero"],
    );
    let (_, v_fix) = validate_candidate_with_style(
        &feat_for_fix,
        &[],
        &cat01,
        &rules,
        &pkg01,
        MessageStyle::Detailed,
    );
    assert!(
        v_fix
            .warnings
            .iter()
            .any(|w| w.code == "type_behavior_mismatch")
    );
    assert!(
        v_fix
            .warnings
            .iter()
            .any(|w| w.code == "bullet_repeats_overview")
    );

    let dup_prefix = detailed_msg(
        "fix: fix(divide by zero)",
        "Prevent division by zero inside compute_ratio.",
        &["Raise ValueError when b is zero"],
    );
    let (_, v_dup) = validate_candidate_with_style(
        &dup_prefix,
        &[],
        &cat01,
        &rules,
        &pkg01,
        MessageStyle::Detailed,
    );
    assert!(
        v_dup
            .issues
            .iter()
            .any(|i| i.code == "duplicate_type_prefix")
    );

    let custom_rules = CommitConventionRules {
        convention: CommitConvention::Custom,
        custom_subject_prefix_required: Some("[TEAM] ".to_string()),
        ..Default::default()
    };
    let custom_msg = detailed_msg(
        "[TEAM] fix(src/calc.py): guard divide by zero",
        "Guard against zero divisor.",
        &["Raise ValueError when divisor equals 0"],
    );
    let (_, v_custom) = validate_candidate_with_style(
        &custom_msg,
        &[],
        &cat01,
        &custom_rules,
        &pkg01,
        MessageStyle::Detailed,
    );
    assert!(v_custom.convention_compliant);
    assert!(v_custom.issues.is_empty());
}

#[test]
fn scope_schema_constraints_match_convention_rules() {
    let repo = TempRepo::with_files(
        "schema-scope",
        &[("src/auth.rs", "pub fn verify() -> bool { true }\n")],
        "chore: seed",
    );
    repo.write_file(
        "src/auth.rs",
        "pub fn verify(tok: &str) -> bool { !tok.is_empty() }\n",
    );
    repo.stage(&["src/auth.rs"]);
    let pkg = compile_balanced_context(repo.path());
    let catalog = EvidenceCatalog::from_context_package(&pkg);

    let default_rules = CommitConventionRules::default();
    let opt_schema = commit_response_json_schema(&catalog, &default_rules, MessageStyle::Detailed);
    assert!(opt_schema["properties"].get("scope").is_none());
    assert!(
        !opt_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "scope")
    );

    let helper_opt = conventional_scope_json_schema(false);
    assert!(helper_opt["anyOf"].is_array());
    assert_eq!(helper_opt["anyOf"][0]["type"], "string");
    assert_eq!(helper_opt["anyOf"][0]["minLength"], 1);
    assert_eq!(
        helper_opt["anyOf"][0]["maxLength"],
        MAX_CONVENTIONAL_SCOPE_CHARS
    );
    assert_eq!(
        helper_opt["anyOf"][0]["pattern"],
        CONVENTIONAL_SCOPE_PATTERN
    );
    assert_eq!(helper_opt["anyOf"][1]["type"], "null");

    let req_rules = CommitConventionRules {
        require_scope: true,
        ..Default::default()
    };
    let req_schema = commit_response_json_schema(&catalog, &req_rules, MessageStyle::Detailed);
    assert!(req_schema["properties"].get("scope").is_none());

    let helper_req = conventional_scope_json_schema(true);
    assert_eq!(helper_req["type"], "string");
    assert!(helper_req.get("anyOf").is_none());
    assert_eq!(helper_req["pattern"], CONVENTIONAL_SCOPE_PATTERN);
    assert_eq!(helper_req["maxLength"], MAX_CONVENTIONAL_SCOPE_CHARS);

    let no_scope_rules = CommitConventionRules {
        allow_scope: false,
        ..Default::default()
    };
    let no_scope_schema =
        commit_response_json_schema(&catalog, &no_scope_rules, MessageStyle::Detailed);
    assert!(no_scope_schema["properties"].get("scope").is_none());

    let custom_rules = CommitConventionRules {
        convention: CommitConvention::Custom,
        ..Default::default()
    };
    let custom_schema =
        commit_response_json_schema(&catalog, &custom_rules, MessageStyle::Detailed);
    assert_eq!(custom_schema["properties"]["subject"]["type"], "string");
    assert!(custom_schema["properties"].get("scope").is_none());
    assert!(custom_schema["properties"].get("type").is_none());
}

#[test]
fn validator_accepts_valid_scopes_and_rejects_malformed_scopes() {
    let repo = TempRepo::with_files(
        "val-scope",
        &[("src/auth.rs", "pub fn verify() -> bool { true }\n")],
        "chore: seed",
    );
    repo.write_file(
        "src/auth.rs",
        "pub fn verify(tok: &str) -> bool { !tok.is_empty() }\n",
    );
    repo.stage(&["src/auth.rs"]);
    let pkg = compile_balanced_context(repo.path());
    let catalog = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();
    let ev_ids: Vec<String> = catalog.ids().take(1).map(ToOwned::to_owned).collect();

    let exact_24 = "a".repeat(24);
    for subj in [
        "fix: reject empty auth tokens".to_string(),
        "fix(auth): reject empty auth tokens".to_string(),
        "fix(diff-engine): reject empty auth tokens".to_string(),
        "fix(ui_state): reject empty auth tokens".to_string(),
        "fix(m3_6): reject empty auth tokens".to_string(),
        format!("fix({exact_24}): reject empty auth tokens"),
    ] {
        let (_, v) = validate_candidate_with_style(
            &detailed_msg(
                &subj,
                "Update token verification to reject empty strings early.",
                &["Check `!tok.is_empty()` inside `verify` in `src/auth.rs`."],
            ),
            &ev_ids,
            &catalog,
            &rules,
            &pkg,
            MessageStyle::Detailed,
        );
        assert!(
            !v.issues.iter().any(|i| i.code == "invalid_scope"),
            "expected valid scope for {subj:?}, got {:?}",
            v.issues
        );
    }

    let over_24 = "a".repeat(25);
    for subj in [
        format!("refactor({over_24}): reject empty auth tokens"),
        "style(The analysis was conducted on the legacy package.): Legacy Analysis".to_string(),
        "style(legacy/pkg_0/mod_0.py): Codebase Structure".to_string(),
        "refactor(src/mod_0, src/mod_1, src/mod_2, src/mod_3): Added Functions".to_string(),
        "style(Untrusted staged evidence)!: Add metric functions".to_string(),
        "fix(foo,bar): reject empty auth tokens".to_string(),
        "fix(-leading): reject empty auth tokens".to_string(),
        "fix(foo.rs): reject empty auth tokens".to_string(),
        "fix(foo!bar): reject empty auth tokens".to_string(),
    ] {
        let (_, v) = validate_candidate_with_style(
            &detailed_msg(
                &subj,
                "Update token verification to reject empty strings early.",
                &["Check `!tok.is_empty()` inside `verify` in `src/auth.rs`."],
            ),
            &ev_ids,
            &catalog,
            &rules,
            &pkg,
            MessageStyle::Detailed,
        );
        assert_eq!(
            v.status,
            ValidationStatus::Invalid,
            "expected Invalid for {subj:?}"
        );
        assert!(v.issues.iter().any(|i| i.code == "invalid_scope"));
    }

    let (_, colon_v) = validate_candidate_with_style(
        &detailed_msg(
            "fix(foo:bar): reject empty auth tokens",
            "Update token verification to reject empty strings early.",
            &["Check `!tok.is_empty()` inside `verify` in `src/auth.rs`."],
        ),
        &ev_ids,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(colon_v.status, ValidationStatus::Invalid);
    assert!(
        colon_v
            .issues
            .iter()
            .any(|i| i.code == "invalid_conventional_syntax")
    );

    let (_, empty_v) = validate_candidate_with_style(
        &detailed_msg(
            "fix(): reject empty auth tokens",
            "Update token verification to reject empty strings early.",
            &["Check `!tok.is_empty()` inside `verify` in `src/auth.rs`."],
        ),
        &ev_ids,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(empty_v.status, ValidationStatus::Invalid);

    let req_rules = CommitConventionRules {
        require_scope: true,
        ..Default::default()
    };
    let (_, req_v) = validate_candidate_with_style(
        &detailed_msg(
            "fix: reject empty auth tokens",
            "Update token verification to reject empty strings early.",
            &["Check `!tok.is_empty()` inside `verify` in `src/auth.rs`."],
        ),
        &ev_ids,
        &catalog,
        &req_rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(req_v.status, ValidationStatus::Invalid);
    assert!(
        req_v
            .issues
            .iter()
            .any(|i| i.code == "missing_required_scope")
    );
}

#[test]
fn prompt_leak_this_pull_request_and_subject_quality_regression() {
    let repo = TempRepo::with_files(
        "cross-comp",
        &[
            ("src/analysis/model.rs", "pub enum Old {}\n"),
            ("src/config/mod.rs", "pub fn old_cfg() {}\n"),
            ("src/context/renderer.rs", "pub fn render() {}\n"),
            ("src/auth/token.rs", "pub fn auth() {}\n"),
        ],
        "chore: seed",
    );
    repo.write_file(
        "src/analysis/model.rs",
        "pub enum EvidenceCategory { DirectDiff, Summary }\n",
    );
    repo.write_file(
        "src/config/mod.rs",
        "pub fn resolve_effective_config() {}\n",
    );
    repo.write_file(
        "src/context/renderer.rs",
        "pub fn render() { /* updated */ }\n",
    );
    repo.stage(&[
        "src/analysis/model.rs",
        "src/config/mod.rs",
        "src/context/renderer.rs",
    ]);
    // Unstaged and untracked noise must never affect scope.
    repo.write_file("src/auth/token.rs", "pub fn auth() { /* UNSTAGED */ }\n");
    repo.write_file("src/untracked_mod.rs", "pub fn noise() {}\n");

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let pkg = compile_balanced_context(repo.path());
    let catalog = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();
    let ev: Vec<String> = catalog.ids().take(1).map(ToOwned::to_owned).collect();

    let resolved = resolve_deterministic_scope(&pkg.manifest_summary.entries, &rules);
    assert_eq!(resolved.scope, None);
    assert!(
        !resolved
            .candidate_components
            .iter()
            .any(|c| c == "auth" || c == "untracked_mod")
    );

    let failing_subject = "fix(ThisPullRequest): Add new enum EvidenceCategory and introduce resolve_effective_config function";
    let owned = apply_deterministic_scope(failing_subject, resolved.scope.as_deref(), &rules);
    assert_eq!(
        owned,
        "fix: Add new enum EvidenceCategory and introduce resolve_effective_config function"
    );
    assert!(!owned.contains("ThisPullRequest"));

    let (_, v_bad) = validate_candidate_with_style(
        &detailed_msg(
            failing_subject,
            "Add evidence categories and effective configuration resolution.",
            &[
                "Add `EvidenceCategory` enum in `src/analysis/model.rs`.",
                "Introduce `resolve_effective_config` in `src/config/mod.rs`.",
            ],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(v_bad.status, ValidationStatus::Invalid);
    assert!(v_bad.issues.iter().any(|i| i.code == "invalid_scope"));
    assert!(
        v_bad
            .warnings
            .iter()
            .any(|w| w.code == "subject_lists_multiple_symbols")
    );

    let (_, v_stripped) = validate_candidate_with_style(
        &detailed_msg(
            &owned,
            "Add evidence categories and effective configuration resolution.",
            &[
                "Add `EvidenceCategory` enum in `src/analysis/model.rs`.",
                "Introduce `resolve_effective_config` in `src/config/mod.rs`.",
            ],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(v_stripped.needs_revision());

    let (_, v_good) = validate_candidate_with_style(
        &detailed_msg(
            "refactor: improve evidence and configuration handling",
            "Add evidence categories and config resolution across pipeline modules.",
            &[
                "Add `EvidenceCategory` enum in `src/analysis/model.rs`.",
                "Introduce `resolve_effective_config` in `src/config/mod.rs`.",
                "Update rendering in `src/context/renderer.rs`.",
            ],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(v_good.status, ValidationStatus::Valid);
    assert!(!v_good.needs_revision());

    assert_eq!(
        resolve_scope_with_feedback(
            &pkg.manifest_summary.entries,
            &rules,
            Some("use scope ThisPullRequest"),
        )
        .scope,
        None
    );
    assert_eq!(
        resolve_scope_with_feedback(
            &pkg.manifest_summary.entries,
            &rules,
            Some("use scope auth"),
        )
        .scope,
        None
    );
    assert_eq!(
        resolve_scope_with_feedback(
            &pkg.manifest_summary.entries,
            &rules,
            Some("use scope config"),
        )
        .scope
        .as_deref(),
        Some("config")
    );

    assert!(backend.verify_snapshot_unchanged(&snap).unwrap());
}

#[test]
fn prompt_leak_the_evidence_scope_and_quality_gate_blocking() {
    let repo = TempRepo::multi_subsystem_64_files();
    let pkg = compile_balanced_context(repo.path());
    let catalog = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();
    let ev: Vec<String> = catalog.ids().take(1).map(ToOwned::to_owned).collect();

    let (_, v_bad) = validate_candidate_with_style(
        &detailed_msg(
            "style(TheEvidenceScope): Update staged modules",
            "Update several module files across the repository.",
            &["Modified files across api, auth, and ui directories."],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(v_bad.status, ValidationStatus::Invalid);
    assert!(v_bad.needs_revision());
    assert_eq!(v_bad.quality_gate_status(), "Rejected");
    assert!(v_bad.issues.iter().any(|i| i.code == "invalid_scope"));
    assert!(
        v_bad
            .warnings
            .iter()
            .any(|w| w.code == "type_behavior_mismatch")
    );

    for subj in [
        "refactor(project): Refactor subsystems and remove legacy modules",
        "refactor(codebase): Refactor subsystems and remove legacy modules",
        "feat(refactor): Add UI views and update subsystem guards",
    ] {
        let (_, v) = validate_candidate_with_style(
            &detailed_msg(
                subj,
                "Add new UI views, guard negative inputs, and remove legacy files.",
                &[
                    "Add 6 new view modules under `src/ui/`.",
                    "Remove 10 deprecated files under `legacy/`.",
                ],
            ),
            &ev,
            &catalog,
            &rules,
            &pkg,
            MessageStyle::Detailed,
        );
        assert_eq!(v.status, ValidationStatus::ValidWithWarnings);
        assert!(v.warnings.iter().any(|w| w.code == "ungrounded_scope"));
        assert!(v.needs_revision());
        assert_eq!(v.quality_gate_status(), "NeedsRevision");
    }

    for subj in [
        "feat: add UI views, guard inputs, and drop legacy modules",
        "feat(ui): add view modules and update service guards",
        "feat(auth): expand helpers and update subsystem modules",
    ] {
        let (_, v) = validate_candidate_with_style(
            &detailed_msg(
                subj,
                "Add six UI views, guard inputs, and remove deprecated legacy files.",
                &[
                    "Add view_7..view_12 modules under `src/ui/`.",
                    "Remove deprecated `legacy/` files and refresh README.",
                ],
            ),
            &ev,
            &catalog,
            &rules,
            &pkg,
            MessageStyle::Detailed,
        );
        assert!(v.issues.is_empty());
        assert!(!v.needs_revision());
    }

    // Wrap-width advisory does NOT block quality gate.
    let (_, v_wrap) = validate_candidate_with_style(
        &detailed_msg(
            "refactor: guard negative inputs and remove legacy modules",
            "Update service functions to return zero on negative input across all five subsystems and remove deprecated files.",
            &[
                "Add negative-input checks across api, auth, billing, cli, and storage modules.",
                "Remove 10 deprecated files from `legacy/` and update README.",
            ],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert_eq!(v_wrap.status, ValidationStatus::ValidWithWarnings);
    assert!(!v_wrap.needs_revision());
    assert_eq!(v_wrap.quality_gate_status(), "CleanWithAdvisories");

    // Filename-only body blocks quality gate.
    let (_, v_fn) = validate_candidate_with_style(
        &detailed_msg(
            "refactor: update multiple modules",
            "Update multiple modules across the codebase.",
            &["src/api/mod_0.rs", "src/auth/mod_0.rs"],
        ),
        &ev,
        &catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(v_fn.needs_revision());
    assert!(v_fn.warnings.iter().any(|w| w.code == "filename_only_body"));

    // Custom convention stays untouched.
    let custom_rules = CommitConventionRules {
        convention: CommitConvention::Custom,
        ..Default::default()
    };
    let (_, v_custom) = validate_candidate_with_style(
        &detailed_msg(
            "Update TheEvidenceScope modules across repo",
            "Add UI views, guard negative inputs, and remove deprecated legacy files.",
            &["Add new views in `src/ui/` and remove `legacy/`."],
        ),
        &ev,
        &catalog,
        &custom_rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(!v_custom.issues.iter().any(|i| i.code == "invalid_scope"));
    assert!(
        !v_custom
            .warnings
            .iter()
            .any(|w| w.code == "ungrounded_scope")
    );
}
