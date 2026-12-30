//! Focused M6.2.1 regression tests for checkpoint recovery UI, safe resume,
//! explicit error classifications, discard confirmation, and keyboard navigation.

use commit::environment::{CommandOutput, ProbeError, ResourceMonitor, SystemProbe};
use commit::generation::{
    CommitConventionRules, GenerationOptions, GenerationRequest, resume_candidate_generation,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::policy::ResourceProfile;
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderEvent, ProviderHealth,
    ProviderMetrics, ProviderModel, ProviderModelInfo, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use commit::routing::{TaskPurpose, TaskRequirements};
use commit::supervisor::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointInspectionIssue, CheckpointRecord, CheckpointStagePlan,
    CheckpointStatus, CheckpointStore, ExecutionControls, ExecutionFailureKind,
    ExecutionSupervisor, OperationState, StageOutput, StageState, SupervisorConfig,
    compute_repo_identity_fingerprint, system_time_to_epoch_ms,
};
use commit::tui::input::{UiAction, map_key_event};
use commit::tui::state::{TuiCheckpointItem, TuiRepoSummary, TuiScreen, TuiState};
use commit::tui::theme::TuiTheme;
use commit::tui::ui::render_app;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m6_2_1_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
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

fn make_repo(prefix: &str, code: &str) -> PathBuf {
    let dir = make_temp_dir(prefix);
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("lib.rs"), "pub fn calc(x: i32) -> i32 { x }\n").unwrap();
    run_git(&dir, &["add", "lib.rs"]);
    run_git(&dir, &["commit", "-m", "initial"]);
    fs::write(dir.join("lib.rs"), code).unwrap();
    run_git(&dir, &["add", "lib.rs"]);
    dir
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn sample_repo_summary() -> TuiRepoSummary {
    TuiRepoSummary {
        repo_label: "demo".to_string(),
        head_label: "main".to_string(),
        staged_files: 1,
        additions: 2,
        deletions: 1,
        hunks: 1,
        storage_mode: "in-memory".to_string(),
        is_git_repo: true,
        repo_identity_fingerprint: Some("repo-fp".to_string()),
        snapshot_fingerprint: Some("snap-fp".to_string()),
        file_previews: vec!["M  lib.rs".to_string()],
    }
}

fn make_record(
    op_id: &str,
    repo_fp: &str,
    snap_fp: &str,
    status: CheckpointStatus,
    now: SystemTime,
) -> CheckpointRecord {
    let ts = system_time_to_epoch_ms(now);
    CheckpointRecord {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        operation_id: op_id.to_string(),
        repo_identity_fingerprint: repo_fp.to_string(),
        snapshot_fingerprint: snap_fp.to_string(),
        resource_profile: ResourceProfile::Balanced,
        route_stages: vec![
            CheckpointStagePlan {
                stage_id: 0,
                purpose: TaskPurpose::Analyzer,
                role_name: "Analyzer".to_string(),
                model_id: "m1".to_string(),
                depends_on_stages: Vec::new(),
            },
            CheckpointStagePlan {
                stage_id: 1,
                purpose: TaskPurpose::PrimaryGenerator,
                role_name: "PrimaryGenerator".to_string(),
                model_id: "m1".to_string(),
                depends_on_stages: vec![0],
            },
        ],
        stage_states: vec![(0, StageState::Completed), (1, StageState::RestartRequired)],
        completed_stages: vec![StageOutput {
            stage_id: 0,
            role_name: "Analyzer".to_string(),
            model_id: "m1".to_string(),
            purpose: TaskPurpose::Analyzer,
            text: "stage 0 analysis summary".to_string(),
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: None,
            metrics: None,
            completed_at_epoch_ms: ts,
        }],
        pending_stage_id: Some(1),
        interrupted_stage_id: Some(1),
        policy_notes: Vec::new(),
        created_at_epoch_ms: ts,
        updated_at_epoch_ms: ts,
        status,
        execution_metadata: Default::default(),
    }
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
        fixed_time()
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

#[derive(Clone)]
struct MockResumeProvider {
    models: Vec<String>,
    reply: String,
    captured: Arc<Mutex<Vec<ProviderRequest>>>,
}

impl AiProvider for MockResumeProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }
    async fn health_check(&self, _c: &CancellationToken) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            available: true,
            version: Some("0.40.16".to_string()),
        })
    }
    async fn list_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(self
            .models
            .iter()
            .map(|name| ProviderModel {
                name: name.clone(),
                model: Some(name.clone()),
                digest: None,
                size_bytes: Some(1_000_000_000),
                modified_at: None,
                parameter_size: Some("2B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen2".to_string()),
                families: vec!["qwen2".to_string()],
                format: Some("gguf".to_string()),
            })
            .collect())
    }
    async fn inspect_model(
        &self,
        model_id: &str,
        _c: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        Ok(ProviderModelInfo {
            name: model_id.to_string(),
            digest: None,
            parameter_size: Some("2B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            architecture_context_length: Some(8192),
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
        self.captured.lock().unwrap().push(request.clone());
        let usage = ProviderUsage {
            input_tokens: Some(120),
            output_tokens: Some(24),
            raw_metadata: None,
        };
        let metrics = ProviderMetrics::default();
        let response = ProviderResponse {
            provider: "mock".to_string(),
            model: request.model.clone(),
            text: self.reply.clone(),
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: Some(usage.clone()),
            metrics: Some(metrics),
        };
        on_event(ProviderEvent::Started {
            provider: "mock".to_string(),
            model: request.model.clone(),
        });
        on_event(ProviderEvent::TextDelta {
            text: self.reply.clone(),
        });
        on_event(ProviderEvent::Usage(usage));
        on_event(ProviderEvent::Completed {
            response: response.clone(),
        });
        Ok(response)
    }
}

fn default_gen_req(op_id: &str) -> GenerationRequest {
    GenerationRequest {
        operation_id: op_id.to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        task_requirements: TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
    }
}

#[test]
fn test_empty_checkpoint_list_and_render() {
    let dir = make_temp_dir("empty_cp");
    let store = CheckpointStore::new(&dir);
    let inspected = store.inspect_all(
        "repo-fp",
        Some("snap-fp"),
        fixed_time(),
        Duration::from_secs(3600),
    );
    assert!(inspected.is_empty());

    let mut state = TuiState::new(
        sample_repo_summary(),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        None,
    );
    state.open_recovery(Vec::new());
    assert_eq!(state.screen, TuiScreen::Recovery);
    assert!(state.selected_checkpoint().is_none());

    let theme = TuiTheme::default();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("No saved checkpoints found"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_inspect_all_classifies_eligible_mismatch_snapshot_corrupt_and_schema() {
    let dir = make_temp_dir("inspect_all");
    let store = CheckpointStore::new(&dir);
    let now = fixed_time();
    let ttl = Duration::from_secs(3600);

    // 1. Eligible checkpoint.
    let ok_rec = make_record(
        "op-eligible",
        "repo-fp",
        "snap-fp",
        CheckpointStatus::Paused,
        now,
    );
    store.save(&ok_rec).unwrap();

    // 2. Repository mismatch.
    let other_repo = make_record(
        "op-other-repo",
        "other-fp",
        "snap-fp",
        CheckpointStatus::Paused,
        now,
    );
    store.save(&other_repo).unwrap();

    // 3. Snapshot invalidated.
    let stale_snap = make_record(
        "op-stale-snap",
        "repo-fp",
        "old-snap",
        CheckpointStatus::Interrupted,
        now,
    );
    store.save(&stale_snap).unwrap();

    // 4. Corrupt JSON / checksum.
    fs::write(dir.join("checkpoint-op-corrupt.json"), "{ not valid json").unwrap();

    // 5. Unsupported schema version.
    let bad_schema = serde_json::json!({
        "schema_version": 99,
        "payload_blake3": "abc",
        "payload_json": "{}"
    });
    fs::write(
        dir.join("checkpoint-op-schema.json"),
        serde_json::to_vec(&bad_schema).unwrap(),
    )
    .unwrap();

    let items = store.inspect_all("repo-fp", Some("snap-fp"), now, ttl);
    assert_eq!(items.len(), 5);

    let find = |id: &str| items.iter().find(|i| i.operation_id == id).unwrap();
    assert!(find("op-eligible").is_eligible());
    assert_eq!(
        find("op-other-repo").issue,
        Some(CheckpointInspectionIssue::RepositoryMismatch)
    );
    assert_eq!(
        find("op-stale-snap").issue,
        Some(CheckpointInspectionIssue::SnapshotInvalidated)
    );
    assert!(matches!(
        find("op-corrupt").issue,
        Some(CheckpointInspectionIssue::Corrupt(_))
    ));
    assert_eq!(
        find("op-schema").issue,
        Some(CheckpointInspectionIssue::UnsupportedSchema {
            found: 99,
            expected: CHECKPOINT_SCHEMA_VERSION
        })
    );

    // Verify conversion and rendering of non-sensitive recovery details.
    let ui_items: Vec<TuiCheckpointItem> = items
        .iter()
        .map(TuiCheckpointItem::from_inspection)
        .collect();
    let mut state = TuiState::new(
        sample_repo_summary(),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        None,
    );
    state.open_recovery(ui_items);
    assert_eq!(state.recoverable_checkpoint_count(), 1);

    let theme = TuiTheme::default();
    let mut term = Terminal::new(TestBackend::new(90, 24)).unwrap();
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("Checkpoint Details"));
    assert!(text.contains("Completed:"));
    assert!(text.contains("Next stage:"));
    assert!(text.contains("│"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_keyboard_navigation_and_discard_confirmation_flow() {
    assert_eq!(
        map_key_event(TuiScreen::Overview, key(KeyCode::Char('R'))),
        UiAction::OpenRecovery
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Char('j'))),
        UiAction::MoveDown
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Char('k'))),
        UiAction::MoveUp
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Enter)),
        UiAction::ResumeCheckpoint
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Char('r'))),
        UiAction::ResumeCheckpoint
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Char('d'))),
        UiAction::RequestDiscardCheckpoint
    );
    assert_eq!(
        map_key_event(TuiScreen::Recovery, key(KeyCode::Esc)),
        UiAction::Back
    );
    assert_eq!(
        map_key_event(TuiScreen::ConfirmDiscardCheckpoint, key(KeyCode::Char('y'))),
        UiAction::ConfirmDiscardYes
    );
    assert_eq!(
        map_key_event(TuiScreen::ConfirmDiscardCheckpoint, key(KeyCode::Char('n'))),
        UiAction::ConfirmDiscardNo
    );
    assert_eq!(
        map_key_event(TuiScreen::Paused, key(KeyCode::Char('r'))),
        UiAction::ResumeCheckpoint
    );
    assert_eq!(
        map_key_event(TuiScreen::Paused, key(KeyCode::Char('R'))),
        UiAction::OpenRecovery
    );

    let now = fixed_time();
    let dir = make_temp_dir("nav_discard");
    let store = CheckpointStore::new(&dir);
    store
        .save(&make_record(
            "op-1",
            "repo-fp",
            "snap-fp",
            CheckpointStatus::Paused,
            now,
        ))
        .unwrap();
    store
        .save(&make_record(
            "op-2",
            "repo-fp",
            "snap-fp",
            CheckpointStatus::Interrupted,
            now + Duration::from_secs(10),
        ))
        .unwrap();
    let items: Vec<TuiCheckpointItem> = store
        .inspect_all("repo-fp", Some("snap-fp"), now, Duration::from_secs(3600))
        .iter()
        .map(TuiCheckpointItem::from_inspection)
        .collect();

    let mut state = TuiState::new(
        sample_repo_summary(),
        ResourceProfile::Balanced,
        "ConventionalCommits".to_string(),
        1,
        None,
    );
    state.open_recovery(items);
    assert_eq!(state.selected_checkpoint().unwrap().operation_id, "op-2");
    state.move_down();
    assert_eq!(state.selected_checkpoint().unwrap().operation_id, "op-1");
    state.request_discard_confirmation();
    assert_eq!(state.screen, TuiScreen::ConfirmDiscardCheckpoint);
    assert_eq!(state.discard_target_op_id.as_deref(), Some("op-1"));

    // Render confirmation prompt clearly.
    let theme = TuiTheme::default();
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| render_app(f, &state, &theme)).unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("Discard saved checkpoint"));
    assert!(text.contains("op-1"));

    // Cancel keeps checkpoint and returns to Recovery.
    state.dismiss_discard_confirmation();
    assert_eq!(state.screen, TuiScreen::Recovery);
    assert!(state.discard_target_op_id.is_none());
    state.close_recovery();
    assert_eq!(state.screen, TuiScreen::Overview);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_resume_from_interrupted_stage_preserves_completed_stage_and_validates() {
    let repo = make_repo("resume_ok", "pub fn calc(x: i32) -> i32 { x + 1 }\n");
    let cp_dir = make_temp_dir("resume_ok_cp");
    let store = CheckpointStore::new(&cp_dir);
    let snap = SubprocessGitBackend.capture_snapshot(&repo).unwrap();
    let repo_fp = compute_repo_identity_fingerprint(&snap.repo_root);
    let now = fixed_time();

    let rec = make_record(
        "op-interrupted",
        &repo_fp,
        snap.fingerprint.as_str(),
        CheckpointStatus::Interrupted,
        now,
    );
    store.save(&rec).unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider = MockResumeProvider {
        models: vec!["m1".to_string()],
        reply: r#"{"subject":"feat(lib): increment calc return value","body":"Adjust calc to increment the input argument.\n\n- Return x + 1 from calc instead of x.","footers":[],"evidence_ids":["file:lib.rs"]}"#.to_string(),
        captured: Arc::clone(&captured),
    };
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider,
        ResourceMonitor::new(SimpleProbe),
        Some(store),
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator)),
    );

    let res = resume_candidate_generation(
        &sup,
        &repo,
        "op-interrupted",
        &default_gen_req("op-interrupted"),
        &ExecutionControls::new(),
        None,
        now,
    )
    .await;

    assert_eq!(res.final_state, OperationState::Completed);
    assert_eq!(res.candidates.len(), 1);
    assert_eq!(res.candidates[0].stage_id, 1);
    assert_eq!(res.candidates[0].validation.verified_evidence_count, 1);
    assert!(res.candidates[0].validation.convention_compliant);

    // Stage 0 was NOT re-executed; its completed output was forwarded into stage 1 prompt.
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0].messages[1]
            .content
            .contains("stage 0 analysis summary")
    );

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn test_resume_handles_missing_model_repo_mismatch_and_snapshot_invalidation() {
    let repo = make_repo("resume_errors", "pub fn calc(x: i32) -> i32 { x + 3 }\n");
    let cp_dir = make_temp_dir("resume_errors_cp");
    let store = CheckpointStore::new(&cp_dir);
    let snap = SubprocessGitBackend.capture_snapshot(&repo).unwrap();
    let repo_fp = compute_repo_identity_fingerprint(&snap.repo_root);
    let now = fixed_time();

    // 1. Missing model (never silently substitutes "m2" for "m1").
    store
        .save(&make_record(
            "op-missing-model",
            &repo_fp,
            snap.fingerprint.as_str(),
            CheckpointStatus::Paused,
            now,
        ))
        .unwrap();
    let provider_missing = MockResumeProvider {
        models: vec!["m2".to_string()],
        reply: "{}".to_string(),
        captured: Arc::new(Mutex::new(Vec::new())),
    };
    let sup_missing = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider_missing,
        ResourceMonitor::new(SimpleProbe),
        Some(store.clone()),
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator)),
    );
    let res_missing = resume_candidate_generation(
        &sup_missing,
        &repo,
        "op-missing-model",
        &default_gen_req("op-missing-model"),
        &ExecutionControls::new(),
        None,
        now,
    )
    .await;
    assert_eq!(res_missing.final_state, OperationState::Paused);
    assert_eq!(
        res_missing.failures[0].kind,
        ExecutionFailureKind::ModelUnavailable
    );
    assert!(res_missing.checkpoint_retained);

    // 2. Repository mismatch.
    store
        .save(&make_record(
            "op-repo-mismatch",
            "wrong-repo-fp",
            snap.fingerprint.as_str(),
            CheckpointStatus::Paused,
            now,
        ))
        .unwrap();
    let res_repo = resume_candidate_generation(
        &sup_missing,
        &repo,
        "op-repo-mismatch",
        &default_gen_req("op-repo-mismatch"),
        &ExecutionControls::new(),
        None,
        now,
    )
    .await;
    assert_eq!(res_repo.final_state, OperationState::Invalidated);
    assert_eq!(res_repo.failures[0].kind, ExecutionFailureKind::Invalidated);
    assert!(res_repo.failures[0].message.contains("repository"));

    // 3. Snapshot invalidation.
    store
        .save(&make_record(
            "op-snap-stale",
            &repo_fp,
            "different-snapshot-fingerprint",
            CheckpointStatus::Paused,
            now,
        ))
        .unwrap();
    let res_snap = resume_candidate_generation(
        &sup_missing,
        &repo,
        "op-snap-stale",
        &default_gen_req("op-snap-stale"),
        &ExecutionControls::new(),
        None,
        now,
    )
    .await;
    assert_eq!(res_snap.final_state, OperationState::Invalidated);
    assert_eq!(res_snap.failures[0].kind, ExecutionFailureKind::Invalidated);
    assert!(res_snap.failures[0].message.contains("snapshot"));

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&cp_dir);
}
