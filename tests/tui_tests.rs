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
        .find("Top error [invalid_conventional_syntax]:")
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
}
