//! Async TUI lifecycle coordinator reusing existing Commit application services.
//!
//! Never duplicates Git, diff, analysis, context, routing, or generation logic.
//! Owns the active generation `JoinHandle` and awaits cooperative cancellation
//! before exiting so no detached background tasks outlive the TUI.

use crate::config::{EffectiveConfig, default_checkpoint_dir};
use crate::diff::parse_snapshot_diff;
use crate::environment::{LocalSystemProbe, collect_ollama_environment};
use crate::generation::{
    GenerationRequest, GenerationResult, ValidationStatus, estimate_prompt_envelope_tokens,
    generate_candidates, resume_candidate_generation,
};
use crate::git::{GitBackend, HeadState, SubprocessGitBackend};
use crate::provider::{OllamaConfig, OllamaProvider};
use crate::routing::{TaskPurpose, TaskRequirements};
use crate::supervisor::{
    CheckpointStore, DEFAULT_EVENT_CHANNEL_CAPACITY, ExecutionControls, ExecutionSupervisor,
    PauseMode, SupervisorConfig, compute_repo_identity_fingerprint, create_event_channel,
};
use crate::tui::clipboard::{ArboardClipboard, ClipboardBackend};
use crate::tui::input::{UiAction, map_key_event};
use crate::tui::state::{
    BannerKind, TuiCheckpointItem, TuiModelItem, TuiRepoSummary, TuiScreen, TuiState,
};
use crate::tui::terminal::TerminalGuard;
use crate::tui::theme::TuiTheme;
use crate::tui::ui::render_app;
use crossterm::event::{Event as CrosstermEvent, EventStream, KeyEventKind};
use futures_util::StreamExt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Launch the interactive terminal UI against `repo_path` using `effective_cfg`.
pub async fn run_tui(repo_path: &Path, effective_cfg: &EffectiveConfig) -> io::Result<()> {
    let provider = OllamaProvider::new(
        OllamaConfig::default()
            .with_endpoint(&effective_cfg.provider_endpoint)
            .with_timeouts(
                effective_cfg.connect_timeout,
                effective_cfg.request_timeout,
                effective_cfg.stream_idle_timeout,
            ),
    )
    .map_err(|e| io::Error::other(e.to_string()))?;

    let checkpoint_store = default_checkpoint_dir().map(CheckpointStore::new);
    let checkpoint_ttl =
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator))
            .checkpoint_ttl;

    let repo_summary = load_repo_summary(&SubprocessGitBackend, repo_path);
    let mut state = TuiState::new(
        repo_summary,
        effective_cfg.profile,
        format!("{:?}", effective_cfg.convention_rules.convention),
        effective_cfg.generation_options.candidate_count,
        effective_cfg.preferred_model.clone(),
    );
    state.message_style = effective_cfg.generation_options.message_style;
    state.default_message_style = effective_cfg.generation_options.message_style;
    state.workload_mode = effective_cfg.workload.mode;
    state.default_workload_mode = effective_cfg.workload.mode;
    state.global_config_path_label = effective_cfg
        .global_config_path
        .as_ref()
        .map(|p| p.display().to_string())
        .or_else(|| crate::config::default_global_config_path().map(|p| p.display().to_string()));

    // One-shot initial checkpoint discovery (no background polling).
    if let Some(store) = &checkpoint_store {
        state.set_checkpoints(scan_checkpoints(store, &state.repo, checkpoint_ttl));
    }

    // Non-blocking initial read-only Ollama inspection.
    let init_cancel = CancellationToken::new();
    let ollama_env = collect_ollama_environment(&provider, &init_cancel).await;
    state.ollama_available = ollama_env.available;
    state.ollama_version = ollama_env.version;
    let loaded_names: std::collections::BTreeSet<String> = ollama_env
        .loaded_models
        .iter()
        .map(|l| l.name.clone())
        .collect();
    state.models = ollama_env
        .installed_models
        .iter()
        .map(|m| {
            let loaded = loaded_names.contains(&m.name);
            let completion_ok = m
                .capabilities
                .as_ref()
                .and_then(|c| c.supports_completion)
                .unwrap_or(false);
            let mut warnings = Vec::new();
            if !completion_ok {
                warnings.push("completion capability unsupported or unknown".to_string());
            }
            if !loaded {
                warnings.push("unloaded; requires load time and memory".to_string());
            }
            TuiModelItem {
                model_id: m.name.clone(),
                loaded,
                eligible: ollama_env.available && completion_ok,
                summary: format!(
                    "size={} quant={}",
                    m.parameter_size.as_deref().unwrap_or("?"),
                    m.quantization_level.as_deref().unwrap_or("?")
                ),
                warnings,
            }
        })
        .collect();

    // Initialize terminal guard (RAII ensures restore on normal exit, errors, and panics).
    let mut guard = TerminalGuard::init()?;
    let mut clipboard = ArboardClipboard::new();
    let theme = TuiTheme::default();
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(150));

    let mut active_task: Option<JoinHandle<()>> = None;
    let mut active_controls: Option<ExecutionControls> = None;
    let mut op_rx: Option<mpsc::Receiver<crate::supervisor::OperationEvent>> = None;
    let mut result_rx: Option<oneshot::Receiver<GenerationResult>> = None;
    let mut gen_started_at: Option<Instant> = None;

    // Initial render.
    guard
        .terminal_mut()
        .draw(|f| render_app(f, &state, &theme))?;
    state.dirty = false;

    while !state.should_quit {
        tokio::select! {
            biased;

            // Drain authoritative completion first so final candidates are never lost.
            res = async {
                match result_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                // Drain any remaining buffered operation events before applying final result.
                if let Some(rx) = op_rx.as_mut() {
                    while let Ok(ev) = rx.try_recv() {
                        state.apply_operation_event(ev);
                    }
                }
                if let Ok(gen_res) = res {
                    state.apply_generation_result(gen_res);
                } else {
                    state.active_generation = false;
                    state.screen = TuiScreen::Error;
                    state.error_title = Some("Generation Task Aborted".to_string());
                    state.error_detail = Some("Background generation ended unexpectedly.".to_string());
                    state.dirty = true;
                }
                if let Some(handle) = active_task.take() {
                    let _ = handle.await;
                }
                if let Some(store) = &checkpoint_store {
                    state.set_checkpoints(scan_checkpoints(store, &state.repo, checkpoint_ttl));
                }
                active_controls = None;
                op_rx = None;
                result_rx = None;
                gen_started_at = None;
            }

            // Supervisor/provider events over bounded channel.
            ev = async {
                match op_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(op_ev) = ev {
                    state.apply_operation_event(op_ev);
                }
            }

            // Keyboard & resize events from Crossterm.
            term_ev = events.next() => {
                match term_ev {
                    Some(Ok(CrosstermEvent::Key(key))) if key.kind == KeyEventKind::Press => {
                        let action = match state.screen {
                            TuiScreen::RegenerateFeedback => handle_feedback_key(&mut state, key),
                            TuiScreen::EditMessage => handle_edit_message_key(&mut state, key),
                            _ => map_key_event(state.screen, key),
                        };
                        handle_ui_action(
                            action,
                            &mut state,
                            &mut clipboard,
                            effective_cfg,
                            repo_path,
                            checkpoint_store.as_ref(),
                            checkpoint_ttl,
                            &mut active_task,
                            &mut active_controls,
                            &mut op_rx,
                            &mut result_rx,
                            &mut gen_started_at,
                        );
                    }
                    Some(Ok(CrosstermEvent::Resize(_, _))) => {
                        state.dirty = true;
                    }
                    Some(Err(err)) => {
                        state.set_banner(BannerKind::Error, format!("Terminal input error: {err}"));
                    }
                    None => {
                        state.should_quit = true;
                    }
                    _ => {}
                }
            }

            // Timer tick refreshes elapsed clock only while actively generating.
            _ = tick.tick() => {
                if state.active_generation
                    && let Some(started) = gen_started_at
                {
                    state.elapsed = started.elapsed();
                    state.dirty = true;
                }
            }
        }

        if state.dirty {
            guard
                .terminal_mut()
                .draw(|f| render_app(f, &state, &theme))?;
            state.dirty = false;
        }
    }

    // Ensure no background task outlives the TUI on exit.
    if let Some(controls) = active_controls.take() {
        controls.cancel_operation();
    }
    if let Some(handle) = active_task.take() {
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }

    guard.restore()
}

#[allow(clippy::too_many_arguments)]
fn handle_ui_action<C: ClipboardBackend>(
    action: UiAction,
    state: &mut TuiState,
    clipboard: &mut C,
    effective_cfg: &EffectiveConfig,
    repo_path: &Path,
    checkpoint_store: Option<&CheckpointStore>,
    checkpoint_ttl: Duration,
    active_task: &mut Option<JoinHandle<()>>,
    active_controls: &mut Option<ExecutionControls>,
    op_rx: &mut Option<mpsc::Receiver<crate::supervisor::OperationEvent>>,
    result_rx: &mut Option<oneshot::Receiver<GenerationResult>>,
    gen_started_at: &mut Option<Instant>,
) {
    match action {
        UiAction::None => {}
        UiAction::MoveUp => {
            if state.screen == TuiScreen::Settings {
                state.settings_move_up();
            } else {
                state.move_up();
            }
        }
        UiAction::MoveDown => {
            if state.screen == TuiScreen::Settings {
                state.settings_move_down();
            } else {
                state.move_down();
            }
        }
        UiAction::ScrollDetailUp => state.scroll_detail_up(4),
        UiAction::ScrollDetailDown => state.scroll_detail_down(4),
        UiAction::ToggleHelp => {
            if state.screen == TuiScreen::Help {
                state.close_help();
            } else {
                state.open_help();
            }
        }
        UiAction::OpenModelSelection => state.open_model_selection(),
        UiAction::OpenSettings => state.open_settings(),
        UiAction::QuickCycleProfile => state.quick_cycle_profile(),
        UiAction::QuickToggleStyle => state.quick_toggle_style(),
        UiAction::SettingsPrev => state.settings_cycle(false),
        UiAction::SettingsNext => state.settings_cycle(true),
        UiAction::ApplySettingsSession => state.apply_settings_session(),
        UiAction::CancelSettings => state.cancel_settings(),
        UiAction::SaveSettingsDefault => {
            let Some(cfg_path) = crate::config::default_global_config_path() else {
                state.set_banner(
                    BannerKind::Error,
                    "Could not determine platform config directory to save defaults.",
                );
                return;
            };
            let mut global_cfg = match crate::config::load_global_config(&cfg_path) {
                Ok(Some(c)) => c,
                Ok(None) => crate::config::GlobalConfig::default(),
                Err(err) => {
                    state.set_banner(
                        BannerKind::Error,
                        format!("Could not load existing config (not overwritten): {err}"),
                    );
                    return;
                }
            };
            let draft = state.settings_draft.clone();
            global_cfg.profile = draft.profile;
            global_cfg.generation.style = draft.message_style;
            global_cfg.provider.preferred_model = draft.model.clone();
            global_cfg.workload.mode = draft.workload_mode;
            match crate::config::save_global_config(&cfg_path, &global_cfg, true) {
                Ok(()) => {
                    state.default_profile = draft.profile;
                    state.default_message_style = draft.message_style;
                    state.default_model = draft.model.clone();
                    state.default_workload_mode = draft.workload_mode;
                    state.profile = draft.profile;
                    state.message_style = draft.message_style;
                    state.generation_strategy = draft.strategy;
                    state.selected_model = draft.model;
                    state.workload_mode = draft.workload_mode;
                    state.global_config_path_label = Some(cfg_path.display().to_string());
                    state.screen = state.settings_return_screen;
                    state.set_banner(
                        BannerKind::Success,
                        format!(
                            "Saved defaults ({:?} · {:?} · {:?}) to {}.",
                            state.default_profile,
                            state.default_message_style,
                            state.default_workload_mode,
                            cfg_path.display()
                        ),
                    );
                }
                Err(err) => {
                    state.set_banner(BannerKind::Error, format!("Failed to save defaults: {err}"));
                }
            }
        }
        UiAction::OpenRecovery => {
            state.repo = load_repo_summary(&SubprocessGitBackend, repo_path);
            let items = checkpoint_store
                .map(|s| scan_checkpoints(s, &state.repo, checkpoint_ttl))
                .unwrap_or_default();
            state.open_recovery(items);
            if checkpoint_store.is_none() {
                state.set_banner(
                    BannerKind::Warning,
                    "Checkpoint directory unavailable in this environment.",
                );
            }
        }
        UiAction::RequestDiscardCheckpoint => {
            if state.screen == TuiScreen::Recovery {
                state.request_discard_confirmation();
            }
        }
        UiAction::ConfirmDiscardYes => {
            if let (Some(store), Some(op_id)) =
                (checkpoint_store, state.discard_target_op_id.clone())
            {
                match store.delete(&op_id) {
                    Ok(()) => {
                        let items = scan_checkpoints(store, &state.repo, checkpoint_ttl);
                        state.discard_target_op_id = None;
                        state.screen = TuiScreen::Recovery;
                        state.set_checkpoints(items);
                        state.set_banner(
                            BannerKind::Info,
                            format!(
                                "Discarded checkpoint '{}'.",
                                crate::tui::state::shorten_operation_id(&op_id)
                            ),
                        );
                    }
                    Err(err) => {
                        state.discard_target_op_id = None;
                        state.screen = TuiScreen::Recovery;
                        state.set_banner(
                            BannerKind::Error,
                            format!("Failed to discard checkpoint: {err}"),
                        );
                    }
                }
            } else {
                state.dismiss_discard_confirmation();
            }
        }
        UiAction::ConfirmDiscardNo => state.dismiss_discard_confirmation(),
        UiAction::ResumeCheckpoint => {
            if state.active_generation {
                return;
            }
            let Some(store) = checkpoint_store.cloned() else {
                state.set_banner(
                    BannerKind::Warning,
                    "Checkpoint directory unavailable in this environment.",
                );
                return;
            };
            // Refresh repo snapshot before deciding whether resume can start.
            state.repo = load_repo_summary(&SubprocessGitBackend, repo_path);
            let refreshed = scan_checkpoints(&store, &state.repo, checkpoint_ttl);
            state.set_checkpoints(refreshed);

            let target_op_id = match state.screen {
                TuiScreen::Recovery => state.selected_checkpoint().map(|c| c.operation_id.clone()),
                TuiScreen::Paused => state.last_operation_id.clone().or_else(|| {
                    state
                        .checkpoints
                        .iter()
                        .find(|c| c.eligible)
                        .map(|c| c.operation_id.clone())
                }),
                _ => None,
            };
            let Some(op_id) = target_op_id else {
                state.set_banner(BannerKind::Warning, "No checkpoint selected to resume.");
                return;
            };

            if let Some(item) = state.checkpoints.iter().find(|c| c.operation_id == op_id)
                && !item.eligible
            {
                state.set_banner(
                    BannerKind::Error,
                    format!("Cannot resume: {}", item.eligibility_reason),
                );
                return;
            }

            let cfg = effective_cfg.clone();
            let repo_buf: PathBuf = repo_path.to_path_buf();
            let staged_file_count = state.repo.staged_files;
            let controls = ExecutionControls::new();
            let (ev_tx, ev_rx) = create_event_channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
            let (res_tx, res_rx) = oneshot::channel();
            let controls_bg = controls.clone();
            let op_id_bg = op_id.clone();

            let handle = tokio::spawn(async move {
                let provider = match OllamaProvider::new(
                    OllamaConfig::default()
                        .with_endpoint(&cfg.provider_endpoint)
                        .with_timeouts(
                            cfg.connect_timeout,
                            cfg.request_timeout,
                            cfg.stream_idle_timeout,
                        ),
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = res_tx.send(make_init_error_result(
                            &op_id_bg,
                            cfg.generation_options.candidate_count,
                            e.to_string(),
                        ));
                        return;
                    }
                };
                let now = SystemTime::now();
                let primary_task = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
                let mut sup_cfg = SupervisorConfig::new(primary_task.clone());
                sup_cfg.policy_inputs = cfg.policy_inputs.clone();
                sup_cfg.overall_deadline = cfg.request_timeout;
                sup_cfg.prompt_envelope_tokens = estimate_prompt_envelope_tokens(
                    &cfg.convention_rules,
                    &cfg.generation_options,
                    staged_file_count,
                );
                sup_cfg.routing_preferences.pinned_model = cfg.preferred_model.clone();

                let supervisor = ExecutionSupervisor::new(
                    SubprocessGitBackend,
                    provider,
                    crate::environment::ResourceMonitor::new(LocalSystemProbe),
                    Some(store),
                    sup_cfg,
                );
                let gen_req = GenerationRequest {
                    operation_id: op_id_bg.clone(),
                    convention_rules: cfg.convention_rules.clone(),
                    options: cfg.generation_options.clone(),
                    task_requirements: primary_task,
                };
                let result = resume_candidate_generation(
                    &supervisor,
                    &repo_buf,
                    &op_id_bg,
                    &gen_req,
                    &controls_bg,
                    Some(&ev_tx),
                    now,
                )
                .await;
                let _ = res_tx.send(result);
            });

            state.begin_generation();
            state.current_phase = "Resuming checkpoint...".to_string();
            state.last_operation_id = Some(op_id);
            *active_task = Some(handle);
            *active_controls = Some(controls);
            *op_rx = Some(ev_rx);
            *result_rx = Some(res_rx);
            *gen_started_at = Some(Instant::now());
        }
        UiAction::Confirm => {
            if state.screen == TuiScreen::ModelSelection {
                state.confirm_selected_model();
            } else if state.screen == TuiScreen::Review {
                state.show_candidate_detail = !state.show_candidate_detail;
                state.dirty = true;
            }
        }
        UiAction::Back => match state.screen {
            TuiScreen::Help => state.close_help(),
            TuiScreen::Recovery => state.close_recovery(),
            TuiScreen::ConfirmDiscardCheckpoint => state.dismiss_discard_confirmation(),
            TuiScreen::ModelSelection => {
                state.screen = state.previous_screen;
                state.dirty = true;
            }
            TuiScreen::GitResult => {
                state.git_pending_plan = None;
                state.git_preview = None;
                state.git_push_after_commit = false;
                state.screen = if state.candidates.is_empty() {
                    TuiScreen::Overview
                } else {
                    TuiScreen::Review
                };
                state.dirty = true;
            }
            TuiScreen::Review | TuiScreen::Paused => {
                state.screen = TuiScreen::Overview;
                state.dirty = true;
            }
            TuiScreen::Error => {
                state.screen = if state.candidates.is_empty() {
                    TuiScreen::Overview
                } else {
                    TuiScreen::Review
                };
                state.dirty = true;
            }
            TuiScreen::RegenerateFeedback => state.cancel_feedback_input(),
            TuiScreen::EditMessage => state.cancel_edit_message(),
            _ => {}
        },
        UiAction::StartEditMessage => {
            state.open_edit_message();
        }
        UiAction::CancelEditMessage => state.cancel_edit_message(),
        UiAction::SaveEditMessage => {
            if let Err(err) = state.apply_user_edit(&effective_cfg.convention_rules) {
                state.set_banner(BannerKind::Warning, err);
            }
        }
        UiAction::CopySelected => {
            if let Some(text) = state.format_selected_message() {
                match clipboard.copy_text(&text) {
                    Ok(()) => {
                        state.set_banner(
                            BannerKind::Success,
                            "Copied full commit message (including body and footers).",
                        );
                    }
                    Err(msg) => {
                        state.set_banner(BannerKind::Error, msg);
                    }
                }
            }
        }
        UiAction::ToggleValidationDetails => state.toggle_validation_details(),
        UiAction::ToggleRevisionHistory => {
            let total = state.candidates.len();
            state.toggle_revision_history();
            let hidden = state.hidden_revision_count();
            if state.show_revision_history {
                state.set_banner(
                    BannerKind::Info,
                    format!("Showing full revision history ({total} candidate(s))."),
                );
            } else if hidden > 0 {
                state.set_banner(
                    BannerKind::Info,
                    format!("Collapsed {hidden} earlier revision(s). Press h to expand."),
                );
            }
        }
        UiAction::RequestGitCommit | UiAction::RequestGitCommitPush => {
            if state.active_generation {
                return;
            }
            let push_after = matches!(action, UiAction::RequestGitCommitPush);
            let Some(cand) = state.selected_candidate() else {
                state.set_banner(BannerKind::Warning, "No candidate selected to commit.");
                return;
            };
            if let Err(msg) = check_candidate_commit_gate(cand) {
                let kind = if cand.validation.status == ValidationStatus::Invalid {
                    BannerKind::Error
                } else {
                    BannerKind::Warning
                };
                state.set_banner(kind, msg);
                return;
            }
            let msg = cand.effective_message_text();
            match crate::git_workflow::plan_commit(
                repo_path,
                crate::git_workflow::CommitRequest {
                    message: msg,
                    validate_conventional: true,
                },
            ) {
                Ok(plan) => {
                    let mut preview = crate::git_workflow::build_preview(&plan);
                    // Preserve candidate quality warnings visibly on the Git confirmation screen
                    // so explicit acceptance never hides advisories from the developer.
                    let has_warnings = !cand.validation.warnings.is_empty();
                    if has_warnings {
                        preview.warnings.push(format!(
                            "Accepting candidate message despite {} quality warning(s):",
                            cand.validation.warnings.len()
                        ));
                        for w in &cand.validation.warnings {
                            preview.warnings.push(format!("[{}] {}", w.code, w.message));
                        }
                    }
                    state.git_pending_plan = Some(plan);
                    state.git_preview = Some(preview);
                    state.git_last_result = None;
                    state.git_push_after_commit = push_after;
                    state.screen = TuiScreen::GitPreview;
                    state.current_phase = if push_after {
                        "Confirm commit (1/2)".to_string()
                    } else if has_warnings {
                        "Confirm commit (with warnings)".to_string()
                    } else {
                        "Confirm commit".to_string()
                    };
                    state.dirty = true;
                }
                Err(err) => {
                    state.set_banner(BannerKind::Error, format!("Commit preview failed: {err}"));
                }
            }
        }
        UiAction::ConfirmGitOperationNo => {
            let was_push_step = state.screen == TuiScreen::GitPushConfirm;
            state.git_pending_plan = None;
            state.git_preview = None;
            state.git_push_after_commit = false;
            if was_push_step {
                state.screen = TuiScreen::GitResult;
                state.set_banner(
                    BannerKind::Info,
                    "Push cancelled. Local commit was created and preserved.",
                );
            } else {
                state.screen = if state.candidates.is_empty() {
                    TuiScreen::Overview
                } else {
                    TuiScreen::Review
                };
                state.set_banner(
                    BannerKind::Info,
                    "Git operation cancelled before execution.",
                );
            }
            state.dirty = true;
        }
        UiAction::ConfirmGitOperationYes => {
            let Some(plan) = state.git_pending_plan.take() else {
                state.screen = TuiScreen::Review;
                state.dirty = true;
                return;
            };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let approval = crate::git_workflow::GitOperationApproval::for_plan(
                &plan,
                crate::git_workflow::ApprovalSource::TuiConfirmation,
                now_ms,
            );
            let svc = crate::git_workflow::GitWorkflowService;

            match plan.kind {
                crate::git_workflow::GitOperationKind::Commit => {
                    match svc.execute_commit(&plan, &approval) {
                        Ok(res) => {
                            state.repo = load_repo_summary(&SubprocessGitBackend, repo_path);
                            state.git_last_result = Some(res);
                            if state.git_push_after_commit {
                                // Step 2 requires its OWN separate preview & confirmation!
                                match crate::git_workflow::plan_push(
                                    repo_path,
                                    crate::git_workflow::PushRequest::default(),
                                ) {
                                    Ok(push_plan) => {
                                        let push_prev =
                                            crate::git_workflow::build_preview(&push_plan);
                                        state.git_pending_plan = Some(push_plan);
                                        state.git_preview = Some(push_prev);
                                        state.screen = TuiScreen::GitPushConfirm;
                                        state.current_phase = "Confirm push (2/2)".to_string();
                                    }
                                    Err(err) => {
                                        state.git_push_after_commit = false;
                                        state.git_preview = None;
                                        state.screen = TuiScreen::GitResult;
                                        state.set_banner(
                                            BannerKind::Warning,
                                            format!(
                                                "Commit succeeded & preserved, but push planning failed: {err}"
                                            ),
                                        );
                                    }
                                }
                            } else {
                                state.git_preview = None;
                                state.screen = TuiScreen::GitResult;
                                state.current_phase = "Commit complete".to_string();
                            }
                            state.dirty = true;
                        }
                        Err(err) => {
                            state.git_push_after_commit = false;
                            state.git_preview = None;
                            state.git_last_result = None;
                            state.error_detail = Some(err.to_string());
                            state.screen = TuiScreen::GitResult;
                            state.set_banner(BannerKind::Error, format!("Commit failed: {err}"));
                        }
                    }
                }
                crate::git_workflow::GitOperationKind::Push => {
                    state.git_push_after_commit = false;
                    state.git_preview = None;
                    match svc.execute_push(&plan, &approval) {
                        Ok(res) => {
                            state.git_last_result = Some(res);
                            state.screen = TuiScreen::GitResult;
                            state.current_phase = "Push complete".to_string();
                            state.set_banner(BannerKind::Success, "Push completed.");
                        }
                        Err(err) => {
                            state.set_banner(
                                BannerKind::Error,
                                format!("Push failed (local commit preserved): {err}"),
                            );
                            if let Some(last) = state.git_last_result.as_mut() {
                                last.warnings.push(format!("push failed: {err}"));
                                last.recovery_hint = Some(
                                    "local commit was preserved; inspect remote divergence before retrying push"
                                        .to_string(),
                                );
                            } else {
                                state.error_detail = Some(err.to_string());
                            }
                            state.screen = TuiScreen::GitResult;
                        }
                    }
                    state.dirty = true;
                }
                _ => {
                    state.git_preview = None;
                    state.screen = TuiScreen::Review;
                    state.dirty = true;
                }
            }
        }
        UiAction::CancelFeedback => state.cancel_feedback_input(),
        UiAction::StartGeneration
        | UiAction::Regenerate
        | UiAction::SubmitFeedback
        | UiAction::SwitchProfileAndRetry
        | UiAction::ApproveExtendedAndRetry => {
            if state.active_generation {
                return;
            }
            let approved_extended_env = if matches!(action, UiAction::ApproveExtendedAndRetry) {
                let prev = state
                    .last_result
                    .as_ref()
                    .and_then(|r| r.diagnostics.profile_recovery.as_ref())
                    .and_then(|rec| rec.extended_approval_preview.clone());
                let Some(preview) = prev else {
                    state.set_banner(
                        BannerKind::Warning,
                        "No Extended workload approval preview is available for this plan.",
                    );
                    return;
                };
                state.workload_mode = preview.requested_mode;
                state.approved_workload_envelope = Some(preview.envelope.clone());
                state.set_banner(
                    BannerKind::Info,
                    format!(
                        "Approved {:?} + {:?} (in<={}, out<={}, dur<={}s, units<={}, batches<={}).",
                        preview.generation_profile,
                        preview.requested_mode,
                        preview.envelope.max_input_tokens,
                        preview.envelope.max_output_tokens,
                        preview.envelope.max_duration_secs,
                        preview.envelope.max_analysis_units,
                        preview.envelope.max_batches,
                    ),
                );
                Some(preview.envelope)
            } else {
                state.workload_mode = effective_cfg.workload.mode;
                state.approved_workload_envelope = None;
                None
            };
            let one_time_override = if matches!(action, UiAction::SwitchProfileAndRetry) {
                let alt = state
                    .last_result
                    .as_ref()
                    .and_then(|r| r.diagnostics.profile_recovery.as_ref())
                    .and_then(|rec| rec.alternatives.first())
                    .map(|a| a.profile);
                let Some(next_profile) = alt else {
                    state.set_banner(
                        BannerKind::Warning,
                        "No compatible profile alternative is available for this plan.",
                    );
                    return;
                };
                state.one_time_profile_override = Some(next_profile);
                state.profile = next_profile;
                state.set_banner(
                    BannerKind::Info,
                    format!(
                        "Using {next_profile:?} for this generation only (saved default {:?} unchanged).",
                        state.default_profile
                    ),
                );
                Some(next_profile)
            } else {
                // Keep active session profile chosen via Settings or quick toggle (`p`).
                state.one_time_profile_override = None;
                None
            };
            // From Review, pressing `r` opens optional multiline feedback entry first.
            if matches!(action, UiAction::Regenerate)
                && state.screen == TuiScreen::Review
                && !state.candidates.is_empty()
            {
                state.open_feedback_input();
                return;
            }
            if !state.can_start_generation() {
                state.set_banner(
                    BannerKind::Warning,
                    "Cannot start generation (check staged changes and local Ollama status).",
                );
                return;
            }
            // If multiple eligible models exist and none is pinned, route user to model selector first.
            let eligible_count = state.models.iter().filter(|m| m.eligible).count();
            if state.selected_model.is_none() && eligible_count > 1 {
                state.set_banner(
                    BannerKind::Info,
                    "Multiple eligible models available — please choose one.",
                );
                state.open_model_selection();
                return;
            }

            let revision_ctx = if matches!(action, UiAction::SubmitFeedback) {
                state.take_revision_context()
            } else {
                state.pending_revision = false;
                None
            };

            let mut cfg = effective_cfg.clone();
            // Always snapshot the user's current session settings before spawning so changing
            // settings later can never mutate an in-flight generation operation.
            cfg.profile = one_time_override.unwrap_or(state.profile);
            cfg.policy_inputs.global_prefs.profile = Some(cfg.profile);
            cfg.generation_options.message_style = state.message_style;
            cfg.preferred_model = state.selected_model.clone();
            let chosen_strategy = state.generation_strategy;
            if let Some(env) = approved_extended_env {
                cfg.workload = crate::policy::ResolvedWorkloadLimits {
                    mode: env.mode,
                    profile: cfg.profile,
                    max_input_tokens: env.max_input_tokens,
                    max_output_tokens: env.max_output_tokens,
                    max_duration_secs: env.max_duration_secs,
                    max_analysis_units: env.max_analysis_units,
                    max_batches: env.max_batches,
                    max_requests: env.max_requests,
                };
                cfg.approve_extended_workload = true;
            }
            if let Some(sel) = &state.selected_model {
                cfg.preferred_model = Some(sel.clone());
            }
            cfg.generation_options.revision = revision_ctx;
            if cfg.generation_options.revision.is_some() {
                // Keep feedback-guided regeneration focused on producing a single revision candidate.
                cfg.generation_options.candidate_count = 1;
            }
            let repo_buf: PathBuf = repo_path.to_path_buf();
            let staged_file_count = state.repo.staged_files;
            let store_opt = checkpoint_store.cloned();
            let controls = ExecutionControls::new();
            let (ev_tx, ev_rx) = create_event_channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
            let (res_tx, res_rx) = oneshot::channel();
            let controls_bg = controls.clone();

            let handle = tokio::spawn(async move {
                let provider = match OllamaProvider::new(
                    OllamaConfig::default()
                        .with_endpoint(&cfg.provider_endpoint)
                        .with_timeouts(
                            cfg.connect_timeout,
                            cfg.request_timeout,
                            cfg.stream_idle_timeout,
                        ),
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = res_tx.send(GenerationResult {
                            operation_id: "op-init-err".to_string(),
                            snapshot_fingerprint: String::new(),
                            final_state: crate::supervisor::OperationState::Failed,
                            candidates: Vec::new(),
                            failures: vec![crate::generation::GenerationFailure {
                                candidate_id: None,
                                kind: crate::supervisor::ExecutionFailureKind::Failed,
                                message: e.to_string(),
                                raw_partial_output: None,
                                usage: None,
                                metrics: None,
                            }],
                            diagnostics: crate::generation::GenerationDiagnostics {
                                operation_id: "op-init-err".to_string(),
                                snapshot_fingerprint: String::new(),
                                estimation_method: "none".to_string(),
                                estimated_input_tokens: 0,
                                valid_evidence_id_count: 0,
                                candidates_requested: cfg.generation_options.candidate_count,
                                candidates_generated: 0,
                                candidates_failed: 1,
                                duplicate_candidates: 0,
                                notes: Vec::new(),
                                context_coverage: None,
                                profile_recovery: None,
                            },
                            human_review_required: true,
                            checkpoint_retained: false,
                        });
                        return;
                    }
                };

                let now = SystemTime::now();
                let op_id = format!(
                    "tui-{}",
                    now.duration_since(UNIX_EPOCH)
                        .unwrap_or(Duration::ZERO)
                        .as_millis()
                );
                // Respect explicit TUI strategy selection (Single / Hierarchical) or consult the
                // shared dry-run planner for Auto. Feedback revisions stay focused single-pass.
                let use_hierarchical = if cfg.generation_options.revision.is_some()
                    || cfg.preferred_model.is_none()
                {
                    false
                } else {
                    match chosen_strategy {
                        crate::tui::state::TuiStrategy::Single => false,
                        crate::tui::state::TuiStrategy::Hierarchical => true,
                        crate::tui::state::TuiStrategy::Auto => {
                            match crate::app::plan_generation_strategy(
                                &SubprocessGitBackend,
                                Some(&provider),
                                LocalSystemProbe,
                                &repo_buf,
                                &cfg,
                                &controls_bg.operation_token(),
                                now,
                            )
                            .await
                            {
                                Ok(p) => {
                                    p.strategy
                                        == crate::hierarchical::ProcessingStrategy::HierarchicalSequential
                                }
                                Err(err) => {
                                    let _ = res_tx.send(make_init_error_result(
                                        &op_id,
                                        cfg.generation_options.candidate_count,
                                        format!("generation planning failed: {err}"),
                                    ));
                                    return;
                                }
                            }
                        }
                    }
                };

                let result = if use_hierarchical {
                    let model_id = cfg.preferred_model.clone().unwrap_or_default();
                    let svc = crate::hierarchical::HierarchicalAnalysisService::new(
                        SubprocessGitBackend,
                        provider,
                        crate::environment::ResourceMonitor::new(LocalSystemProbe),
                        store_opt,
                    )
                    .with_event_sender(ev_tx);
                    let h_limits =
                        crate::hierarchical::HierarchicalBudgetLimits::for_profile_and_workload(
                            cfg.profile,
                            &cfg.workload,
                        );
                    let approval = if cfg.approve_extended_workload
                        && cfg.workload.mode.requires_explicit_approval()
                    {
                        match crate::git::GitBackend::capture_snapshot(
                            &SubprocessGitBackend,
                            &repo_buf,
                        ) {
                            Ok(snap) => {
                                let env = cfg
                                    .workload
                                    .to_envelope(&model_id, snap.fingerprint.as_str());
                                let ts = crate::supervisor::system_time_to_epoch_ms(now);
                                Some(crate::policy::WorkloadApproval::new(
                                    format!("tui-appr-{ts}"),
                                    ts,
                                    "tui:key_e",
                                    env,
                                ))
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    };
                    let h_req = crate::hierarchical::HierarchicalAnalysisRequest {
                        operation_id: op_id,
                        model_id,
                        convention_rules: cfg.convention_rules.clone(),
                        options: cfg.generation_options.clone(),
                        limits: h_limits,
                        policy_inputs: cfg.policy_inputs.clone(),
                    };
                    let h_res = svc
                        .execute_with_approval(
                            &repo_buf,
                            &h_req,
                            approval.as_ref(),
                            &controls_bg,
                            now,
                        )
                        .await;
                    crate::app::hierarchical_into_generation_result(h_res)
                } else {
                    let primary_task = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
                    let mut sup_cfg = SupervisorConfig::new(primary_task.clone());
                    sup_cfg.policy_inputs = cfg.policy_inputs.clone();
                    sup_cfg.overall_deadline = cfg.request_timeout;
                    sup_cfg.prompt_envelope_tokens = estimate_prompt_envelope_tokens(
                        &cfg.convention_rules,
                        &cfg.generation_options,
                        staged_file_count,
                    );
                    sup_cfg.routing_preferences.pinned_model = cfg.preferred_model.clone();

                    let supervisor = ExecutionSupervisor::new(
                        SubprocessGitBackend,
                        provider,
                        crate::environment::ResourceMonitor::new(LocalSystemProbe),
                        store_opt,
                        sup_cfg,
                    );
                    let gen_req = GenerationRequest {
                        operation_id: op_id,
                        convention_rules: cfg.convention_rules.clone(),
                        options: cfg.generation_options.clone(),
                        task_requirements: primary_task,
                    };
                    generate_candidates(
                        &supervisor,
                        &repo_buf,
                        &gen_req,
                        &controls_bg,
                        Some(&ev_tx),
                        now,
                    )
                    .await
                };
                let _ = res_tx.send(result);
            });

            state.begin_generation();
            *active_task = Some(handle);
            *active_controls = Some(controls);
            *op_rx = Some(ev_rx);
            *result_rx = Some(res_rx);
            *gen_started_at = Some(Instant::now());
        }
        UiAction::RequestGracefulPause => {
            if let Some(c) = active_controls.as_ref() {
                c.request_pause(PauseMode::Graceful);
                state.set_banner(
                    BannerKind::Info,
                    "Graceful pause requested (stops after active stage).",
                );
            }
        }
        UiAction::RequestCancelAndPause => {
            if let Some(c) = active_controls.as_ref() {
                c.request_pause(PauseMode::CancelAndPause);
                state.set_banner(
                    BannerKind::Warning,
                    "Cancel-and-pause requested (active stage marked RestartRequired).",
                );
            }
        }
        UiAction::RequestCancel => state.request_cancel_confirmation(),
        UiAction::ConfirmCancelYes => {
            if let Some(c) = active_controls.as_ref() {
                c.cancel_operation();
                state.cancel_requested = true;
                state.current_phase = "Cancelling...".to_string();
                state.screen = TuiScreen::Generating;
                state.dirty = true;
            } else {
                state.should_quit = true;
            }
        }
        UiAction::ConfirmCancelNo => state.dismiss_cancel_confirmation(),
        UiAction::Quit => {
            if state.active_generation {
                state.request_cancel_confirmation();
            } else {
                state.should_quit = true;
            }
        }
    }
}

pub fn handle_edit_message_key(state: &mut TuiState, key: crossterm::event::KeyEvent) -> UiAction {
    use crossterm::event::{KeyCode, KeyModifiers};

    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return UiAction::CancelEditMessage;
    }
    if (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s'))
        || (key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Enter)
    {
        return UiAction::SaveEditMessage;
    }
    match key.code {
        KeyCode::Esc => UiAction::CancelEditMessage,
        KeyCode::Enter => {
            state.edit_insert_newline();
            UiAction::None
        }
        KeyCode::Backspace => {
            state.edit_backspace();
            UiAction::None
        }
        KeyCode::Delete => {
            state.edit_delete();
            UiAction::None
        }
        KeyCode::Left => {
            state.edit_move_left();
            UiAction::None
        }
        KeyCode::Right => {
            state.edit_move_right();
            UiAction::None
        }
        KeyCode::Home => {
            state.edit_move_home();
            UiAction::None
        }
        KeyCode::End => {
            state.edit_move_end();
            UiAction::None
        }
        KeyCode::Char(ch)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            state.edit_insert_char(ch);
            UiAction::None
        }
        _ => UiAction::None,
    }
}

pub fn handle_feedback_key(state: &mut TuiState, key: crossterm::event::KeyEvent) -> UiAction {
    use crossterm::event::{KeyCode, KeyModifiers};

    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return UiAction::CancelFeedback;
    }
    if (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s'))
        || (key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Enter)
    {
        return UiAction::SubmitFeedback;
    }
    match key.code {
        KeyCode::Esc => UiAction::CancelFeedback,
        KeyCode::Enter => {
            state.feedback_insert_newline();
            UiAction::None
        }
        KeyCode::Backspace => {
            state.feedback_backspace();
            UiAction::None
        }
        KeyCode::Delete => {
            state.feedback_delete();
            UiAction::None
        }
        KeyCode::Left => {
            state.feedback_move_left();
            UiAction::None
        }
        KeyCode::Right => {
            state.feedback_move_right();
            UiAction::None
        }
        KeyCode::Home => {
            state.feedback_move_home();
            UiAction::None
        }
        KeyCode::End => {
            state.feedback_move_end();
            UiAction::None
        }
        KeyCode::Char(ch)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            state.feedback_insert_char(ch);
            UiAction::None
        }
        _ => UiAction::None,
    }
}

pub fn load_repo_summary<G: GitBackend>(git: &G, repo_path: &Path) -> TuiRepoSummary {
    let snap = match git.capture_snapshot(repo_path) {
        Ok(s) => s,
        Err(_) => {
            return TuiRepoSummary {
                repo_label: repo_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("repository")
                    .to_string(),
                is_git_repo: false,
                ..Default::default()
            };
        }
    };

    let parsed = parse_snapshot_diff(&snap).ok();
    let repo_label = snap
        .repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repository")
        .to_string();
    let head_label = match &snap.head_state {
        HeadState::Normal { branch_ref, .. } => branch_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(branch_ref)
            .to_string(),
        HeadState::Detached { .. } => "detached HEAD".to_string(),
        HeadState::Unborn { branch_ref } => format!(
            "unborn ({})",
            branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref)
        ),
    };
    let file_previews = snap
        .manifest
        .entries
        .iter()
        .map(|e| format!("{}  {}", e.status.as_code(), e.path.display_lossy()))
        .collect();

    TuiRepoSummary {
        repo_label,
        head_label,
        staged_files: snap.manifest.entries.len(),
        additions: snap.manifest.total_additions,
        deletions: snap.manifest.total_deletions,
        hunks: parsed.as_ref().map(|p| p.total_hunks).unwrap_or(0),
        storage_mode: parsed
            .as_ref()
            .map(|p| if p.is_spooled { "spooled" } else { "in-memory" })
            .unwrap_or("unknown")
            .to_string(),
        is_git_repo: true,
        repo_identity_fingerprint: Some(compute_repo_identity_fingerprint(&snap.repo_root)),
        snapshot_fingerprint: Some(snap.fingerprint.to_string()),
        file_previews,
    }
}

fn scan_checkpoints(
    store: &CheckpointStore,
    repo: &TuiRepoSummary,
    ttl: Duration,
) -> Vec<TuiCheckpointItem> {
    let repo_fp = repo.repo_identity_fingerprint.as_deref().unwrap_or("");
    let snap_fp = repo.snapshot_fingerprint.as_deref();
    store
        .inspect_all(repo_fp, snap_fp, SystemTime::now(), ttl)
        .iter()
        .map(TuiCheckpointItem::from_inspection)
        .collect()
}

/// Ownership-aware candidate acceptance check before entering the Git commit preview workflow.
///
/// Delegates to [`crate::generation::check_candidate_acceptance`]:
/// - User-edited messages are authoritative (stylistic warnings are informational only).
/// - LLM-generated/revised candidates reject genuine structural/integrity failures (`Invalid`).
/// - Git preconditions (staged snapshot, unmerged files, approval fingerprint) remain enforced
///   separately by `git_workflow`.
pub fn check_candidate_commit_gate(
    cand: &crate::generation::CommitMessageCandidate,
) -> Result<(), String> {
    crate::generation::check_candidate_acceptance(cand)
}

fn make_init_error_result(
    op_id: &str,
    candidates_requested: usize,
    message: String,
) -> GenerationResult {
    GenerationResult {
        operation_id: op_id.to_string(),
        snapshot_fingerprint: String::new(),
        final_state: crate::supervisor::OperationState::Failed,
        candidates: Vec::new(),
        failures: vec![crate::generation::GenerationFailure {
            candidate_id: None,
            kind: crate::supervisor::ExecutionFailureKind::Failed,
            message,
            raw_partial_output: None,
            usage: None,
            metrics: None,
        }],
        diagnostics: crate::generation::GenerationDiagnostics {
            operation_id: op_id.to_string(),
            snapshot_fingerprint: String::new(),
            estimation_method: "none".to_string(),
            estimated_input_tokens: 0,
            valid_evidence_id_count: 0,
            candidates_requested,
            candidates_generated: 0,
            candidates_failed: 1,
            duplicate_candidates: 0,
            notes: Vec::new(),
            context_coverage: None,
            profile_recovery: None,
        },
        human_review_required: true,
        checkpoint_retained: false,
    }
}
