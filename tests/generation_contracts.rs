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
            configured_context_length: Some(8192),
            architecture_context_length: Some(32768),
            runtime_context_length: Some(8192),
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
                configured_context_length: Some(8192),
                runtime_context_length: Some(8192),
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
            .warnings
            .iter()
            .any(|w| w.code == "duplicate_type_prefix")
    );
    assert_eq!(v_dup.status, ValidationStatus::ValidWithWarnings);
    assert!(v_dup.is_acceptable());
    assert_eq!(
        v_dup.review_state(),
        commit::generation::CandidateReviewState::RevisionSuggested
    );
    assert!(
        !v_dup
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
    assert!(!v_bad.is_acceptable());
    assert_eq!(v_bad.quality_gate_status(), "Invalid");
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
        assert!(v.is_acceptable());
        assert_eq!(v.quality_gate_status(), "RevisionSuggested");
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
    assert!(v_wrap.is_acceptable());
    assert!(!v_wrap.needs_revision());
    assert_eq!(v_wrap.quality_gate_status(), "ReadyWithWarnings");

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

#[test]
fn prompt_and_renderer_quality_regression_guards() {
    use commit::generation::{
        CommitMessage, CommitMessageBody, CommitMessageFooter, build_generation_prompt,
    };

    // 1. Default sampling temperature matches Python v0.1.0 (0.1).
    assert_eq!(GenerationOptions::default().temperature, Some(0.1));

    // 2. Prompt removes contradictory `scope` and anchoring `add hierarchical diff analysis` from example_json,
    //    and explicitly teaches imperative lowercase titles, renames, and deletion direction.
    let repo_del = TempRepo::ds09_deletion_heavy();
    let pkg_del = compile_balanced_context(repo_del.path());
    let rendered_del = render_context_package(&pkg_del, &ApproxCharsPerTokenEstimator::default());
    assert!(
        rendered_del
            .text
            .contains("DELETE-ONLY [dir summary] legacy/")
    );
    assert!(
        !rendered_del.text.contains("def old():"),
        "deletion-heavy renderer must omit raw deleted file bodies"
    );
    assert!(
        !rendered_del.text.contains(", blob "),
        "renderer must not emit raw blob OID noise"
    );
    assert!(
        !rendered_del.text.contains("fingerprint:"),
        "renderer must not emit raw snapshot fingerprint hex"
    );

    let rules = CommitConventionRules::default();
    let opts = GenerationOptions::default();
    let built =
        build_generation_prompt(&pkg_del, TaskPurpose::PrimaryGenerator, &rules, &opts, &[]);
    assert!(built.system_message.contains("imperative present tense"));
    assert!(built.system_message.contains("RENAMED from"));
    assert!(!built.user_message.contains("\"scope\":\"<scope or null>\""));
    assert!(
        !built
            .user_message
            .contains("add hierarchical diff analysis")
    );
    assert!(
        built
            .user_message
            .contains("example_subject: <type>: <imperative change summary>")
    );

    // 3. Rename header is explicitly framed as RENAMED from old -> new.
    let repo_ren = TempRepo::with_files(
        "rename-render",
        &[(
            "src/old_name.rs",
            "pub fn fmt_bytes(n: u64) -> String {\n    if n < 1024 {\n        format!(\"{n} B\")\n    } else {\n        format!(\"{} KB\", n / 1024)\n    }\n}\n",
        )],
        "init",
    );
    common::git(
        repo_ren.path(),
        &["mv", "src/old_name.rs", "src/new_name.rs"],
    );
    repo_ren.write_file(
        "src/new_name.rs",
        "pub fn format_bytes(n: u64) -> String {\n    if n < 1024 {\n        format!(\"{n} B\")\n    } else {\n        format!(\"{} KB\", n / 1024)\n    }\n}\n",
    );
    repo_ren.stage(&["src/new_name.rs"]);
    let pkg_ren = compile_balanced_context(repo_ren.path());
    let rendered_ren = render_context_package(&pkg_ren, &ApproxCharsPerTokenEstimator::default());
    assert!(
        rendered_ren.text.contains("RENAMED from src/old_name.rs"),
        "expected explicit RENAMED marker, got:\n{}",
        rendered_ren.text
    );

    // 4. Wrapped verbatim bullet == overview AND bogus BREAKING CHANGE == overview are both caught.
    let cat = EvidenceCatalog::from_context_package(&pkg_ren);
    let ev: Vec<String> = cat.ids().take(1).map(ToOwned::to_owned).collect();
    let repeated = CommitMessage {
        subject: "refactor: rename helper module".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec![
                "The helper module has been renamed to format bytes cleanly across callers."
                    .to_string(),
                "- The helper module has been renamed to format bytes\n  cleanly across callers."
                    .to_string(),
            ],
        }),
        footers: vec![CommitMessageFooter {
            token: "BREAKING CHANGE".to_string(),
            separator: ": ".to_string(),
            value: "The helper module has been renamed to format bytes cleanly across callers."
                .to_string(),
        }],
    };
    let (_, val) = validate_candidate_with_style(
        &repeated,
        &ev,
        &cat,
        &rules,
        &pkg_ren,
        MessageStyle::Detailed,
    );
    assert!(
        val.warnings
            .iter()
            .any(|w| w.code == "bullet_repeats_overview"),
        "expected wrapped bullet_repeats_overview, got {:?}",
        val.warnings
    );
    assert!(
        val.warnings
            .iter()
            .any(|w| w.code == "breaking_footer_repeats_overview"),
        "expected breaking_footer_repeats_overview, got {:?}",
        val.warnings
    );
}

#[test]
fn context_window_bounds_rounding_and_overflow_errors() {
    use commit::context::TokenEstimator;
    use commit::generation::prompt::{build_generation_prompt, estimate_prompt_envelope_tokens};
    use commit::supervisor::SupervisorError;

    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let inputs = EffectivePolicyInputs::default();
    let assess = make_gpu_assessment(Some(1_300), Some(2_700), Vec::new(), Some(60.0));
    let prelim = evaluate_preliminary_policy(&inputs, &assess, fixed_time());
    let task = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
    let rules = CommitConventionRules::default();

    let build_with = |model_cap: u64, opts: GenerationOptions| {
        let final_pol = evaluate_final_policy(&commit::policy::FinalPolicyInput {
            inputs: &inputs,
            assessment: &assess,
            context_cost: &pkg.cost,
            model_requirements: &ModelExecutionRequirements {
                model_id: "m".to_string(),
                configured_context_length: Some(model_cap),
                architecture_context_length: Some(model_cap),
                runtime_context_length: Some(model_cap),
                weight_size_bytes: None,
                supports_streaming: true,
            },
            now: fixed_time(),
        });
        let stage = RouteStage {
            stage_id: 0,
            purpose: TaskPurpose::PrimaryGenerator,
            role_name: "PrimaryGenerator".to_string(),
            model_id: "test-model".to_string(),
            depends_on_stages: Vec::new(),
            requirements: task.clone(),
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
                    thinking: CapabilityStatus::Unsupported,
                    tools: CapabilityStatus::Unknown,
                    vision: CapabilityStatus::Unknown,
                    thinking_controls: None,
                    raw_capabilities: Vec::new(),
                },
                context: ContextMetadataView {
                    architecture_context_length: Some(model_cap),
                    configured_context_length: Some(model_cap),
                    runtime_context_length: Some(model_cap),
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
        let factory = PrimaryGeneratorRequestFactory::new(rules.clone(), opts.clone());
        let built =
            build_generation_prompt(&pkg, TaskPurpose::PrimaryGenerator, &rules, &opts, &[]);
        let est3 = ApproxCharsPerTokenEstimator::new(3);
        let full_tokens =
            est3.estimate_text(&built.system_message) + est3.estimate_text(&built.user_message);
        let policy_window = final_pol
            .effective_input_context_budget
            .saturating_add(final_pol.max_output_tokens)
            .saturating_add(final_pol.safety_margin_tokens);
        let needed_window = full_tokens
            .saturating_add(final_pol.max_output_tokens)
            .saturating_add(final_pol.safety_margin_tokens);
        let res = factory.build_request(&StageRequestContext {
            stage: &stage,
            requirements: &task,
            context_package: &pkg,
            final_policy: &final_pol,
            completed_stages: &[],
        });
        (res, policy_window, needed_window)
    };

    // 1. Normal policy-window usage when prompt fits inside policy window.
    let (res_norm, policy_window, needed_norm) = build_with(32_768, GenerationOptions::default());
    assert!(needed_norm <= policy_window);
    assert_eq!(res_norm.unwrap().context_window_tokens, Some(policy_window));

    // 2. Large prompt exceeding policy window rounds up to the next 1,024-token step.
    let pad_opts = GenerationOptions {
        developer_context: Some("x".repeat(20_000)),
        ..GenerationOptions::default()
    };
    let (res_round, _, needed_round) = build_with(32_768, pad_opts.clone());
    assert!(needed_round > policy_window);
    let expected_rounded = needed_round.div_ceil(1_024) * 1_024;
    assert!(expected_rounded <= 16_384);
    assert_eq!(
        res_round.unwrap().context_window_tokens,
        Some(expected_rounded)
    );

    // 3. Exact model-cap boundary succeeds.
    let (res_exact, _, needed_exact) = build_with(needed_round, pad_opts.clone());
    assert_eq!(res_exact.unwrap().context_window_tokens, Some(needed_exact));

    // 4. Required context exceeding model capacity fails with actionable error (no silent clamp).
    let (res_over_model, _, _) = build_with(needed_round - 1, pad_opts);
    match res_over_model {
        Err(SupervisorError::RequestBuildFailed(msg)) => {
            assert!(msg.contains("exceeds model"));
            assert!(msg.contains("--strategy hierarchical"));
        }
        other => panic!("expected RequestBuildFailed for model cap overflow, got {other:?}"),
    }

    // 5. Required context exceeding hard application limit (16,384) fails with actionable error.
    let huge_opts = GenerationOptions {
        developer_context: Some("y".repeat(55_000)),
        ..GenerationOptions::default()
    };
    let (res_over_hard, _, needed_hard) = build_with(32_768, huge_opts);
    assert!(needed_hard > 16_384);
    match res_over_hard {
        Err(SupervisorError::RequestBuildFailed(msg)) => {
            assert!(msg.contains("16384"));
            assert!(msg.contains("--strategy hierarchical"));
        }
        other => panic!("expected RequestBuildFailed for hard cap overflow, got {other:?}"),
    }

    // 6. Envelope estimator aligns with conservative 3 chars/token ratio.
    let base_env = estimate_prompt_envelope_tokens(&rules, &GenerationOptions::default(), 4);
    let extra_text = "a".repeat(300);
    let dev_opts = GenerationOptions {
        developer_context: Some(extra_text.clone()),
        ..GenerationOptions::default()
    };
    let dev_env = estimate_prompt_envelope_tokens(&rules, &dev_opts, 4);
    let delta = dev_env - base_env;
    assert!(
        delta >= 100,
        "expected conservative 3 chars/token delta >= 100 for 300 chars, got {delta}"
    );
    let concise_opts = GenerationOptions {
        message_style: MessageStyle::Concise,
        ..GenerationOptions::default()
    };
    let concise_env = estimate_prompt_envelope_tokens(&rules, &concise_opts, 4);
    assert!(base_env > concise_env);
}

#[test]
fn renderer_deletion_threshold_and_rendered_counts() {
    let make_deleted_repo = |name: &str, deleted_count: usize, add_modified: bool| {
        let mut files: Vec<(String, String)> = (0..deleted_count)
            .map(|i| {
                (
                    format!("old/f{i}.rs"),
                    format!("pub fn old_fn_{i}() -> usize {{ {i} }}\n"),
                )
            })
            .collect();
        if add_modified {
            files.push((
                "src/keep.rs".to_string(),
                "pub fn active_fn(x: usize) -> usize { x + 1 }\n".to_string(),
            ));
        }
        let borrowed: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let repo = TempRepo::with_files(name, &borrowed, "init");
        for i in 0..deleted_count {
            let p = format!("old/f{i}.rs");
            std::fs::remove_file(repo.path().join(&p)).unwrap();
            common::git(repo.path(), &["add", "-u", &p]);
        }
        if add_modified {
            repo.write_file(
                "src/keep.rs",
                "pub fn active_fn(x: usize) -> usize { x + 2 }\n",
            );
            repo.stage(&["src/keep.rs"]);
        }
        repo
    };

    let est = ApproxCharsPerTokenEstimator::default();

    // < 6 deleted regular files: bodies & symbols rendered, standard header format.
    let r5 = make_deleted_repo("del-5", 5, false);
    let pkg5 = compile_balanced_context(r5.path());
    let txt5 = render_context_package(&pkg5, &est).text;
    assert!(txt5.contains("old_fn_0"));
    assert!(txt5.contains("files: 5/5"));
    assert!(!txt5.contains("deleted omitted"));

    // == 6 deleted regular files: compacted in compiler to ManifestSummary (0 budget wasted, not DirectDiff).
    let r6 = make_deleted_repo("del-6", 6, false);
    let pkg6 = compile_balanced_context(r6.path());
    let txt6 = render_context_package(&pkg6, &est).text;
    assert!(!txt6.contains("pub fn old_fn_0"));
    assert!(
        txt6.contains("rendered: 0, selected: 0/6, 6 deleted summarized above"),
        "unexpected header in:\n{txt6}"
    );
    assert_eq!(pkg6.stats.selected_file_count, 0);
    let cat6 = EvidenceCatalog::from_context_package(&pkg6);
    assert_eq!(
        cat6.lookup("file:old/f0.rs"),
        Some(commit::analysis::EvidenceCategory::ManifestSummary)
    );

    // > 6 deleted regular files + 1 modified file: deleted files stay ManifestSummary,
    // modified body/symbol preserved, counts accurate, and Old/New symbol pair rendered once.
    let r7m = make_deleted_repo("del-7-mod", 7, true);
    let pkg7m = compile_balanced_context(r7m.path());
    let txt7m = render_context_package(&pkg7m, &est).text;
    assert!(!txt7m.contains("pub fn old_fn_0"));
    assert!(txt7m.contains("active_fn"));
    assert!(
        txt7m.contains("rendered: 1, selected: 1/8, 7 deleted summarized above"),
        "unexpected header in:\n{txt7m}"
    );
    assert!(
        txt7m.contains("(modified, fn active_fn)"),
        "expected paired (modified, fn active_fn) symbol line in:\n{txt7m}"
    );
    let cat7m = EvidenceCatalog::from_context_package(&pkg7m);
    assert_eq!(
        cat7m.lookup("file:old/f0.rs"),
        Some(commit::analysis::EvidenceCategory::ManifestSummary)
    );
    assert_eq!(
        cat7m.lookup("file:src/keep.rs"),
        Some(commit::analysis::EvidenceCategory::DirectDiff)
    );
}

#[test]
fn validator_paragraph_boundaries_and_wrapped_bullets() {
    use commit::generation::{CommitMessage, CommitMessageBody};

    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let ev: Vec<String> = cat.ids().take(1).map(ToOwned::to_owned).collect();
    let rules = CommitConventionRules::default();

    // 1. Trailing independent prose after a bullet list must NOT be merged into the preceding bullet.
    let with_trailing_prose = CommitMessage {
        subject: "fix: guard division by zero".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec![
                "Prevent division by zero inside compute_ratio.".to_string(),
                "- Guard denominator checks".to_string(),
                "Raise ValueError on zero.".to_string(),
            ],
        }),
        footers: Vec::new(),
    };
    let (_, v_prose) = validate_candidate_with_style(
        &with_trailing_prose,
        &ev,
        &cat,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        !v_prose
            .warnings
            .iter()
            .any(|w| w.code == "bullet_repeats_overview"),
        "trailing prose leaked into bullet check: {:?}",
        v_prose.warnings
    );

    // 2. Trailing prose that would match overview IF merged onto a bullet prefix must NOT trigger false positive.
    let sneaky_prose = CommitMessage {
        subject: "fix: guard division by zero".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec![
                "Prevent division by zero inside compute_ratio.".to_string(),
                "- Prevent division by zero".to_string(),
                "inside compute_ratio.".to_string(),
            ],
        }),
        footers: Vec::new(),
    };
    let (_, v_sneaky) = validate_candidate_with_style(
        &sneaky_prose,
        &ev,
        &cat,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        !v_sneaky
            .warnings
            .iter()
            .any(|w| w.code == "bullet_repeats_overview"),
        "separate prose paragraph must not merge into bullet: {:?}",
        v_sneaky.warnings
    );

    // 3. Wrapped bullet continuation inside the same paragraph IS merged and caught.
    let wrapped_dup = CommitMessage {
        subject: "fix: guard division by zero".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec![
                "Prevent division by zero inside compute_ratio.".to_string(),
                "- Prevent division by zero\n  inside compute_ratio.".to_string(),
                "- Return float quotient when non-zero.".to_string(),
            ],
        }),
        footers: Vec::new(),
    };
    let (_, v_wrapped) = validate_candidate_with_style(
        &wrapped_dup,
        &ev,
        &cat,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        v_wrapped
            .warnings
            .iter()
            .any(|w| w.code == "bullet_repeats_overview"),
        "expected wrapped continuation to trigger bullet_repeats_overview, got {:?}",
        v_wrapped.warnings
    );
}

#[test]
fn breaking_footer_duplicate_detection_and_quality_gate() {
    use commit::generation::{CommitMessage, CommitMessageBody, CommitMessageFooter};

    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let ev: Vec<String> = cat.ids().take(1).map(ToOwned::to_owned).collect();
    let rules = CommitConventionRules::default();

    for token in ["BREAKING CHANGE", "BREAKING-CHANGE"] {
        let dup = CommitMessage {
            subject: "fix: guard zero divisor".to_string(),
            body: Some(CommitMessageBody {
                paragraphs: vec![
                    "Raise ValueError when dividing by zero in compute_ratio.".to_string(),
                    "- Reject b == 0 before division.".to_string(),
                ],
            }),
            footers: vec![CommitMessageFooter {
                token: token.to_string(),
                separator: ": ".to_string(),
                value: "Raise ValueError when dividing by zero in compute_ratio.".to_string(),
            }],
        };
        let (_, val) =
            validate_candidate_with_style(&dup, &ev, &cat, &rules, &pkg, MessageStyle::Detailed);
        assert!(
            val.warnings
                .iter()
                .any(|w| w.code == "breaking_footer_repeats_overview"),
            "expected breaking_footer_repeats_overview for '{token}', got {:?}",
            val.warnings
        );
        assert!(val.is_acceptable());
        assert!(val.needs_revision());
        assert_eq!(val.quality_gate_status(), "RevisionSuggested");
    }

    // Genuine distinct breaking-change footer stays advisory (CleanWithAdvisories).
    let genuine = CommitMessage {
        subject: "feat!: raise ValueError on zero divisor".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec![
                "Update compute_ratio to reject zero divisors explicitly.".to_string(),
                "- Replace None return with ValueError.".to_string(),
            ],
        }),
        footers: vec![CommitMessageFooter {
            token: "BREAKING-CHANGE".to_string(),
            separator: ": ".to_string(),
            value: "Callers must catch ValueError instead of checking for None.".to_string(),
        }],
    };
    let (_, val_ok) =
        validate_candidate_with_style(&genuine, &ev, &cat, &rules, &pkg, MessageStyle::Detailed);
    assert!(
        !val_ok
            .warnings
            .iter()
            .any(|w| w.code == "breaking_footer_repeats_overview")
    );
    assert!(
        val_ok
            .warnings
            .iter()
            .any(|w| w.code == "breaking_change_requires_review")
    );
    assert!(val_ok.is_acceptable());
    assert!(!val_ok.needs_revision());
    assert_eq!(val_ok.quality_gate_status(), "ReadyWithWarnings");

    // Duplicate overview footer is also caught when bullet list is empty.
    let no_bullets_dup = CommitMessage {
        subject: "fix: guard zero divisor".to_string(),
        body: Some(CommitMessageBody {
            paragraphs: vec!["Raise ValueError when dividing by zero.".to_string()],
        }),
        footers: vec![CommitMessageFooter {
            token: "BREAKING CHANGE".to_string(),
            separator: ": ".to_string(),
            value: "Raise ValueError when dividing by zero.".to_string(),
        }],
    };
    let (_, val_nb) = validate_candidate_with_style(
        &no_bullets_dup,
        &ev,
        &cat,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        val_nb
            .warnings
            .iter()
            .any(|w| w.code == "breaking_footer_repeats_overview")
    );
}

#[test]
fn prompt_bullet_count_consistency_across_surfaces() {
    use commit::generation::build_generation_prompt;

    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let rules = CommitConventionRules::default();
    let opts = GenerationOptions::default();
    let built = build_generation_prompt(&pkg, TaskPurpose::PrimaryGenerator, &rules, &opts, &[]);
    let schema =
        commit_response_json_schema(&built.evidence_catalog, &rules, MessageStyle::Detailed);

    assert!(
        built
            .system_message
            .contains("1-4 DISTINCT concrete bullets")
    );
    assert!(
        built
            .user_message
            .contains("3) 1-4 concise non-empty bullets")
    );
    assert!(!built.user_message.contains("2-4 concise"));
    assert!(
        schema["properties"]["bullets"]["description"]
            .as_str()
            .unwrap()
            .contains("1-4 concise changes")
    );
}

fn build_nine_file_diagnostic_repo() -> TempRepo {
    // Representative fixture matching the 9-file diagnostic snapshot:
    // uppercase root docs/manifests + 5 Rust source/test files with leading
    // comment/deletion hunks followed by substantive implementation hunks.
    let mut prompt_init = String::new();
    for i in 0..80 {
        prompt_init.push_str(&format!(
            "pub fn helper_{i}(x: usize) -> usize {{ x + {i} }}\n"
        ));
    }
    prompt_init.push_str("// old header rule\n");
    prompt_init.push_str("pub fn compute_window(est: u64) -> u64 { est.min(6144) }\n");
    let mut prompt_new = prompt_init.replace("// old header rule\n", "");
    prompt_new = prompt_new.replace(
        "pub fn compute_window(est: u64) -> u64 { est.min(6144) }",
        "pub fn compute_window(est: u64, cap: u64) -> Result<u64, String> {\n    if est > cap {\n        return Err(format!(\"overflow {est} > {cap}\"));\n    }\n    Ok(est)\n}",
    );

    let mut validator_init = String::new();
    validator_init.push_str("pub fn validate_msg(paras: &[&str], footer: &str) -> bool {\n");
    validator_init.push_str("    // old comment\n");
    validator_init.push_str("    let _ = (paras, footer);\n");
    validator_init.push_str("    true\n}\n");
    let validator_new = concat!(
        "pub fn validate_msg(paras: &[&str], footer: &str) -> bool {\n",
        "    // Reset per paragraph so trailing prose never merges into bullets.\n",
        "    let is_breaking = footer.eq_ignore_ascii_case(\"BREAKING CHANGE\")\n",
        "        || footer.eq_ignore_ascii_case(\"BREAKING-CHANGE\");\n",
        "    let mut found_dup = false;\n",
        "    for para in paras {\n",
        "        let mut in_bullet = false;\n",
        "        for line in para.lines() {\n",
        "            if line.starts_with(\"- \") {\n",
        "                in_bullet = true;\n",
        "            } else if in_bullet && line.contains(\"dup\") {\n",
        "                found_dup = true;\n",
        "            }\n",
        "        }\n",
        "    }\n",
        "    !(is_breaking && found_dup)\n",
        "}\n"
    );

    let mut renderer_init = String::new();
    renderer_init.push_str("// 1. Old snapshot header comment\n");
    renderer_init.push_str("pub fn render_header(sel: usize, tot: usize) -> String {\n");
    renderer_init.push_str("    format!(\"files: {sel}/{tot}\")\n}\n");
    for i in 0..40 {
        renderer_init.push_str(&format!("pub fn pad_{i}() -> usize {{ {i} }}\n"));
    }
    renderer_init.push_str("pub fn format_deleted_count(n: usize) -> usize { n }\n");
    let mut renderer_new = renderer_init.replace(
        "// 1. Old snapshot header comment\n",
        "// 1. Minimal snapshot header\n",
    );
    renderer_new = renderer_new.replace(
        "format!(\"files: {sel}/{tot}\")",
        "format!(\"rendered: {sel}/{tot}\")",
    );
    renderer_new = renderer_new.replace(
        "pub fn format_deleted_count(n: usize) -> usize { n }",
        "pub fn format_deleted_count(rendered: usize, skipped: usize) -> String {\n    format!(\"rendered={rendered} skipped={skipped}\")\n}",
    );

    let model_init =
        "pub const QUALITY_GATE: &[&str] = &[\"a\"];\npub fn default_temp() -> f32 { 0.2 }\n";
    let model_new = "pub const QUALITY_GATE: &[&str] = &[\"a\", \"breaking_footer_repeats_overview\"];\npub fn default_temp() -> f32 { 0.1 }\n";

    let mut test_init = String::new();
    test_init.push_str("#[test]\nfn existing_test() { assert!(true); }\n");
    let mut test_new = test_init.clone();
    test_new.push_str("\n// 1. Default sampling temperature matches Python v0.1.0 (0.1).\n");
    for i in 0..20 {
        test_new.push_str(&format!(
            "#[test]\nfn regression_case_{i}() {{\n    let actual = {i} + 1;\n    assert_eq!(actual, {});\n}}\n",
            i + 1
        ));
    }

    let changelog_init = "# Changelog\n\n## [0.2.0]\n- Initial release.\n";
    let changelog_new = "# Changelog\n\n## [0.2.1]\n- Lowered default generation temperature from 0.2 to 0.1.\n- Fixed context budgeting and overflow errors.\n- Fixed renderer section counts and validator paragraph boundaries.\n\n## [0.2.0]\n- Initial release.\n";

    let readme_init = "# Commit\n\nInstall v0.2.0 archive.\n";
    let readme_new = "# Commit\n\nInstall v0.2.1 archive.\n\nDownload `commit-v0.2.1`.\n";

    let cargo_toml_init = "[package]\nname = \"commit\"\nversion = \"0.2.0\"\n";
    let cargo_toml_new = "[package]\nname = \"commit\"\nversion = \"0.2.1\"\n";

    let cargo_lock_init = "[[package]]\nname = \"commit\"\nversion = \"0.2.0\"\n";
    let cargo_lock_new = "[[package]]\nname = \"commit\"\nversion = \"0.2.1\"\n";

    let repo = TempRepo::with_files(
        "nine-file-diag",
        &[
            ("CHANGELOG.md", changelog_init),
            ("Cargo.lock", cargo_lock_init),
            ("Cargo.toml", cargo_toml_init),
            ("README.md", readme_init),
            ("src/context/renderer.rs", &renderer_init),
            ("src/generation/model.rs", model_init),
            ("src/generation/prompt.rs", &prompt_init),
            ("src/generation/validator.rs", &validator_init),
            ("tests/generation_contracts.rs", &test_init),
        ],
        "init",
    );
    repo.write_file("CHANGELOG.md", changelog_new);
    repo.write_file("Cargo.lock", cargo_lock_new);
    repo.write_file("Cargo.toml", cargo_toml_new);
    repo.write_file("README.md", readme_new);
    repo.write_file("src/context/renderer.rs", &renderer_new);
    repo.write_file("src/generation/model.rs", model_new);
    repo.write_file("src/generation/prompt.rs", &prompt_new);
    repo.write_file("src/generation/validator.rs", validator_new);
    repo.write_file("tests/generation_contracts.rs", &test_new);
    repo.stage(&[
        "CHANGELOG.md",
        "Cargo.lock",
        "Cargo.toml",
        "README.md",
        "src/context/renderer.rs",
        "src/generation/model.rs",
        "src/generation/prompt.rs",
        "src/generation/validator.rs",
        "tests/generation_contracts.rs",
    ]);
    repo
}

#[test]
fn nine_file_regression_budget_priority_ordering_and_partial_slicing() {
    use commit::context::{
        DEFAULT_CHARS_PER_TOKEN, PreliminaryBudget, compile_context_with_default_estimator,
    };
    use commit::generation::prompt::{build_generation_prompt, estimate_prompt_envelope_tokens};

    let repo = build_nine_file_diagnostic_repo();
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let diff = commit::diff::parse_snapshot_diff(&snap).unwrap();
    let analysis = commit::analysis::analyze_staged_changes(&backend, &snap, &diff);

    // 1. All 9 staged paths captured.
    assert_eq!(snap.manifest.entries.len(), 9);

    // 2. Unified conservative 3 chars/token contract enforced strictly.
    assert_eq!(DEFAULT_CHARS_PER_TOKEN, 3);
    let rules = CommitConventionRules::default();
    let opts = GenerationOptions::default();
    let envelope = estimate_prompt_envelope_tokens(&rules, &opts, snap.manifest.entries.len());
    let budget = PreliminaryBudget::new(6_144, 24_576)
        .with_reservations(384, 384)
        .with_prompt_envelope(envelope)
        .with_limits(Some(16), Some(64));
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();
    assert_eq!(pkg.cost.estimation_method, "approx_chars_ceil_div_3");

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert_eq!(rendered.estimation_method, "approx_chars_ceil_div_3");
    assert!(
        rendered.estimated_tokens <= budget.available_input_tokens(),
        "rendered tokens {} exceeded available budget {}",
        rendered.estimated_tokens,
        budget.available_input_tokens()
    );
    assert!(rendered.byte_len <= budget.max_serialized_bytes);

    // 3. Deterministic priority ordering: source/config/test files precede docs and lockfiles.
    let diff_section = rendered
        .text
        .split("=== DIRECT DIFF EVIDENCE")
        .nth(1)
        .unwrap();
    let pos_prompt = diff_section
        .find("file: M src/generation/prompt.rs")
        .unwrap();
    let pos_renderer = diff_section
        .find("file: M src/context/renderer.rs")
        .unwrap();
    let pos_changelog = diff_section.find("file: M CHANGELOG.md").unwrap();
    let pos_readme = diff_section.find("file: M README.md").unwrap();
    let pos_lock = diff_section.find("file: M Cargo.lock").unwrap();
    assert!(pos_prompt < pos_changelog && pos_prompt < pos_readme && pos_prompt < pos_lock);
    assert!(pos_renderer < pos_changelog && pos_renderer < pos_readme && pos_renderer < pos_lock);
    assert!(pos_changelog < pos_lock && pos_readme < pos_lock);

    // 4. Meaningful implementation additions survive selection (not comment/deletion-only slices).
    let prompt_file = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/generation/prompt.rs")
        .unwrap();
    let prompt_has_add = prompt_file.hunks.iter().any(|h| {
        h.lines.iter().any(|l| {
            l.kind == commit::diff::DiffLineKind::Added
                && String::from_utf8_lossy(&l.bytes).contains("compute_window")
        })
    });
    assert!(
        prompt_has_add,
        "expected prompt.rs selection to retain compute_window addition"
    );

    let validator_file = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/generation/validator.rs")
        .unwrap();
    let validator_has_code = validator_file.hunks.iter().any(|h| {
        h.lines.iter().any(|l| {
            l.kind == commit::diff::DiffLineKind::Added
                && String::from_utf8_lossy(&l.bytes).contains("BREAKING-CHANGE")
        })
    });
    assert!(
        validator_has_code,
        "expected validator.rs selection to retain substantive BREAKING-CHANGE code"
    );

    // 5. Evidence catalog prioritizes source/test IDs ahead of docs/lockfiles and allows 8 citations.
    let built = build_generation_prompt(&pkg, TaskPurpose::PrimaryGenerator, &rules, &opts, &[]);
    let prio_ids = built.evidence_catalog.prioritized_ids();
    let idx_src = prio_ids
        .iter()
        .position(|id| *id == "file:src/generation/prompt.rs")
        .unwrap();
    let idx_doc = prio_ids
        .iter()
        .position(|id| *id == "file:CHANGELOG.md")
        .unwrap();
    let idx_lock = prio_ids
        .iter()
        .position(|id| *id == "file:Cargo.lock")
        .unwrap();
    assert!(idx_src < idx_doc && idx_doc < idx_lock);
    assert!(
        !built
            .user_message
            .contains("summary-only manifest file IDs omitted")
    );
    assert!(
        built.user_message.contains("AST symbol/import IDs omitted"),
        "expected accurate AST omission diagnostic in:\n{}",
        built.user_message
    );
    let schema =
        commit_response_json_schema(&built.evidence_catalog, &rules, MessageStyle::Detailed);
    assert_eq!(schema["properties"]["evidence_ids"]["maxItems"], 8);
    let schema_enum: Vec<&str> = schema["properties"]["evidence_ids"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(schema_enum[0], prio_ids[0]);

    // 6. Validator emits non-blocking advisory when only docs/lockfiles are cited with staged source changes.
    let docs_only_msg = detailed_msg(
        "chore: update release notes",
        "Bump version and document changes.",
        &["Update CHANGELOG.md and Cargo.toml to 0.2.1."],
    );
    let (_, val_docs) = validate_candidate_with_style(
        &docs_only_msg,
        &[
            "file:CHANGELOG.md".to_string(),
            "file:Cargo.lock".to_string(),
        ],
        &built.evidence_catalog,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        val_docs
            .warnings
            .iter()
            .any(|w| w.code == "cited_docs_only_with_source_changes"),
        "expected cited_docs_only_with_source_changes advisory, got {:?}",
        val_docs.warnings
    );
    assert!(!val_docs.needs_revision());
}

#[tokio::test]
async fn shared_planner_selects_hierarchical_when_large_and_single_when_small() {
    use commit::app::plan_generation_strategy;
    use commit::config::{CliOverrides, resolve_effective_config};
    use commit::environment::LocalSystemProbe;
    use commit::hierarchical::ProcessingStrategy;
    use commit::policy::HardSafetyLimits;
    use tokio_util::sync::CancellationToken;

    let eff = resolve_effective_config(
        None,
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    let cancel = CancellationToken::new();

    // Small single-file change fits cleanly in single-pass.
    let small = TempRepo::ds01_calc_fix();
    let small_plan = plan_generation_strategy::<SubprocessGitBackend, OllamaProvider, _>(
        &SubprocessGitBackend,
        None,
        LocalSystemProbe,
        small.path(),
        &eff,
        &cancel,
        fixed_time(),
    )
    .await
    .unwrap();
    assert_eq!(small_plan.strategy, ProcessingStrategy::DirectSinglePass);

    // Large multi-file change recommends HierarchicalSequential.
    let large = TempRepo::ds16a_multi_module();
    let large_plan = plan_generation_strategy::<SubprocessGitBackend, OllamaProvider, _>(
        &SubprocessGitBackend,
        None,
        LocalSystemProbe,
        large.path(),
        &eff,
        &cancel,
        fixed_time(),
    )
    .await
    .unwrap();
    assert_eq!(
        large_plan.strategy,
        ProcessingStrategy::HierarchicalSequential
    );
}

#[test]
fn tui_distinguishes_cited_evidence_from_context_coverage() {
    use commit::generation::{
        CommitMessageCandidate, ContextCoverageSummary, GenerationDiagnostics, GenerationResult,
    };
    use commit::supervisor::OperationState;
    use commit::tui::state::{TuiRepoSummary, TuiScreen, TuiState};
    use commit::tui::theme::TuiTheme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let ev: Vec<String> = cat.ids().take(1).map(ToOwned::to_owned).collect();
    let rules = CommitConventionRules::default();
    let msg = detailed_msg(
        "fix(calc): guard zero divisor",
        "Raise ValueError on zero divisor inside compute_ratio.",
        &["Check b == 0 before division."],
    );
    let (refs, val) =
        validate_candidate_with_style(&msg, &ev, &cat, &rules, &pkg, MessageStyle::Detailed);

    let mut state = TuiState::new(
        TuiRepoSummary::default(),
        commit::policy::ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        Some("test-model".to_string()),
    );
    state.apply_generation_result(GenerationResult {
        operation_id: "cov-tui".to_string(),
        snapshot_fingerprint: "fp".to_string(),
        final_state: OperationState::Completed,
        candidates: vec![CommitMessageCandidate {
            candidate_id: "c0".to_string(),
            message: msg,
            evidence_references: refs,
            validation: val,
            provider_model_id: "test-model".to_string(),
            stage_id: 0,
            usage: None,
            metrics: None,
            is_duplicate_of: None,
            parent_candidate_id: None,
            revision_feedback: None,
            provenance: commit::generation::CandidateProvenance::LlmGenerated,
            quality_approved: true,
            user_edited_text: None,
            review_required: true,
        }],
        failures: Vec::new(),
        diagnostics: GenerationDiagnostics {
            operation_id: "cov-tui".to_string(),
            snapshot_fingerprint: "fp".to_string(),
            estimation_method: "approx_chars_ceil_div_3".to_string(),
            estimated_input_tokens: 120,
            valid_evidence_id_count: cat.len(),
            candidates_requested: 1,
            candidates_generated: 1,
            candidates_failed: 0,
            duplicate_candidates: 0,
            notes: Vec::new(),
            context_coverage: Some(Box::new(ContextCoverageSummary {
                total_files: 9,
                full_files: 4,
                partial_files: 5,
                omitted_files: 0,
                included_hunks: 11,
                omitted_hunks: 24,
                strategy: "SinglePass".to_string(),
                source_files_present: true,
                omission_reasons: vec!["BudgetTokenLimit".to_string()],
                unit_count: None,
                request_count: None,
                primary_files_total: 5,
                primary_files_full: 0,
                primary_files_partial: 5,
                primary_files_omitted: 0,
                omitted_primary_files: Vec::new(),
                planned_partitions: 0,
                analyzed_partitions: 0,
                failed_partitions: 0,
                aggregated_file_summaries: 0,
                batch_count: 0,
                completed_batches: 0,
                failed_batches: 0,
            })),
            profile_recovery: None,
        },
        human_review_required: true,
        checkpoint_retained: false,
    });
    assert_eq!(state.screen, TuiScreen::Review);

    let backend = TestBackend::new(160, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            commit::tui::components::candidates::render(f, f.area(), &state, &TuiTheme::default());
        })
        .unwrap();
    let rendered_buf: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(
        rendered_buf.contains("Cited evidence:"),
        "expected 'Cited evidence:' label in TUI buffer"
    );
    assert!(
        rendered_buf.contains("Context: 9/9 files"),
        "expected context coverage summary in TUI buffer"
    );
    assert!(
        rendered_buf.contains("11 included / 24 omitted"),
        "expected hunk omission summary in TUI buffer"
    );
    assert!(
        rendered_buf.contains("Strategy: SinglePass"),
        "expected strategy label in TUI buffer"
    );
    assert!(
        rendered_buf.contains("Reasons: BudgetTokenLimit"),
        "expected omission reasons in TUI buffer"
    );
}

#[test]
fn context_coverage_exposes_omission_reasons_and_hierarchical_counts() {
    use commit::generation::ContextCoverageSummary;
    use commit::tui::state::{TuiRepoSummary, TuiState};
    use commit::tui::theme::TuiTheme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    // Single-pass package with omitted hunks captures exact ExclusionReason names.
    let repo = build_nine_file_diagnostic_repo();
    let pkg = compile_balanced_context(repo.path());
    let summary = ContextCoverageSummary::from_context_package(&pkg, "SinglePass");
    assert_eq!(summary.total_files, 9);
    assert_eq!(summary.strategy, "SinglePass");
    assert!(summary.source_files_present);
    if summary.omitted_hunks > 0 {
        assert!(!summary.omission_reasons.is_empty());
    }

    // Hierarchical coverage renders Units & Requests cleanly alongside Cited evidence.
    let mut state = TuiState::new(
        TuiRepoSummary::default(),
        commit::policy::ResourceProfile::Quality,
        "ConventionalCommits".to_string(),
        1,
        Some("qwen2.5-coder:3b".to_string()),
    );
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let msg = detailed_msg(
        "feat: tighten context budgeting",
        "Align estimator contract and preserve implementation hunks.",
        &["Update compiler partial-hunk selection to keep declarations."],
    );
    let (refs, val) = validate_candidate_with_style(
        &msg,
        &["file:src/context/renderer.rs".to_string()],
        &cat,
        &CommitConventionRules::default(),
        &pkg,
        MessageStyle::Detailed,
    );
    state.apply_generation_result(commit::generation::GenerationResult {
        operation_id: "hier-cov".to_string(),
        snapshot_fingerprint: "fp".to_string(),
        final_state: commit::supervisor::OperationState::Completed,
        candidates: vec![commit::generation::CommitMessageCandidate {
            candidate_id: "h0".to_string(),
            message: msg,
            evidence_references: refs,
            validation: val,
            provider_model_id: "qwen2.5-coder:3b".to_string(),
            stage_id: 15,
            usage: None,
            metrics: None,
            is_duplicate_of: None,
            parent_candidate_id: None,
            revision_feedback: None,
            provenance: commit::generation::CandidateProvenance::LlmGenerated,
            quality_approved: true,
            user_edited_text: None,
            review_required: true,
        }],
        failures: Vec::new(),
        diagnostics: commit::generation::GenerationDiagnostics {
            operation_id: "hier-cov".to_string(),
            snapshot_fingerprint: "fp".to_string(),
            estimation_method: "approx_chars_ceil_div_3".to_string(),
            estimated_input_tokens: 1_200,
            valid_evidence_id_count: 15,
            candidates_requested: 1,
            candidates_generated: 1,
            candidates_failed: 0,
            duplicate_candidates: 0,
            notes: Vec::new(),
            context_coverage: Some(Box::new(ContextCoverageSummary {
                total_files: 24,
                full_files: 24,
                partial_files: 0,
                omitted_files: 0,
                included_hunks: 82,
                omitted_hunks: 0,
                strategy: "HierarchicalSequential".to_string(),
                source_files_present: true,
                omission_reasons: Vec::new(),
                unit_count: Some(15),
                request_count: Some(16),
                primary_files_total: 16,
                primary_files_full: 16,
                primary_files_partial: 0,
                primary_files_omitted: 0,
                omitted_primary_files: Vec::new(),
                planned_partitions: 0,
                analyzed_partitions: 0,
                failed_partitions: 0,
                aggregated_file_summaries: 0,
                batch_count: 0,
                completed_batches: 0,
                failed_batches: 0,
            })),
            profile_recovery: None,
        },
        human_review_required: true,
        checkpoint_retained: false,
    });
    let backend = TestBackend::new(220, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            commit::tui::components::candidates::render(f, f.area(), &state, &TuiTheme::default());
        })
        .unwrap();
    let buf: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(buf.contains("Strategy: HierarchicalSequential"));
    assert!(buf.contains("Units: 15 | Requests: 16"));
    assert!(buf.contains("Cited evidence:"));
}

#[tokio::test]
async fn case_b_large_multi_module_snapshot_planner_and_profile_limits() {
    use commit::app::plan_generation_strategy;
    use commit::config::{CliOverrides, resolve_effective_config};
    use commit::environment::LocalSystemProbe;
    use commit::hierarchical::{
        HierarchicalBudgetLimits, ProcessingStrategy, build_analysis_unit_plan,
        compatible_profiles_for_units,
    };
    use commit::policy::{HardSafetyLimits, ResourcePressureLevel, ResourceProfile};
    use tokio_util::sync::CancellationToken;

    // 24 staged files across 15 distinct directories so Balanced (max 12) rejects cleanly
    // and Quality (max 20) covers every unit without silent truncation.
    let mut init_files = Vec::new();
    let mut new_files = Vec::new();
    for i in 0..16 {
        let path = format!("src/mod_{i:02}/lib.rs");
        let old_src = format!(
            "pub fn run_{i}(x: u64) -> u64 {{ x + {i} }}\n{}",
            (0..35)
                .map(|j| format!("pub fn pad_{i}_{j}() -> usize {{ {j} }}\n"))
                .collect::<String>()
        );
        let new_src = old_src.replace(
            &format!("pub fn run_{i}(x: u64) -> u64 {{ x + {i} }}"),
            &format!("pub fn run_{i}(x: u64) -> Result<u64, String> {{ if x == 0 {{ return Err(\"zero\".into()); }} Ok(x + {i}) }}"),
        );
        init_files.push((path.clone(), old_src));
        new_files.push((path, new_src));
    }
    for i in 0..8 {
        let path = format!("tests/test_{i:02}.rs");
        init_files.push((path.clone(), "#[test]\nfn old() {}\n".to_string()));
        new_files.push((
            path,
            format!("#[test]\nfn checks_mod_{i}() {{ assert_eq!({i}, {i}); }}\n"),
        ));
    }
    let borrowed: Vec<(&str, &str)> = init_files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let repo = TempRepo::with_files("case-b-24-files", &borrowed, "init");
    let stage_paths: Vec<&str> = new_files.iter().map(|(p, _)| p.as_str()).collect();
    for (p, c) in &new_files {
        repo.write_file(p, c);
    }
    repo.stage(&stage_paths);

    let eff = resolve_effective_config(
        None,
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    let plan = plan_generation_strategy::<SubprocessGitBackend, OllamaProvider, _>(
        &SubprocessGitBackend,
        None,
        LocalSystemProbe,
        repo.path(),
        &eff,
        &CancellationToken::new(),
        fixed_time(),
    )
    .await
    .unwrap();
    assert_eq!(plan.staged_file_count, 24);
    assert_eq!(plan.strategy, ProcessingStrategy::HierarchicalSequential);
    assert!(plan.analysis_unit_count > 12);

    // Balanced (max 12) reports omission & offers Quality dynamically when compatible.
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let diff = commit::diff::parse_snapshot_diff(&snap).unwrap();
    let analysis = commit::analysis::analyze_staged_changes(&backend, &snap, &diff);
    let bal_units = build_analysis_unit_plan(
        &snap,
        &diff,
        &analysis,
        &HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced),
    );
    assert!(bal_units.units.len() > 12);
    let alts = compatible_profiles_for_units(
        bal_units.units.len(),
        ResourcePressureLevel::Normal,
        ResourceProfile::Balanced,
    );
    if bal_units.units.len() <= 20 {
        assert_eq!(alts.len(), 1);
        assert_eq!(alts[0].profile, ResourceProfile::Quality);
    } else {
        assert!(alts.is_empty());
    }
}

#[test]
fn audit_canonical_validator_blocks_redundancy_and_relationship_noise() {
    let repo = TempRepo::ds01_calc_fix();
    let pkg = compile_balanced_context(repo.path());
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();

    // Redundant `feat: ... new feature ...` must trigger blocking `subject_repeats_type` in single-pass too.
    let feat_redundant = detailed_msg(
        "feat: add new feature for calculator error handling",
        "Add explicit error checks when dividing by zero.",
        &["Raise ValueError on zero divisor inside divide"],
    );
    let (_, v_feat) = validate_candidate_with_style(
        &feat_redundant,
        &[],
        &cat,
        &rules,
        &pkg,
        MessageStyle::Detailed,
    );
    assert!(
        v_feat
            .warnings
            .iter()
            .any(|w| w.code == "subject_repeats_type")
    );
    assert!(v_feat.is_acceptable());
    assert!(v_feat.needs_revision());
    assert_eq!(v_feat.quality_gate_status(), "RevisionSuggested");

    // Heuristic relationship metadata leaked into commit bullets must be blocked canonically.
    let rel_noise = detailed_msg(
        "fix: reject zero divisor in calculator",
        "Prevent division by zero during ratio computation.",
        &["Shared Changed Symbol: src/app/mod.rs <-> src/context/compiler.rs"],
    );
    let (_, v_rel) =
        validate_candidate_with_style(&rel_noise, &[], &cat, &rules, &pkg, MessageStyle::Detailed);
    assert!(
        v_rel
            .warnings
            .iter()
            .any(|w| w.code == "relationship_noise_in_body")
    );
    assert!(v_rel.needs_revision());
}

#[test]
fn audit_evaluate_final_policy_no_double_subtraction_and_gpu_temp_nan() {
    use commit::policy::{
        EffectivePolicyInputs, ExecutionDisposition, FinalPolicyInput, ModelExecutionRequirements,
        PolicyPreferences, evaluate_final_policy, evaluate_preliminary_policy,
    };

    // 1. Model with 32k context on Balanced (6144 input + 384 out + 384 margin) must NOT
    //    double-subtract reservations from `max_estimated_input_tokens`.
    let inputs = EffectivePolicyInputs::default();
    let assess = make_gpu_assessment(Some(8_000), Some(8_000), Vec::new(), Some(55.0));
    let cost = commit::context::ContextCost {
        estimated_input_tokens: 5_800,
        estimated_serialized_bytes: 17_400,
        estimation_method: "approx".to_string(),
        effective_input_token_budget: 6_144,
        effective_byte_budget: 24_576,
        reserved_output_tokens: 384,
        safety_margin_tokens: 384,
        is_within_token_budget: true,
        is_within_byte_budget: true,
        actual_provider_input_tokens: None,
        actual_provider_output_tokens: None,
    };
    let final_pol = evaluate_final_policy(&FinalPolicyInput {
        inputs: &inputs,
        assessment: &assess,
        context_cost: &cost,
        model_requirements: &ModelExecutionRequirements {
            model_id: "m-32k".to_string(),
            configured_context_length: Some(32_768),
            architecture_context_length: Some(32_768),
            runtime_context_length: Some(32_768),
            weight_size_bytes: None,
            supports_streaming: true,
        },
        now: fixed_time(),
    });
    assert_eq!(final_pol.effective_input_context_budget, 6_144);
    assert_ne!(final_pol.disposition, ExecutionDisposition::Reduce);

    // 2. Non-finite `gpu_temp_stop_c = NaN` in repo config must be rejected (cannot disable thermal stop).
    let nan_inputs = EffectivePolicyInputs {
        repo_prefs: PolicyPreferences {
            gpu_temp_stop_c: Some(f64::NAN),
            ..Default::default()
        },
        ..Default::default()
    };
    let hot_assess = make_gpu_assessment(Some(500), Some(8_000), Vec::new(), Some(95.0));
    let prelim = evaluate_preliminary_policy(&nan_inputs, &hot_assess, fixed_time());
    assert_eq!(
        prelim.pressure_level,
        commit::policy::ResourcePressureLevel::Critical
    );
    assert!(
        prelim
            .warnings
            .iter()
            .any(|w| w.contains("gpu_temp_stop_c") && w.contains("finite"))
    );

    // 3. Build/dependency `.txt` files must be tier 0 (not documentation).
    assert_eq!(
        commit::context::path_str_content_rank("requirements.txt"),
        0
    );
    assert_eq!(commit::context::path_str_content_rank("CMakeLists.txt"), 0);
    assert_eq!(commit::context::path_str_content_rank("docs/notes.txt"), 1);
}

#[test]
fn provenance_aware_internal_metadata_leak_rejects_ungrounded_and_allows_staged_symbol() {
    use commit::generation::model::QUALITY_GATE_BLOCKING_WARNING_CODES;
    use commit::generation::validator::find_internal_metadata_leak;

    assert!(QUALITY_GATE_BLOCKING_WARNING_CODES.contains(&"internal_metadata_leak"));

    // Fixture A: ordinary repo without any internal Commit metadata identifiers.
    let repo_a = build_nine_file_diagnostic_repo();
    let pkg_a = compile_balanced_context(repo_a.path());
    let cat_a = EvidenceCatalog::from_context_package(&pkg_a);

    assert_eq!(
        find_internal_metadata_leak("feat(core): improve SYNTACTIC_AST handling", &pkg_a),
        Some("SYNTACTIC_AST".to_string())
    );
    assert_eq!(
        find_internal_metadata_leak("fix: cite sym:src/a.rs:new:foo:1 in summary", &pkg_a),
        Some("sym:src/a.rs:new:foo:1".to_string())
    );
    assert_eq!(
        find_internal_metadata_leak("refactor: merge part:abc1234567#0 changes", &pkg_a),
        Some("part:abc1234567#0".to_string())
    );

    let leaky_msg = detailed_msg(
        "feat(core): improve SYNTACTIC_AST and update limits",
        "Adjust configuration limits and SYNTACTIC_AST handling.",
        &["Update configuration thresholds."],
    );
    let (_refs, leaky_val) = validate_candidate_with_style(
        &leaky_msg,
        &["file:src/context/renderer.rs".to_string()],
        &cat_a,
        &CommitConventionRules::default(),
        &pkg_a,
        MessageStyle::Detailed,
    );
    assert!(
        leaky_val
            .warnings
            .iter()
            .any(|w| w.code == "internal_metadata_leak"),
        "expected internal_metadata_leak warning, got: {:?}",
        leaky_val.warnings
    );

    // Fixture B: repo that genuinely defines `DirectDiff` in staged code.
    let repo_b = TempRepo::empty("meta_leak_grounded");
    std::fs::create_dir_all(repo_b.path().join("src")).unwrap();
    std::fs::write(
        repo_b.path().join("src/evidence.rs"),
        "pub enum EvidenceKind { Other }\n",
    )
    .unwrap();
    common::git(repo_b.path(), &["add", "."]);
    common::git(repo_b.path(), &["commit", "-m", "init"]);
    std::fs::write(
        repo_b.path().join("src/evidence.rs"),
        "pub enum EvidenceKind { DirectDiff, Other }\n",
    )
    .unwrap();
    common::git(repo_b.path(), &["add", "."]);

    let pkg_b = compile_balanced_context(repo_b.path());
    assert_eq!(
        find_internal_metadata_leak("refactor: simplify DirectDiff enum variant", &pkg_b),
        None,
        "must not flag DirectDiff when it genuinely appears in staged evidence"
    );
    assert_eq!(
        find_internal_metadata_leak("refactor: simplify SYNTACTIC_AST enum variant", &pkg_b),
        Some("SYNTACTIC_AST".to_string()),
        "still flags ungrounded SYNTACTIC_AST even when DirectDiff is grounded"
    );
}
