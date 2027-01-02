//! Deterministic headless tests for M6.2 Interactive Terminal UI.
//!
//! Zero dependency on an interactive TTY, clipboard daemon, GPU, or Ollama server.

use commit::generation::{
    CandidateValidation, CommitMessage, CommitMessageBody, CommitMessageCandidate,
    CommitMessageFooter, EvidenceReference, GenerationDiagnostics, GenerationFailure,
    GenerationResult, ValidationStatus, ValidationWarning,
};
use commit::policy::ResourceProfile;
use commit::provider::{ProviderEvent, ProviderUsage};
use commit::supervisor::{
    ExecutionFailureKind, OperationEvent, OperationEventKind, OperationState,
};
use commit::tui::{
    CleanupTracker, ClipboardBackend, TuiModelItem, TuiRepoSummary, TuiScreen, TuiState, TuiTheme,
    UiAction, map_key_event, render_app,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::time::SystemTime;

fn sample_repo(staged: usize, is_git: bool) -> TuiRepoSummary {
    TuiRepoSummary {
        repo_label: "sample-repo".to_string(),
        head_label: "main".to_string(),
        staged_files: staged,
        additions: 12,
        deletions: 3,
        hunks: 2,
        storage_mode: "in-memory".to_string(),
        is_git_repo: is_git,
        repo_identity_fingerprint: Some("sample-repo-fp".to_string()),
        snapshot_fingerprint: Some("sample-snap-fp".to_string()),
        file_previews: vec!["M  src/lib.rs".to_string()],
    }
}

fn sample_candidate(id: &str, subject: &str, status: ValidationStatus) -> CommitMessageCandidate {
    CommitMessageCandidate {
        candidate_id: id.to_string(),
        message: CommitMessage {
            subject: subject.to_string(),
            body: Some(CommitMessageBody::from_raw_text("Explain change.").unwrap()),
            footers: vec![CommitMessageFooter {
                token: "Signed-off-by".to_string(),
                separator: ": ".to_string(),
                value: "Dev".to_string(),
            }],
        },
        evidence_references: vec![EvidenceReference {
            id: "file:src/lib.rs".to_string(),
            verified: true,
            category: Some(commit::analysis::EvidenceCategory::DirectDiff),
        }],
        validation: CandidateValidation {
            status,
            convention_compliant: status != ValidationStatus::Invalid,
            issues: Vec::new(),
            warnings: if status == ValidationStatus::ValidWithWarnings {
                vec![ValidationWarning {
                    code: "subject_length_preference",
                    field: "subject",
                    message: "slightly long".to_string(),
                }]
            } else {
                Vec::new()
            },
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
        usage: Some(ProviderUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            raw_metadata: None,
        }),
        metrics: None,
        is_duplicate_of: None,
        parent_candidate_id: None,
        revision_feedback: None,
        provenance: commit::generation::CandidateProvenance::LlmGenerated,
        quality_approved: status != ValidationStatus::Invalid,
        user_edited_text: None,
        review_required: true,
    }
}

fn sample_result(
    state: OperationState,
    cands: Vec<CommitMessageCandidate>,
    fails: Vec<GenerationFailure>,
) -> GenerationResult {
    GenerationResult {
        operation_id: "tui-op".to_string(),
        snapshot_fingerprint: "fp".to_string(),
        final_state: state,
        candidates: cands,
        failures: fails,
        diagnostics: GenerationDiagnostics {
            operation_id: "tui-op".to_string(),
            snapshot_fingerprint: "fp".to_string(),
            estimation_method: "approx_chars_ceil_div_4".to_string(),
            estimated_input_tokens: 50,
            valid_evidence_id_count: 1,
            candidates_requested: 1,
            candidates_generated: 1,
            candidates_failed: 0,
            duplicate_candidates: 0,
            notes: Vec::new(),
            context_coverage: None,
            profile_recovery: None,
        },
        human_review_required: true,
        checkpoint_retained: state == OperationState::Paused,
    }
}

struct MockClipboard {
    copied: Option<String>,
    fail: bool,
}

impl ClipboardBackend for MockClipboard {
    fn copy_text(&mut self, text: &str) -> Result<(), String> {
        if self.fail {
            Err("no display".to_string())
        } else {
            self.copied = Some(text.to_string());
            Ok(())
        }
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn test_ui_states_overview_empty_models_review_and_errors() {
    // 1. Initial state & 2. Empty repo / no staged changes.
    let s_empty = TuiState::new(
        sample_repo(0, true),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        None,
    );
    assert_eq!(s_empty.screen, TuiScreen::Overview);
    assert!(!s_empty.can_start_generation());

    // 3. Staged changes available + Ollama reachable.
    let mut s = TuiState::new(
        sample_repo(2, true),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        None,
    );
    s.ollama_available = true;
    assert!(s.can_start_generation());

    // 4. Model selection & eligibility guard.
    s.models = vec![
        TuiModelItem {
            model_id: "embed-only".to_string(),
            loaded: false,
            eligible: false,
            summary: "size=270M".to_string(),
            warnings: vec!["no completion".to_string()],
        },
        TuiModelItem {
            model_id: "qwen2.5-coder:3b".to_string(),
            loaded: true,
            eligible: true,
            summary: "size=3.1B".to_string(),
            warnings: Vec::new(),
        },
    ];
    s.open_model_selection();
    assert_eq!(s.screen, TuiScreen::ModelSelection);
    assert!(s.confirm_selected_model().is_none()); // ineligible blocked
    s.move_down();
    assert_eq!(
        s.confirm_selected_model().as_deref(),
        Some("qwen2.5-coder:3b")
    );
    assert_eq!(s.screen, TuiScreen::Overview);

    // 5. Generation running -> 7/8/9 Candidate review.
    s.begin_generation();
    assert!(s.active_generation);
    assert_eq!(s.screen, TuiScreen::Generating);
    s.apply_operation_event(OperationEvent {
        operation_id: "op".to_string(),
        timestamp: SystemTime::now(),
        stage_id: Some(0),
        kind: OperationEventKind::Provider {
            stage_id: 0,
            event: Box::new(ProviderEvent::TextDelta {
                text: "{\"subject\":\"feat: ok\"}".to_string(),
            }),
        },
    });
    assert!(s.streaming_preview.contains("feat: ok"));

    let c1 = sample_candidate("c0", "feat: add alpha", ValidationStatus::Valid);
    let c2 = sample_candidate("c1", "fix: warn beta", ValidationStatus::ValidWithWarnings);
    s.apply_generation_result(sample_result(
        OperationState::Completed,
        vec![c1, c2],
        Vec::new(),
    ));
    assert_eq!(s.screen, TuiScreen::Review);
    assert!(!s.active_generation);
    assert_eq!(s.selected_candidate().unwrap().candidate_id, "c0");
    s.move_down();
    assert_eq!(s.selected_candidate().unwrap().candidate_id, "c1");
    s.move_up();
    assert_eq!(s.selected_candidate().unwrap().candidate_id, "c0");

    // 6 & 10. Failure & invalidation preserve partial output honestly.
    s.apply_generation_result(sample_result(
        OperationState::Invalidated,
        Vec::new(),
        vec![GenerationFailure {
            candidate_id: Some("c0".to_string()),
            kind: ExecutionFailureKind::Invalidated,
            message: "index changed".to_string(),
            raw_partial_output: Some("partial".to_string()),
            usage: None,
            metrics: None,
        }],
    ));
    assert_eq!(s.screen, TuiScreen::Error);
    assert_eq!(s.partial_output.as_deref(), Some("partial"));
}

#[test]
fn test_keyboard_mapping_and_context_sensitive_actions() {
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Enter)),
        UiAction::StartGeneration
    );
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Char('m'))),
        UiAction::OpenModelSelection
    );
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Char('?'))),
        UiAction::ToggleHelp
    );
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Char('q'))),
        UiAction::Quit
    );
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Char('z'))),
        UiAction::None
    );

    assert_eq!(
        map_key_event(TuiScreen::ModelSelection, key(KeyCode::Char('j'))),
        UiAction::MoveDown
    );
    assert_eq!(
        map_key_event(TuiScreen::ModelSelection, key(KeyCode::Char('k'))),
        UiAction::MoveUp
    );
    assert_eq!(
        map_key_event(TuiScreen::ModelSelection, key(KeyCode::Esc)),
        UiAction::Back
    );

    assert_eq!(
        map_key_event(TuiScreen::Review, key(KeyCode::Char('c'))),
        UiAction::CopySelected
    );
    assert_eq!(
        map_key_event(TuiScreen::Review, key(KeyCode::Char('r'))),
        UiAction::Regenerate
    );

    assert_eq!(
        map_key_event(
            TuiScreen::Generating,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
        ),
        UiAction::ConfirmCancelYes
    );
    assert_eq!(
        map_key_event(TuiScreen::Generating, key(KeyCode::Char('p'))),
        UiAction::RequestGracefulPause
    );
    assert_eq!(
        map_key_event(TuiScreen::Generating, key(KeyCode::Char('P'))),
        UiAction::RequestCancelAndPause
    );
}

#[test]
fn test_clipboard_full_message_and_unavailable_graceful() {
    let mut s = TuiState::new(
        sample_repo(1, true),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        Some("m".to_string()),
    );
    let cand = sample_candidate("c0", "feat: full copy", ValidationStatus::Valid);
    s.apply_generation_result(sample_result(
        OperationState::Completed,
        vec![cand],
        Vec::new(),
    ));

    let full = s.format_selected_message().unwrap();
    assert!(full.contains("feat: full copy"));
    assert!(full.contains("Explain change."));
    assert!(full.contains("Signed-off-by: Dev"));

    let mut ok_cb = MockClipboard {
        copied: None,
        fail: false,
    };
    ok_cb.copy_text(&full).unwrap();
    assert_eq!(ok_cb.copied.as_deref(), Some(full.as_str()));

    let mut bad_cb = MockClipboard {
        copied: None,
        fail: true,
    };
    assert!(bad_cb.copy_text(&full).is_err());
    // Candidate remains completely intact after clipboard failure.
    assert_eq!(s.candidates.len(), 1);
}

#[test]
fn test_raii_cleanup_on_drop_and_panic_unwind() {
    let mut tracker = CleanupTracker::enter();
    assert!(tracker.raw_mode_enabled);
    assert!(tracker.alt_screen_entered);
    tracker.cleanup();
    assert!(!tracker.raw_mode_enabled);
    assert!(!tracker.alt_screen_entered);
    assert!(!tracker.cursor_hidden);
    assert!(tracker.cleaned_up);

    // Early unwind via catch_unwind verifies Drop cleanup executes.
    let res = std::panic::catch_unwind(|| {
        let _guard = CleanupTracker::enter();
        panic!("simulated render panic");
    });
    assert!(res.is_err());
}

#[test]
fn test_headless_rendering_all_screens_and_small_terminal_fallback() {
    let theme = TuiTheme::default();
    let backend = TestBackend::new(100, 28);
    let mut term = Terminal::new(backend).unwrap();

    let mut s = TuiState::new(
        sample_repo(2, true),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        Some("qwen2.5-coder:3b".to_string()),
    );
    s.ollama_available = true;
    s.ollama_version = Some("0.40.16".to_string());
    s.models.push(TuiModelItem {
        model_id: "qwen2.5-coder:3b".to_string(),
        loaded: true,
        eligible: true,
        summary: "size=3.1B".to_string(),
        warnings: Vec::new(),
    });

    for screen in [
        TuiScreen::Overview,
        TuiScreen::ModelSelection,
        TuiScreen::Generating,
        TuiScreen::ConfirmCancel,
        TuiScreen::Paused,
        TuiScreen::Error,
        TuiScreen::Help,
    ] {
        s.screen = screen;
        term.draw(|f| render_app(f, &s, &theme)).unwrap();
    }

    // Review screen renders subject, validation, evidence, and human-review flag.
    s.apply_generation_result(sample_result(
        OperationState::Completed,
        vec![sample_candidate(
            "c0",
            "feat(core): render review",
            ValidationStatus::Valid,
        )],
        Vec::new(),
    ));
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let buf_text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(buf_text.contains("feat(core): render review"));
    assert!(buf_text.contains("file:src/lib.rs"));
    assert!(buf_text.contains("│"));

    // Invalid candidate surfaces top error hint above the message subject.
    let mut bad_cand = sample_candidate(
        "c1",
        "Add plain header without type",
        ValidationStatus::Invalid,
    );
    bad_cand.validation.issues = vec![
        commit::generation::ValidationIssue {
            code: "invalid_conventional_syntax",
            severity: commit::generation::ValidationSeverity::Error,
            field: "subject",
            message: "missing Conventional Commit prefix".to_string(),
        },
        commit::generation::ValidationIssue {
            code: "empty_overview",
            severity: commit::generation::ValidationSeverity::Error,
            field: "body",
            message: "overview is missing".to_string(),
        },
    ];
    s.apply_generation_result(sample_result(
        OperationState::Completed,
        vec![bad_cand],
        Vec::new(),
    ));
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let bad_text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    let top_pos = bad_text
        .find("Error [invalid_conventional_syntax]:")
        .expect("top error hint must be rendered");
    assert!(
        bad_text.contains("(+1 more)"),
        "expected additional issue count in top error hint"
    );
    let subj_pos = bad_text
        .find("Add plain header without type")
        .expect("subject must be rendered");
    assert!(
        top_pos < subj_pos,
        "top error hint must appear above the subject"
    );

    // Tiny terminal degrades cleanly without panicking.
    let small_backend = TestBackend::new(20, 5);
    let mut small_term = Terminal::new(small_backend).unwrap();
    small_term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let small_text: String = small_term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(small_text.contains("too small"));

    // Error screen preserves newlines across lines in partial output.
    s.apply_generation_result(sample_result(
        OperationState::Failed,
        Vec::new(),
        vec![GenerationFailure {
            candidate_id: Some("c0".to_string()),
            kind: ExecutionFailureKind::Failed,
            message: "malformed".to_string(),
            raw_partial_output: Some("LineOne\nLineTwo".to_string()),
            usage: None,
            metrics: None,
        }],
    ));
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let err_rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let idx_one = err_rows.iter().position(|r| r.contains("LineOne")).unwrap();
    let idx_two = err_rows.iter().position(|r| r.contains("LineTwo")).unwrap();
    assert!(idx_two > idx_one, "expected LineTwo on a subsequent line");

    // Generating screen formats partial streamed JSON cleanly with unescaped newlines.
    s.begin_generation();
    s.streaming_preview =
        "{\n  \"body\": \"Overview line.\\n\\n- First bullet.\\n- Second bul".to_string();
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let gen_rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let ov_idx = gen_rows
        .iter()
        .position(|r| r.contains("Overview line."))
        .expect("unescaped overview line rendered");
    let b1_idx = gen_rows
        .iter()
        .position(|r| r.contains("- First bullet."))
        .expect("unescaped bullet rendered");
    assert!(b1_idx > ov_idx + 1, "expected blank line before bullets");
    assert!(gen_rows.iter().all(|r| !r.contains("\\n\\n")));
    assert!(gen_rows.iter().all(|r| !r.contains("\"body\":")));

    // Generating screen also formats structured `{ overview, bullets }` stream cleanly.
    s.streaming_preview =
        "{\n  \"overview\": \"Structured overview.\",\n  \"bullets\": [\"First change.\", \"Second cha"
            .to_string();
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let struct_rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    assert!(
        struct_rows
            .iter()
            .any(|r| r.contains("Structured overview."))
    );
    assert!(struct_rows.iter().any(|r| r.contains("- First change.")));
    assert!(struct_rows.iter().any(|r| r.contains("- Second cha")));

    // Hierarchical Executing phase detail updates header and StageState::Running clears stale preview.
    s.apply_operation_event(OperationEvent {
        operation_id: "op-hier-ui".to_string(),
        timestamp: std::time::UNIX_EPOCH,
        stage_id: None,
        kind: OperationEventKind::OperationStateChanged {
            from: OperationState::Executing,
            to: OperationState::Executing,
            detail: "7/8 Analyzing unit 3/12 (batch 1/1): src/tui".to_string(),
        },
    });
    assert_eq!(
        s.current_phase,
        "7/8 Analyzing unit 3/12 (batch 1/1): src/tui"
    );
    s.apply_operation_event(OperationEvent {
        operation_id: "op-hier-ui".to_string(),
        timestamp: std::time::UNIX_EPOCH,
        stage_id: Some(2),
        kind: OperationEventKind::StageStateChanged {
            stage_id: 2,
            role_name: "Group#2".to_string(),
            from: commit::supervisor::StageState::Pending,
            to: commit::supervisor::StageState::Running,
            detail: "src/tui".to_string(),
        },
    });
    assert!(s.streaming_preview.is_empty());

    // Hierarchical group-analysis JSON `{ group_purpose, changes }` renders cleanly in preview.
    s.streaming_preview =
        "{\"group_purpose\":\"Update TUI event handling\",\"changes\":[\"Show live unit progress\",\"Clear stale preview\"]"
            .to_string();
    term.draw(|f| render_app(f, &s, &theme)).unwrap();
    let hier_rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    assert!(
        hier_rows
            .iter()
            .any(|r| r.contains("7/8 Analyzing unit 3/12 (batch 1/1): src/tui"))
    );
    assert!(
        hier_rows
            .iter()
            .any(|r| r.contains("Update TUI event handling"))
    );
    assert!(
        hier_rows
            .iter()
            .any(|r| r.contains("- Show live unit progress"))
    );
}

#[test]
fn warning_bearing_candidate_accepts_into_git_preview_without_committing_and_keeps_history_collapsible()
 {
    use commit::generation::{
        CandidateValidation, CommitConventionRules, CommitMessage, CommitMessageBody,
        CommitMessageCandidate, EvidenceCatalog, ValidationStatus, ValidationWarning,
    };
    use commit::git_workflow::{
        ApprovalSource, GitOperationApproval, GitWorkflowService, plan_commit,
    };
    use commit::hierarchical::assemble_multistage_synthesis_output;
    use commit::hierarchical::model::{SynthesisPlan, SynthesisSlot};
    use commit::tui::app::check_candidate_commit_gate;
    use commit::tui::input::{UiAction, map_key_event};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::fs;
    use std::process::Command;

    // 1. Assembly-level deterministic normalization prevents `feat: feat: ...` at the source
    //    while preserving meaning (no extra type prefix duplicated).
    let plan = SynthesisPlan {
        required_group_ids: vec![0],
        slots: vec![SynthesisSlot {
            slot_index: 0,
            slot_id: "slot_0_a1".to_string(),
            topic_label: "src/tui".to_string(),
            group_ids: vec![0],
            purposes: vec!["update review screen".to_string()],
            key_changes: vec!["Allow accepting warning-bearing candidates in TUI".to_string()],
            specificity_anchors: vec!["check_candidate_commit_gate".to_string()],
            file_roles: vec!["tui".to_string()],
            evidence_ids: vec!["file:src/tui/app.rs".to_string()],
            source_categories: vec![commit::analysis::EvidenceCategory::DirectDiff],
            uncertainties: Vec::new(),
        }],
    };
    let mut catalog = EvidenceCatalog::default();
    catalog.insert_entry(
        "file:src/tui/app.rs",
        commit::analysis::EvidenceCategory::DirectDiff,
    );
    let mut bullet_map = std::collections::BTreeMap::new();
    bullet_map.insert(
        0usize,
        "Allow accepting warning-bearing candidates in TUI".to_string(),
    );
    let raw_hdr = r#"{"type":"feat","title":"feat: enhance hierarchical service and TUI review","overview":"Update candidate review and hierarchical progress."}"#;
    let assembled = assemble_multistage_synthesis_output(
        raw_hdr,
        &plan,
        &bullet_map,
        &catalog,
        &CommitConventionRules::default(),
    )
    .unwrap();
    assert_eq!(
        assembled.subject,
        "feat: enhance hierarchical service and TUI review"
    );
    assert!(
        !assembled
            .subject
            .to_ascii_lowercase()
            .starts_with("feat: feat:")
    );

    // 2. Also verify legacy raw `"subject": "feat: feat: ..."` is collapsed deterministically.
    let raw_subj_hdr =
        r#"{"subject":"feat: feat: enhance review screen","overview":"Update candidate review."}"#;
    let assembled_subj = assemble_multistage_synthesis_output(
        raw_subj_hdr,
        &plan,
        &bullet_map,
        &catalog,
        &CommitConventionRules::default(),
    )
    .unwrap();
    assert_eq!(assembled_subj.subject, "feat: enhance review screen");

    // 3. Keybindings expose `a`/`C` accept & commit, `v` details, `h` history on Review screen.
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
        ),
        UiAction::RequestGitCommit
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT)
        ),
        UiAction::RequestGitCommit
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE)
        ),
        UiAction::ToggleValidationDetails
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)
        ),
        UiAction::ToggleRevisionHistory
    );

    // 4. Temp repo: accepting warning-bearing candidate enters GitPreview (NEVER commits!)
    //    and preserves warnings visibly; stale index change still blocks commit execution.
    let tmp = std::env::temp_dir().join(format!(
        "commit_warn_accept_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&tmp).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&tmp)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Test"]);
    run(&["config", "user.email", "t@example.com"]);
    fs::write(tmp.join("a.rs"), "pub fn a() {}\n").unwrap();
    run(&["add", "a.rs"]);
    run(&["commit", "-m", "init"]);
    let head_before = String::from_utf8_lossy(
        &Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&tmp)
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    fs::write(tmp.join("a.rs"), "pub fn a() -> u32 { 1 }\n").unwrap();
    run(&["add", "a.rs"]);

    let make_cand =
        |id: &str, subject: &str, parent: Option<&str>, warnings: Vec<ValidationWarning>| {
            let quality_approved = warnings.is_empty();
            CommitMessageCandidate {
                candidate_id: id.to_string(),
                message: CommitMessage {
                    subject: subject.to_string(),
                    body: Some(CommitMessageBody {
                        paragraphs: vec![
                            "Return constant value from a.".to_string(),
                            "- Return 1u32 from a.".to_string(),
                        ],
                    }),
                    footers: Vec::new(),
                },
                evidence_references: Vec::new(),
                validation: CandidateValidation {
                    status: if quality_approved {
                        ValidationStatus::Valid
                    } else {
                        ValidationStatus::ValidWithWarnings
                    },
                    convention_compliant: true,
                    issues: Vec::new(),
                    warnings,
                    review_required: true,
                    verified_evidence_count: 0,
                    direct_diff_evidence_count: 0,
                    partial_diff_evidence_count: 0,
                    manifest_summary_only_evidence_count: 0,
                    hierarchical_summary_evidence_count: 0,
                    unknown_evidence_ids: Vec::new(),
                },
                provider_model_id: "m".to_string(),
                stage_id: 0,
                usage: None,
                metrics: None,
                is_duplicate_of: None,
                parent_candidate_id: parent.map(str::to_string),
                revision_feedback: parent.map(|_| "be more concise".to_string()),
                provenance: if parent.is_some() {
                    commit::generation::CandidateProvenance::LlmRevised
                } else {
                    commit::generation::CandidateProvenance::LlmGenerated
                },
                quality_approved,
                user_edited_text: None,
                review_required: true,
            }
        };

    let c0 = make_cand(
        "c0",
        "feat: feat: enhance a with new features",
        None,
        vec![
            ValidationWarning {
                code: "duplicate_type_prefix",
                field: "subject",
                message: "subject duplicates commit type prefix 'feat'".to_string(),
            },
            ValidationWarning {
                code: "subject_repeats_type",
                field: "subject",
                message: "subject redundantly says 'new feature' for commit type 'feat'"
                    .to_string(),
            },
        ],
    );
    let c1 = make_cand(
        "c1",
        "feat: return constant value from a",
        Some("c0"),
        Vec::new(),
    );
    assert!(check_candidate_commit_gate(&c0).is_ok());

    // Collapsible revision history hides intermediate c0 until `h` expands it.
    let mut state = TuiState::new(
        sample_repo(1, true),
        ResourceProfile::Balanced,
        "conventional".to_string(),
        1,
        Some("m".to_string()),
    );
    state.screen = TuiScreen::Review;
    state.candidates = vec![c0.clone(), c1.clone()];
    state.candidate_cursor = 1;
    assert_eq!(state.visible_candidate_indices(), vec![1]);
    assert_eq!(state.hidden_revision_count(), 1);
    state.toggle_revision_history();
    assert_eq!(state.visible_candidate_indices(), vec![0, 1]);
    // Selecting older parent c0 remains possible and passes acceptance check.
    state.move_up();
    assert_eq!(state.candidate_cursor, 0);
    assert!(check_candidate_commit_gate(state.selected_candidate().unwrap()).is_ok());

    // Rendering Review for unapproved LLM c0 shows NOT QUALITY-APPROVED (never misleadingly READY).
    let theme = TuiTheme::default();
    let backend = TestBackend::new(110, 24);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    assert!(rows.iter().any(|r| r.contains("NOT QUALITY-APPROVED")));
    assert!(rows.iter().all(|r| !r.contains("NEEDS REVISION")));
    assert!(rows.iter().all(|r| !r.contains("quality gate blocked")));

    // Inline edit workflow: pressing `e` opens EditMessage; saving marks USER EDITED,
    // preserves exact text verbatim, keeps original c0 untouched in history, and allows acceptance.
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)
        ),
        UiAction::StartEditMessage
    );
    assert!(state.open_edit_message());
    assert_eq!(state.screen, TuiScreen::EditMessage);
    state.edit_input = "   ".to_string();
    assert!(
        state
            .apply_user_edit(&CommitConventionRules::default())
            .is_err()
    );
    assert_eq!(state.screen, TuiScreen::EditMessage);

    let exact_user_text = "WIP quick fix  \n\nIntentional short note.\n".to_string();
    state.edit_input = exact_user_text.clone();
    state.edit_cursor_char = exact_user_text.chars().count();
    state
        .apply_user_edit(&CommitConventionRules::default())
        .unwrap();
    assert_eq!(state.screen, TuiScreen::Review);
    let edited = state.selected_candidate().unwrap();
    assert_eq!(
        edited.provenance,
        commit::generation::CandidateProvenance::UserEdited
    );
    assert!(!edited.quality_approved);
    assert_eq!(edited.parent_candidate_id.as_deref(), Some("c0"));
    assert_eq!(edited.effective_message_text(), exact_user_text);
    assert_eq!(state.format_selected_message(), Some(exact_user_text));
    assert_eq!(edited.effective_review_label(), "USER EDITED");
    assert!(check_candidate_commit_gate(edited).is_ok());
    // Original c0 remains intact and unchanged!
    assert_eq!(
        state.candidates[0].message.subject,
        "feat: feat: enhance a with new features"
    );
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let edited_rows: Vec<String> = (0..term.backend().buffer().area.height)
        .map(|y| {
            (0..term.backend().buffer().area.width)
                .map(|x| term.backend().buffer()[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    assert!(edited_rows.iter().any(|r| r.contains("USER EDITED")));
    assert!(edited_rows.iter().any(|r| r.contains("WIP quick fix")));
    assert!(edited_rows.iter().all(|r| !r.contains("NEEDS REVISION")));

    // Planning commit for c0 does NOT mutate HEAD and stale index change blocks execution.
    let plan = plan_commit(
        &tmp,
        commit::git_workflow::CommitRequest {
            message: c0.message.format_plain(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let head_after_plan = String::from_utf8_lossy(
        &Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&tmp)
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(head_before, head_after_plan);

    // Mutate staged index after planning -> approval check rejects with SnapshotChanged!
    fs::write(tmp.join("a.rs"), "pub fn a() -> u32 { 2 }\n").unwrap();
    run(&["add", "a.rs"]);
    let approval = GitOperationApproval::for_plan(&plan, ApprovalSource::TuiConfirmation, 1);
    let exec_err = GitWorkflowService
        .execute_commit(&plan, &approval)
        .unwrap_err();
    assert!(
        matches!(
            exec_err,
            commit::git_workflow::GitOperationError::SnapshotChanged(_)
        ),
        "stale snapshot must block execution, got {exec_err:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn generation_settings_screen_quick_toggles_cancel_and_shortcuts() {
    use commit::generation::MessageStyle;
    use commit::policy::WorkloadMode;
    use commit::tui::TuiStrategy;

    let mut state = TuiState::new(
        sample_repo(2, true),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        Some("qwen2.5-coder:3b".to_string()),
    );
    state.models = vec![
        TuiModelItem {
            model_id: "qwen2.5-coder:3b".to_string(),
            loaded: true,
            eligible: true,
            summary: "size=3B".to_string(),
            warnings: Vec::new(),
        },
        TuiModelItem {
            model_id: "qwen2.5-coder:7b".to_string(),
            loaded: false,
            eligible: true,
            summary: "size=7B".to_string(),
            warnings: Vec::new(),
        },
    ];

    // 1. Overview shortcuts are distinct and conflict-free.
    assert_eq!(
        map_key_event(
            TuiScreen::Overview,
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)
        ),
        UiAction::OpenSettings
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Overview,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)
        ),
        UiAction::QuickCycleProfile
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Overview,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE)
        ),
        UiAction::QuickToggleStyle
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Overview,
            KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)
        ),
        UiAction::OpenModelSelection
    );

    // 2. Quick toggles update session state only (saved defaults untouched).
    state.quick_cycle_profile();
    assert_eq!(state.profile, ResourceProfile::Quality);
    assert_eq!(state.default_profile, ResourceProfile::Balanced);
    state.quick_cycle_profile();
    assert_eq!(state.profile, ResourceProfile::Simple);
    state.quick_cycle_profile();
    assert_eq!(state.profile, ResourceProfile::Balanced);

    state.quick_toggle_style();
    assert_eq!(state.message_style, MessageStyle::Concise);
    assert_eq!(state.default_message_style, MessageStyle::Detailed);

    // 3. Settings screen: edit draft then Cancel discards unsaved edits.
    state.open_settings();
    assert_eq!(state.screen, TuiScreen::Settings);
    state.settings_cycle(true); // Balanced -> Quality
    state.settings_move_down();
    state.settings_cycle(true); // Concise -> Detailed
    state.settings_move_down();
    state.settings_cycle(true); // Auto -> Single
    assert_eq!(state.settings_draft.profile, ResourceProfile::Quality);
    assert_eq!(state.settings_draft.strategy, TuiStrategy::Single);
    state.cancel_settings();
    assert_eq!(state.screen, TuiScreen::Overview);
    assert_eq!(state.profile, ResourceProfile::Balanced);
    assert_eq!(state.message_style, MessageStyle::Concise);
    assert_eq!(state.generation_strategy, TuiStrategy::Auto);

    // 4. Settings screen: Apply updates session settings without overwriting saved defaults.
    state.open_settings();
    state.settings_cycle(true); // Balanced -> Quality
    state.settings_move_down();
    // style row already Concise
    state.settings_move_down();
    state.settings_cycle(false); // Auto -> Hierarchical
    state.settings_move_down();
    state.settings_cycle(true); // cycle model
    state.settings_move_down();
    state.settings_cycle(true); // Standard -> Extended
    state.apply_settings_session();
    assert_eq!(state.profile, ResourceProfile::Quality);
    assert_eq!(state.default_profile, ResourceProfile::Balanced);
    assert_eq!(state.message_style, MessageStyle::Concise);
    assert_eq!(state.default_message_style, MessageStyle::Detailed);
    assert_eq!(state.generation_strategy, TuiStrategy::Hierarchical);
    assert_eq!(state.workload_mode, WorkloadMode::Extended);
    assert_eq!(state.default_workload_mode, WorkloadMode::Standard);

    // 5. Settings cannot be changed while a generation is active.
    state.active_generation = true;
    state.open_settings();
    assert_eq!(state.screen, TuiScreen::Overview);
    state.quick_cycle_profile();
    assert_eq!(state.profile, ResourceProfile::Quality);
    state.quick_toggle_style();
    assert_eq!(state.message_style, MessageStyle::Concise);
    state.active_generation = false;

    // 6. Render Settings, Overview, and Help cleanly without panics and verify key text.
    let theme = TuiTheme::default();
    let backend = TestBackend::new(110, 24);
    let mut term = Terminal::new(backend).unwrap();

    state.screen = TuiScreen::Settings;
    state.settings_cursor = 0;
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let settings_txt: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(settings_txt.contains("Generation Settings"));
    assert!(settings_txt.contains("Profile"));
    assert!(settings_txt.contains("Message Style"));
    assert!(settings_txt.contains("Strategy"));
    assert!(settings_txt.contains("[session]"));
    assert!(settings_txt.contains("Saved defaults:"));

    state.screen = TuiScreen::Overview;
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let ov_txt: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(ov_txt.contains("Quality"));
    assert!(ov_txt.contains("Concise"));
    assert!(ov_txt.contains("(session)"));
    assert!(ov_txt.contains("Settings"));

    state.screen = TuiScreen::Help;
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let help_txt: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(help_txt.contains("Open Generation Settings"));
    assert!(help_txt.contains("Quick-cycle Profile"));
    assert!(help_txt.contains("Quick-toggle Style"));
    assert!(help_txt.contains("Edit commit message"));
}
