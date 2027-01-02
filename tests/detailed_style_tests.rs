//! M5.5.1 regression tests for Detailed (default) and Concise commit-message styles.

use commit::analysis::analyze_staged_changes;
use commit::context::{PreliminaryBudget, compile_context_with_default_estimator};
use commit::diff::parse_snapshot_diff;
use commit::environment::{CommandOutput, ProbeError, ResourceMonitor, SystemProbe};
use commit::generation::{
    CommitConventionRules, CommitMessage, CommitMessageBody, CommitMessageFooter, EvidenceCatalog,
    GenerationOptions, GenerationRequest, MessageStyle, ValidationStatus, build_generation_prompt,
    generate_candidates, parse_candidate_response, validate_candidate,
    validate_candidate_with_style,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::policy::ResourceProfile;
use commit::provider::{AiProvider, OllamaProvider};
use commit::routing::{TaskPurpose, TaskRequirements};
use commit::supervisor::{ExecutionControls, ExecutionSupervisor, SupervisorConfig};
use commit::tui::input::{UiAction, map_key_event};
use commit::tui::state::{TuiRepoSummary, TuiScreen, TuiState};
use commit::tui::theme::TuiTheme;
use commit::tui::ui::render_app;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn make_repo(prefix: &str, files: &[(&str, &str)]) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m5_5_1_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test User"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "initial"]);

    for (rel, content) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    run_git(&dir, &["add", "."]);
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn compile_pkg(dir: &Path) -> commit::context::ContextPackage {
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);
    compile_context_with_default_estimator(
        &snap,
        &diff,
        &analysis,
        &PreliminaryBudget::new(4000, 16_000),
    )
    .unwrap()
}

#[test]
fn test_detailed_prompt_instructions_and_concise_separation() {
    let dir = make_repo(
        "prompt_style",
        &[(
            "src/lib.rs",
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )],
    );
    let pkg = compile_pkg(&dir);
    let rules = CommitConventionRules::default();

    // Default options use Detailed style.
    let default_opts = GenerationOptions::default();
    assert_eq!(default_opts.message_style, MessageStyle::Detailed);

    let detailed = build_generation_prompt(
        &pkg,
        TaskPurpose::PrimaryGenerator,
        &rules,
        &default_opts,
        &[],
    );
    assert!(detailed.system_message.contains("DETAILED"));
    assert!(detailed.system_message.contains("ALL REQUIRED"));
    assert!(detailed.system_message.contains("overview"));
    assert!(detailed.system_message.contains("bullets"));
    assert!(
        detailed
            .system_message
            .contains("DirectDiff is authoritative")
    );
    assert!(detailed.system_message.contains("UNTRUSTED DATA"));
    assert!(detailed.user_message.contains("message_style: Detailed"));
    assert!(detailed.user_message.contains("example_json:"));

    let detailed_schema = commit::generation::prompt::commit_response_json_schema(
        &detailed.evidence_catalog,
        &rules,
        MessageStyle::Detailed,
    );
    assert_eq!(detailed_schema["properties"]["overview"]["type"], "string");
    assert_eq!(detailed_schema["properties"]["bullets"]["type"], "array");
    assert_eq!(detailed_schema["properties"]["bullets"]["minItems"], 1);
    assert_eq!(detailed_schema["properties"]["bullets"]["maxItems"], 4);
    assert_eq!(detailed_schema["properties"]["evidence_ids"]["maxItems"], 8);
    assert_eq!(detailed_schema["properties"]["type"]["type"], "string");
    assert!(detailed_schema["properties"]["type"]["enum"].is_array());
    // M3.8: ConventionalCommits schema omits `scope` because the application owns scope deterministically.
    assert!(detailed_schema["properties"].get("scope").is_none());
    assert!(
        !detailed_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "scope")
    );
    assert_eq!(detailed_schema["properties"]["breaking"]["type"], "boolean");
    assert_eq!(detailed_schema["properties"]["title"]["type"], "string");
    assert!(detailed_schema["properties"].get("description").is_none());
    assert!(detailed_schema["properties"].get("subject").is_none());

    // Custom convention still uses single `subject` field.
    let custom_rules = CommitConventionRules {
        convention: commit::generation::CommitConvention::Custom,
        ..Default::default()
    };
    let custom_schema = commit::generation::prompt::commit_response_json_schema(
        &detailed.evidence_catalog,
        &custom_rules,
        MessageStyle::Detailed,
    );
    assert_eq!(custom_schema["properties"]["subject"]["type"], "string");
    assert!(custom_schema["properties"].get("type").is_none());

    let concise_opts = GenerationOptions {
        message_style: MessageStyle::Concise,
        ..Default::default()
    };
    let concise = build_generation_prompt(
        &pkg,
        TaskPurpose::PrimaryGenerator,
        &rules,
        &concise_opts,
        &[],
    );
    assert!(concise.system_message.contains("Concise style"));
    assert!(concise.user_message.contains("message_style: Concise"));
    let concise_schema = commit::generation::prompt::commit_response_json_schema(
        &concise.evidence_catalog,
        &rules,
        MessageStyle::Concise,
    );
    assert!(concise_schema["properties"]["body"]["type"].is_array());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_detailed_message_parsing_and_json_retention() {
    let raw = r#"{
  "subject": "feat(auth): add session token validation and expiry checks",
  "body": "Add explicit token validation so expired or malformed credentials are rejected early.\n\n- Validate token signature and expiration timestamp before dispatch.\n- Return structured authentication errors without leaking raw tokens.\n- Document token renewal expectations for CLI callers.",
  "footers": [],
  "evidence_ids": ["file:src/lib.rs"]
}"#;
    let parsed = parse_candidate_response(raw).unwrap();
    let body = parsed.message.body.as_ref().expect("body retained");
    assert_eq!(body.paragraphs.len(), 2);
    assert!(body.paragraphs[0].starts_with("Add explicit token validation"));
    assert!(body.paragraphs[1].contains("- Validate token signature"));

    let plain = parsed.message.format_plain();
    assert!(plain.contains("\n\nAdd explicit token validation"));
    assert!(plain.contains("\n\n- Validate token signature"));

    let json = serde_json::to_value(&parsed.message).unwrap();
    assert_eq!(json["body"]["paragraphs"].as_array().unwrap().len(), 2);

    // Structured Detailed `{ overview, bullets }` format parses into identical layout.
    let structured = r#"{
  "subject": "feat(auth): validate session tokens",
  "overview": "Reject expired or malformed tokens before dispatch.",
  "bullets": ["Verify signature and expiration timestamp.", "- Return structured auth errors."],
  "footers": [],
  "evidence_ids": ["file:src/lib.rs"]
}"#;
    let parsed_s = parse_candidate_response(structured).unwrap();
    let plain_s = parsed_s.message.format_plain();
    assert!(plain_s.contains("\n\nReject expired or malformed tokens"));
    assert!(plain_s.contains(
        "\n\n- Verify signature and expiration timestamp.\n- Return structured auth errors."
    ));

    // Schema-enforced `{ type, scope, breaking, title }` (plus legacy `description`) assembles cleanly.
    let cc_title = r#"{
  "type": "feat",
  "scope": "hierarchical",
  "breaking": false,
  "title": "add compact hierarchical diff analysis",
  "overview": "Partition large staged diffs sequentially within Balanced limits.",
  "bullets": ["Add compact group summary schema."],
  "footers": [],
  "evidence_ids": ["file:src/lib.rs"]
}"#;
    assert_eq!(
        parse_candidate_response(cc_title).unwrap().message.subject,
        "feat(hierarchical): add compact hierarchical diff analysis"
    );

    let cc_json = r#"{
  "type": "fix",
  "scope": "(parser)",
  "breaking": false,
  "description": "fix(parser): sanitize escapes and avoid truncation",
  "overview": "Handle invalid escapes and keep JSON output compact.",
  "bullets": ["Strip duplicate type prefixes.", "Cap array lengths in JSON schema."],
  "footers": [],
  "evidence_ids": ["file:src/lib.rs"]
}"#;
    let parsed_cc = parse_candidate_response(cc_json).unwrap();
    assert_eq!(
        parsed_cc.message.subject,
        "fix(parser): sanitize escapes and avoid truncation"
    );

    let cc_null_scope = r#"{
  "type": "feat",
  "scope": null,
  "breaking": true,
  "description": "feat: http: add retry support",
  "overview": "Retry transient requests with breaking API option.",
  "bullets": ["Add retry loop with backoff."],
  "footers": [],
  "evidence_ids": []
}"#;
    let parsed_null = parse_candidate_response(cc_null_scope).unwrap();
    assert_eq!(
        parsed_null.message.subject,
        "feat!: http: add retry support"
    );

    let legacy_dup = r#"{
  "subject": "fix: fix: avoid double prefix",
  "body": null,
  "footers": [],
  "evidence_ids": []
}"#;
    assert_eq!(
        parse_candidate_response(legacy_dup)
            .unwrap()
            .message
            .subject,
        "fix: avoid double prefix"
    );
}

#[test]
fn test_detailed_validation_rules_and_edge_cases() {
    let dir = make_repo(
        "validation_style",
        &[
            (
                "src/parser.rs",
                "pub fn parse(s: &str) -> bool { !s.is_empty() }\n",
            ),
            ("src/cli.rs", "pub fn run() -> i32 { 0 }\n"),
        ],
    );
    let pkg = compile_pkg(&dir);
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let rules = CommitConventionRules::default();
    let ev = vec!["file:src/parser.rs".to_string()];

    // 1. Missing body -> hard Error under Detailed.
    let no_body = CommitMessage {
        subject: "feat(parser): reject empty input strings".to_string(),
        body: None,
        footers: Vec::new(),
    };
    let (_, val_no_body) = validate_candidate(&no_body, &ev, &cat, &rules, &pkg);
    assert_eq!(val_no_body.status, ValidationStatus::Invalid);
    assert!(val_no_body.issues.iter().any(|i| i.code == "missing_body"));
    assert!(val_no_body.review_required);

    // 2. Concise accepts missing body cleanly.
    let (_, val_concise) =
        validate_candidate_with_style(&no_body, &ev, &cat, &rules, &pkg, MessageStyle::Concise);
    assert_eq!(val_concise.status, ValidationStatus::Valid);

    // 3. Missing overview paragraph (starts straight with bullets) -> warning.
    let no_overview = CommitMessage {
        subject: "feat(parser): reject empty input strings".to_string(),
        body: CommitMessageBody::from_raw_text("- Return false for empty input.\n- Add CLI stub."),
        footers: Vec::new(),
    };
    let (_, val_no_ov) = validate_candidate(&no_overview, &ev, &cat, &rules, &pkg);
    assert_eq!(val_no_ov.status, ValidationStatus::ValidWithWarnings);
    assert!(
        val_no_ov
            .warnings
            .iter()
            .any(|w| w.code == "missing_overview_paragraph")
    );

    // 4. Missing bullet list -> warning.
    let no_bullets = CommitMessage {
        subject: "feat(parser): reject empty input strings".to_string(),
        body: CommitMessageBody::from_raw_text(
            "Reject empty strings before handing input downstream.",
        ),
        footers: Vec::new(),
    };
    let (_, val_no_bul) = validate_candidate(&no_bullets, &ev, &cat, &rules, &pkg);
    assert_eq!(val_no_bul.status, ValidationStatus::ValidWithWarnings);
    assert!(
        val_no_bul
            .warnings
            .iter()
            .any(|w| w.code == "missing_bullet_list")
    );

    // 5. Filename-only bullet list -> warning.
    let filenames_only = CommitMessage {
        subject: "feat: update parser and cli modules".to_string(),
        body: CommitMessageBody::from_raw_text(
            "Update multiple source modules.\n\n- src/parser.rs\n- src/cli.rs",
        ),
        footers: Vec::new(),
    };
    let (_, val_fn) = validate_candidate(&filenames_only, &ev, &cat, &rules, &pkg);
    assert!(
        val_fn
            .warnings
            .iter()
            .any(|w| w.code == "filename_only_body")
    );

    // 6. Overview repeating subject verbatim -> warning.
    let dup_ov = CommitMessage {
        subject: "feat(parser): reject empty input strings".to_string(),
        body: CommitMessageBody::from_raw_text(
            "reject empty input strings\n\n- Check input emptiness before returning true.",
        ),
        footers: Vec::new(),
    };
    let (_, val_dup) = validate_candidate(&dup_ov, &ev, &cat, &rules, &pkg);
    assert!(
        val_dup
            .warnings
            .iter()
            .any(|w| w.code == "overview_repeats_subject")
    );

    // 7. Breaking-change footer triggers human-review advisory warning.
    let breaking = CommitMessage {
        subject: "feat(parser)!: change parse return type".to_string(),
        body: CommitMessageBody::from_raw_text(
            "Update parser behavior for empty inputs.\n\n- Return a boolean status directly from parse.",
        ),
        footers: vec![CommitMessageFooter {
            token: "BREAKING CHANGE".to_string(),
            separator: ": ".to_string(),
            value: "parse now returns bool instead of Option".to_string(),
        }],
    };
    let (_, val_brk) = validate_candidate(&breaking, &ev, &cat, &rules, &pkg);
    assert!(
        val_brk
            .warnings
            .iter()
            .any(|w| w.code == "breaking_change_requires_review")
    );

    // 8. Unsupported claim warning (no invented test results).
    let claim = CommitMessage {
        subject: "feat(parser): reject empty input strings".to_string(),
        body: CommitMessageBody::from_raw_text(
            "Reject empty input safely; all tests pass.\n\n- Return false on empty input.",
        ),
        footers: Vec::new(),
    };
    let (_, val_claim) = validate_candidate(&claim, &ev, &cat, &rules, &pkg);
    assert!(
        val_claim
            .warnings
            .iter()
            .any(|w| w.code == "unsupported_test_claim")
    );

    // 9. Multi-area and single-change valid Detailed messages pass cleanly.
    let multi = CommitMessage {
        subject: "feat: add empty-input check and cli entrypoint".to_string(),
        body: CommitMessageBody::from_raw_text(
            "Add initial parsing validation alongside a runnable CLI stub.\n\n- Reject empty strings in the parser helper.\n- Add a CLI run entrypoint returning exit code 0.",
        ),
        footers: Vec::new(),
    };
    let (_, val_multi) = validate_candidate(&multi, &ev, &cat, &rules, &pkg);
    assert_eq!(val_multi.status, ValidationStatus::Valid);
    assert!(val_multi.issues.is_empty());
    assert!(val_multi.warnings.is_empty());

    // 10. Invalid Conventional Commit subject -> hard Error.
    let bad_subj = CommitMessage {
        subject: "Updated parser behavior".to_string(),
        body: multi.body.clone(),
        footers: Vec::new(),
    };
    let (_, val_bad) = validate_candidate(&bad_subj, &ev, &cat, &rules, &pkg);
    assert_eq!(val_bad.status, ValidationStatus::Invalid);
    assert!(!val_bad.convention_compliant);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_tui_long_body_wrapping_scrolling_and_full_clipboard_output() {
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)
        ),
        UiAction::ScrollDetailDown
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)
        ),
        UiAction::ScrollDetailUp
    );

    let body_text = (1..=12)
        .map(|i| format!("- Implementation change #{i} explaining concrete behavior clearly."))
        .collect::<Vec<_>>()
        .join("\n");
    let full_body =
        format!("Overview paragraph describing the overall purpose of the changes.\n\n{body_text}");
    let msg = CommitMessage {
        subject: "feat(core): add detailed multi-area implementation".to_string(),
        body: CommitMessageBody::from_raw_text(&full_body),
        footers: vec![CommitMessageFooter {
            token: "BREAKING CHANGE".to_string(),
            separator: ": ".to_string(),
            value: "legacy config flag removed".to_string(),
        }],
    };
    let plain = msg.format_plain();
    assert!(plain.contains("Overview paragraph"));
    assert!(plain.contains("Implementation change #12"));
    assert!(plain.contains("BREAKING CHANGE: legacy config flag removed"));

    let mut state = TuiState::new(
        TuiRepoSummary {
            repo_label: "demo".to_string(),
            head_label: "main".to_string(),
            staged_files: 2,
            additions: 40,
            deletions: 5,
            hunks: 2,
            storage_mode: "in-memory".to_string(),
            is_git_repo: true,
            repo_identity_fingerprint: Some("rfp".to_string()),
            snapshot_fingerprint: Some("sfp".to_string()),
            file_previews: vec!["M  src/lib.rs".to_string()],
        },
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        Some("qwen2.5-coder:3b".to_string()),
    );
    state.screen = TuiScreen::Review;
    state.candidates = vec![commit::generation::CommitMessageCandidate {
        candidate_id: "c0".to_string(),
        message: msg,
        evidence_references: Vec::new(),
        validation: commit::generation::CandidateValidation {
            status: ValidationStatus::Valid,
            convention_compliant: true,
            issues: Vec::new(),
            warnings: Vec::new(),
            review_required: true,
            verified_evidence_count: 1,
            direct_diff_evidence_count: 1,
            partial_diff_evidence_count: 0,
            manifest_summary_only_evidence_count: 0,
            hierarchical_summary_evidence_count: 0,
            unknown_evidence_ids: Vec::new(),
        },
        provider_model_id: "qwen2.5-coder:3b".to_string(),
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
    }];

    assert_eq!(
        state.format_selected_message().as_deref(),
        Some(plain.as_str())
    );

    let theme = TuiTheme::default();
    let mut term = Terminal::new(TestBackend::new(90, 14)).unwrap();
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let top_text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(top_text.contains("Overview paragraph"));

    state.scroll_detail_down(26);
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let scrolled_text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(scrolled_text.contains("BREAKING CHANGE"));
    assert!(scrolled_text.contains("change #12"));
}

#[test]
fn test_body_line_wrapping_preserves_bullets_and_clears_wrap_warning() {
    let mut body = CommitMessageBody::from_raw_text(
        "Add headless application workflow composition and CLI output formatting for snapshot, models, and doctor commands.\n\n- Implement run_models to list available local models without loading or downloading anything automatically.\n- Preserve https://example.com/very/long/unbreakable/url/that/must/not/be/split/mid/token/here intact.",
    )
    .unwrap();
    body.wrap_lines(72);
    let lines: Vec<&str> = body.paragraphs.iter().flat_map(|p| p.lines()).collect();
    assert!(lines[0].chars().count() <= 72);
    assert!(lines[1].chars().count() <= 72);
    let bullet_cont = lines
        .iter()
        .position(|l| l.starts_with("- Implement run_models"))
        .expect("bullet line retained");
    assert!(
        lines[bullet_cont + 1].starts_with("  "),
        "expected 2-space hanging indent on wrapped bullet line, got {:?}",
        lines[bullet_cont + 1]
    );
    assert!(lines.iter().any(|l| l.contains(
        "https://example.com/very/long/unbreakable/url/that/must/not/be/split/mid/token/here"
    )));
}

#[derive(Clone)]
struct SimpleProbe;
impl SystemProbe for SimpleProbe {
    fn os_name(&self) -> String {
        "linux".to_string()
    }
    fn os_arch(&self) -> String {
        "x86_64".to_string()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        Some(4)
    }
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if path == "/proc/meminfo" {
            Ok("MemTotal: 16384000 kB\nMemAvailable: 8192000 kB\n".to_string())
        } else {
            Err(ProbeError::NotFound)
        }
    }
    async fn run_command(
        &self,
        _p: &str,
        _a: &[&str],
        _t: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        Err(ProbeError::NotFound)
    }
}

#[tokio::test]
#[ignore = "optional real-Ollama Detailed style test using already-installed qwen2.5-coder:3b"]
async fn test_optional_real_ollama_detailed_qwen25_coder_3b() {
    let provider = OllamaProvider::new_default().expect("loopback ollama");
    let cancel = CancellationToken::new();
    let Ok(health) = provider.health_check(&cancel).await else {
        eprintln!("skipping: local Ollama unavailable");
        return;
    };
    if !health.available {
        return;
    }
    let dir = make_repo(
        "real_detailed",
        &[
            (
                "src/parser.rs",
                "pub fn parse_positive(raw: &str) -> Result<u32, &'static str> {\n    let trimmed = raw.trim();\n    if trimmed.is_empty() {\n        return Err(\"input is empty\");\n    }\n    let val: u32 = trimmed.parse().map_err(|_| \"invalid integer\")?;\n    if val == 0 {\n        return Err(\"value must be greater than zero\");\n    }\n    Ok(val)\n}\n",
            ),
            (
                "src/cli.rs",
                "use crate::parser::parse_positive;\n\npub fn run_arg(arg: &str) -> i32 {\n    match parse_positive(arg) {\n        Ok(v) => v as i32,\n        Err(_) => 1,\n    }\n}\n",
            ),
        ],
    );
    let mut cfg =
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator));
    cfg.routing_preferences.pinned_model = Some("qwen2.5-coder:3b".to_string());
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider,
        ResourceMonitor::new(SimpleProbe),
        None,
        cfg,
    );
    let req = GenerationRequest {
        operation_id: "op-detailed-smoke".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(), // Detailed by default
        task_requirements: TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
    };
    let res = generate_candidates(
        &sup,
        &dir,
        &req,
        &ExecutionControls::new(),
        None,
        SystemTime::now(),
    )
    .await;
    assert_eq!(res.candidates.len(), 1, "failures: {:?}", res.failures);
    let cand = &res.candidates[0];
    let plain = cand.message.format_plain();
    eprintln!(
        "=== REAL qwen2.5-coder:3b OUTPUT ===\n{plain}\n=== VALIDATION: {:?} ===",
        cand.validation
    );
    assert!(cand.message.body.is_some());
    assert!(plain.contains("\n\n"));
    let _ = fs::remove_dir_all(&dir);
}
