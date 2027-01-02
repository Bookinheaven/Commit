//! Pure, Ratatui-independent TUI application state and transitions.
//!
//! Keeps all state transitions independently testable without an actual TTY,
//! clipboard manager, GPU, or running Ollama instance.

use crate::generation::{
    CommitMessageCandidate, GenerationFailure, GenerationResult, MessageStyle,
};
use crate::policy::{ResourceProfile, WorkloadMode};
use crate::provider::ProviderEvent;
use crate::supervisor::{
    CheckpointInspection, ExecutionFailureKind, OperationEvent, OperationEventKind, OperationState,
    StageState,
};
use std::time::Duration;

/// Active screen displayed by the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiScreen {
    Overview,
    Settings,
    ModelSelection,
    Recovery,
    ConfirmDiscardCheckpoint,
    Generating,
    ConfirmCancel,
    Review,
    RegenerateFeedback,
    EditMessage,
    GitPreview,
    GitPushConfirm,
    GitResult,
    Paused,
    Error,
    Help,
}

/// Non-sensitive summary of a checkpoint displayed in the recovery screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiCheckpointItem {
    pub operation_id: String,
    pub short_id: String,
    pub created_label: String,
    pub updated_label: String,
    pub status_label: String,
    pub completed_stages_label: String,
    pub pending_or_interrupted_label: String,
    pub profile_label: String,
    pub eligible: bool,
    pub eligibility_reason: String,
    pub batch_summary_label: Option<String>,
    pub partition_summary_label: Option<String>,
    pub usage_summary_label: Option<String>,
    pub interruption_label: Option<String>,
}

impl TuiCheckpointItem {
    /// Convert a supervisor [`CheckpointInspection`] into non-sensitive display metadata.
    pub fn from_inspection(item: &CheckpointInspection) -> Self {
        let short_id = shorten_operation_id(&item.operation_id);
        let eligible = item.is_eligible();

        if let Some(rec) = &item.record {
            let total_stages = rec.route_stages.len();
            let completed_ids: Vec<String> = rec
                .completed_stages
                .iter()
                .map(|s| format!("#{}", s.stage_id))
                .collect();
            let completed_stages_label = if completed_ids.is_empty() {
                format!("0/{total_stages} (none)")
            } else {
                format!(
                    "{}/{} ({})",
                    completed_ids.len(),
                    total_stages,
                    completed_ids.join(", ")
                )
            };

            let pending_or_interrupted_label = if let Some(id) = rec.interrupted_stage_id {
                format!("stage #{id} (interrupted)")
            } else if let Some(id) = rec.pending_stage_id {
                format!("stage #{id} (pending)")
            } else if let Some((id, st)) = rec
                .stage_states
                .iter()
                .find(|(_, s)| matches!(s, StageState::RestartRequired | StageState::Pending))
            {
                format!("stage #{id} ({st:?})")
            } else {
                "none".to_string()
            };

            let (status_label, eligibility_reason) = match &item.issue {
                None => (
                    format!("{:?}", rec.status),
                    "eligible (revalidated on resume)".to_string(),
                ),
                Some(issue) => (issue.label().to_string(), issue.description()),
            };

            let meta = &rec.execution_metadata;
            let batch_summary_label = (meta.batch_count > 0)
                .then(|| format!("{}/{} completed", meta.completed_batches, meta.batch_count));
            let partition_summary_label = (meta.planned_partitions > 0).then(|| {
                format!(
                    "{}/{} analyzed ({} failed)",
                    meta.analyzed_partitions, meta.planned_partitions, meta.failed_partitions
                )
            });
            let usage_summary_label = (meta.cumulative_requests_executed > 0
                || meta.cumulative_input_tokens > 0
                || meta.cumulative_output_tokens > 0)
                .then(|| {
                    format!(
                        "{} reqs  ·  in={} out={} tok",
                        meta.cumulative_requests_executed,
                        meta.cumulative_input_tokens,
                        meta.cumulative_output_tokens
                    )
                });
            let interruption_label = meta.interruption_kind.as_ref().map(|k| {
                let kind_tag = if meta.is_temporary_pause {
                    "temporary"
                } else {
                    "non-temporary"
                };
                match &meta.interruption_reason {
                    Some(r) => format!("{k} ({kind_tag}): {r}"),
                    None => format!("{k} ({kind_tag})"),
                }
            });

            Self {
                operation_id: item.operation_id.clone(),
                short_id,
                created_label: format_epoch_ms_utc(rec.created_at_epoch_ms),
                updated_label: format_epoch_ms_utc(rec.updated_at_epoch_ms),
                status_label,
                completed_stages_label,
                pending_or_interrupted_label,
                profile_label: format!("{:?}", rec.resource_profile),
                eligible,
                eligibility_reason,
                batch_summary_label,
                partition_summary_label,
                usage_summary_label,
                interruption_label,
            }
        } else {
            let (status_label, eligibility_reason) = match &item.issue {
                Some(issue) => (issue.label().to_string(), issue.description()),
                None => (
                    "Unreadable".to_string(),
                    "checkpoint record could not be loaded".to_string(),
                ),
            };
            Self {
                operation_id: item.operation_id.clone(),
                short_id,
                created_label: "n/a".to_string(),
                updated_label: "n/a".to_string(),
                status_label,
                completed_stages_label: "n/a".to_string(),
                pending_or_interrupted_label: "n/a".to_string(),
                profile_label: "n/a".to_string(),
                eligible: false,
                eligibility_reason,
                batch_summary_label: None,
                partition_summary_label: None,
                usage_summary_label: None,
                interruption_label: None,
            }
        }
    }
}

/// Shorten an operation identifier for compact list rendering.
pub fn shorten_operation_id(op_id: &str) -> String {
    if op_id.chars().count() <= 18 {
        return op_id.to_string();
    }
    let chars: Vec<char> = op_id.chars().collect();
    let head: String = chars[..9].iter().collect();
    let tail: String = chars[chars.len() - 6..].iter().collect();
    format!("{head}..{tail}")
}

/// Format Unix epoch milliseconds as UTC `YYYY-MM-DD HH:MM:SSZ` without extra dependencies.
pub fn format_epoch_ms_utc(epoch_ms: u64) -> String {
    if epoch_ms == 0 {
        return "n/a".to_string();
    }
    let total_secs = epoch_ms / 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}Z")
}

/// Compact model entry displayed in the model-selection view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiModelItem {
    pub model_id: String,
    pub loaded: bool,
    pub eligible: bool,
    pub summary: String,
    pub warnings: Vec<String>,
}

/// Compact overview of repository & staged changes on the initial screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuiRepoSummary {
    pub repo_label: String,
    pub head_label: String,
    pub staged_files: usize,
    pub additions: u64,
    pub deletions: u64,
    pub hunks: usize,
    pub storage_mode: String,
    pub is_git_repo: bool,
    pub repo_identity_fingerprint: Option<String>,
    pub snapshot_fingerprint: Option<String>,
    pub file_previews: Vec<String>,
}

/// Transient feedback banner shown in status area (never replaces authoritative results).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BannerKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusBanner {
    pub kind: BannerKind,
    pub message: String,
}

/// Generation execution strategy selectable in TUI settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiStrategy {
    #[default]
    Auto,
    Single,
    Hierarchical,
}

impl TuiStrategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Single => "Single",
            Self::Hierarchical => "Hierarchical",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Single,
            Self::Single => Self::Hierarchical,
            Self::Hierarchical => Self::Auto,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Auto => Self::Hierarchical,
            Self::Single => Self::Auto,
            Self::Hierarchical => Self::Single,
        }
    }
}

/// Editable draft inside `TuiScreen::Settings` (never mutates live settings until applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationSettingsDraft {
    pub profile: ResourceProfile,
    pub message_style: MessageStyle,
    pub strategy: TuiStrategy,
    pub model: Option<String>,
    pub workload_mode: WorkloadMode,
}

impl Default for GenerationSettingsDraft {
    fn default() -> Self {
        Self {
            profile: ResourceProfile::Balanced,
            message_style: MessageStyle::Detailed,
            strategy: TuiStrategy::Auto,
            model: None,
            workload_mode: WorkloadMode::Standard,
        }
    }
}

/// Pure UI state holding view selection, streaming preview, and authoritative results.
#[derive(Debug, Clone)]
pub struct TuiState {
    pub screen: TuiScreen,
    pub previous_screen: TuiScreen,
    pub should_quit: bool,
    pub dirty: bool,

    // Context & configuration metadata (read-only view).
    pub app_version: String,
    pub repo: TuiRepoSummary,
    pub profile: ResourceProfile,
    pub default_profile: ResourceProfile,
    pub one_time_profile_override: Option<ResourceProfile>,
    pub message_style: MessageStyle,
    pub default_message_style: MessageStyle,
    pub generation_strategy: TuiStrategy,
    /// Workload mode governing optional cumulative budgets (strictly separate from `profile`).
    pub workload_mode: WorkloadMode,
    pub default_workload_mode: WorkloadMode,
    pub approved_workload_envelope: Option<crate::policy::WorkloadEnvelope>,
    pub convention_label: String,
    pub candidate_count: usize,
    pub ollama_available: bool,
    pub ollama_version: Option<String>,
    pub selected_model: Option<String>,
    pub default_model: Option<String>,
    pub model_pinned_explicitly: bool,
    pub global_config_path_label: Option<String>,

    // Generation Settings screen draft state.
    pub settings_cursor: usize,
    pub settings_draft: GenerationSettingsDraft,
    pub settings_return_screen: TuiScreen,

    // Model selector state.
    pub models: Vec<TuiModelItem>,
    pub model_cursor: usize,

    // Checkpoint recovery state.
    pub checkpoints: Vec<TuiCheckpointItem>,
    pub checkpoint_cursor: usize,
    pub recovery_return_screen: TuiScreen,
    pub discard_target_op_id: Option<String>,
    pub last_operation_id: Option<String>,

    // Generation progress state (no fake percentages!).
    pub operation_state: OperationState,
    pub current_phase: String,
    pub elapsed: Duration,
    pub streaming_preview: String,
    pub live_input_tokens: Option<u64>,
    pub live_output_tokens: Option<u64>,
    pub dropped_events: usize,
    pub warnings: Vec<String>,
    pub cancel_requested: bool,
    pub active_generation: bool,

    // Authoritative generation outcome & candidate review state.
    pub last_result: Option<GenerationResult>,
    pub candidates: Vec<CommitMessageCandidate>,
    pub failures: Vec<GenerationFailure>,
    pub candidate_cursor: usize,
    pub candidate_scroll: u16,
    pub show_candidate_detail: bool,
    pub show_validation_details: bool,
    pub show_revision_history: bool,
    pub error_title: Option<String>,
    pub error_detail: Option<String>,
    pub partial_output: Option<String>,
    pub checkpoint_retained: bool,
    pub banner: Option<StatusBanner>,

    // Feedback-guided regeneration state (scoped to the current session).
    pub feedback_target_candidate_id: Option<String>,
    pub feedback_target_index: Option<usize>,
    pub feedback_target_subject: Option<String>,
    pub feedback_input: String,
    pub feedback_cursor_char: usize,
    pub pending_revision: bool,

    // Inline commit-message editor state (authoritative user edits).
    pub edit_target_candidate_id: Option<String>,
    pub edit_target_index: Option<usize>,
    pub edit_input: String,
    pub edit_cursor_char: usize,

    // Human-approved Git workflow state (never executes automatically).
    pub git_pending_plan: Option<crate::git_workflow::GitOperationPlan>,
    pub git_preview: Option<crate::git_workflow::GitOperationPreview>,
    pub git_last_result: Option<crate::git_workflow::GitOperationResult>,
    pub git_push_after_commit: bool,
}

impl TuiState {
    pub fn new(
        repo: TuiRepoSummary,
        profile: ResourceProfile,
        convention_label: String,
        candidate_count: usize,
        selected_model: Option<String>,
    ) -> Self {
        let model_pinned_explicitly = selected_model.is_some();
        Self {
            screen: TuiScreen::Overview,
            previous_screen: TuiScreen::Overview,
            should_quit: false,
            dirty: true,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            repo,
            profile,
            default_profile: profile,
            one_time_profile_override: None,
            message_style: MessageStyle::Detailed,
            default_message_style: MessageStyle::Detailed,
            generation_strategy: TuiStrategy::Auto,
            workload_mode: WorkloadMode::Standard,
            default_workload_mode: WorkloadMode::Standard,
            approved_workload_envelope: None,
            convention_label,
            candidate_count,
            ollama_available: false,
            ollama_version: None,
            default_model: selected_model.clone(),
            settings_draft: GenerationSettingsDraft {
                profile,
                message_style: MessageStyle::Detailed,
                strategy: TuiStrategy::Auto,
                model: selected_model.clone(),
                workload_mode: WorkloadMode::Standard,
            },
            selected_model,
            model_pinned_explicitly,
            global_config_path_label: None,
            settings_cursor: 0,
            settings_return_screen: TuiScreen::Overview,
            models: Vec::new(),
            model_cursor: 0,
            checkpoints: Vec::new(),
            checkpoint_cursor: 0,
            recovery_return_screen: TuiScreen::Overview,
            discard_target_op_id: None,
            last_operation_id: None,
            operation_state: OperationState::Created,
            current_phase: "Idle".to_string(),
            elapsed: Duration::ZERO,
            streaming_preview: String::new(),
            live_input_tokens: None,
            live_output_tokens: None,
            dropped_events: 0,
            warnings: Vec::new(),
            cancel_requested: false,
            active_generation: false,
            last_result: None,
            candidates: Vec::new(),
            failures: Vec::new(),
            candidate_cursor: 0,
            candidate_scroll: 0,
            show_candidate_detail: true,
            show_validation_details: true,
            show_revision_history: false,
            error_title: None,
            error_detail: None,
            partial_output: None,
            checkpoint_retained: false,
            banner: None,
            feedback_target_candidate_id: None,
            feedback_target_index: None,
            feedback_target_subject: None,
            feedback_input: String::new(),
            feedback_cursor_char: 0,
            pending_revision: false,
            edit_target_candidate_id: None,
            edit_target_index: None,
            edit_input: String::new(),
            edit_cursor_char: 0,
            git_pending_plan: None,
            git_preview: None,
            git_last_result: None,
            git_push_after_commit: false,
        }
    }

    pub fn set_banner(&mut self, kind: BannerKind, message: impl Into<String>) {
        self.banner = Some(StatusBanner {
            kind,
            message: message.into(),
        });
        self.dirty = true;
    }

    pub fn open_help(&mut self) {
        if self.screen != TuiScreen::Help {
            self.previous_screen = self.screen;
            self.screen = TuiScreen::Help;
            self.dirty = true;
        }
    }

    pub fn close_help(&mut self) {
        if self.screen == TuiScreen::Help {
            self.screen = self.previous_screen;
            self.dirty = true;
        }
    }

    pub fn open_model_selection(&mut self) {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot change model while generation is active.",
            );
            return;
        }
        if self.screen != TuiScreen::ModelSelection {
            self.previous_screen = self.screen;
            self.screen = TuiScreen::ModelSelection;
            if let Some(sel) = &self.selected_model
                && let Some(idx) = self.models.iter().position(|m| &m.model_id == sel)
            {
                self.model_cursor = idx;
            }
            self.dirty = true;
        }
    }

    pub fn move_up(&mut self) {
        match self.screen {
            TuiScreen::ModelSelection if self.model_cursor > 0 => {
                self.model_cursor -= 1;
                self.dirty = true;
            }
            TuiScreen::Recovery if self.checkpoint_cursor > 0 => {
                self.checkpoint_cursor -= 1;
                self.dirty = true;
            }
            TuiScreen::Review => {
                let vis = self.visible_candidate_indices();
                if let Some(pos) = vis.iter().position(|&i| i == self.candidate_cursor)
                    && pos > 0
                {
                    self.candidate_cursor = vis[pos - 1];
                    self.candidate_scroll = 0;
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    pub fn move_down(&mut self) {
        match self.screen {
            TuiScreen::ModelSelection if self.model_cursor + 1 < self.models.len() => {
                self.model_cursor += 1;
                self.dirty = true;
            }
            TuiScreen::Recovery if self.checkpoint_cursor + 1 < self.checkpoints.len() => {
                self.checkpoint_cursor += 1;
                self.dirty = true;
            }
            TuiScreen::Review => {
                let vis = self.visible_candidate_indices();
                if let Some(pos) = vis.iter().position(|&i| i == self.candidate_cursor)
                    && pos + 1 < vis.len()
                {
                    self.candidate_cursor = vis[pos + 1];
                    self.candidate_scroll = 0;
                    self.dirty = true;
                }
            }
            _ => {}
        }
    }

    pub fn set_checkpoints(&mut self, items: Vec<TuiCheckpointItem>) {
        self.checkpoints = items;
        if self.checkpoints.is_empty() {
            self.checkpoint_cursor = 0;
        } else if self.checkpoint_cursor >= self.checkpoints.len() {
            self.checkpoint_cursor = self.checkpoints.len() - 1;
        }
        self.dirty = true;
    }

    pub fn open_recovery(&mut self, items: Vec<TuiCheckpointItem>) {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot open recovery while generation is active.",
            );
            return;
        }
        if self.screen != TuiScreen::Recovery {
            self.recovery_return_screen = self.screen;
            self.screen = TuiScreen::Recovery;
        }
        self.set_checkpoints(items);
        self.dirty = true;
    }

    pub fn close_recovery(&mut self) {
        if self.screen == TuiScreen::Recovery {
            self.screen = self.recovery_return_screen;
            self.dirty = true;
        }
    }

    pub fn selected_checkpoint(&self) -> Option<&TuiCheckpointItem> {
        self.checkpoints.get(self.checkpoint_cursor)
    }

    pub fn recoverable_checkpoint_count(&self) -> usize {
        self.checkpoints.iter().filter(|c| c.eligible).count()
    }

    pub fn request_discard_confirmation(&mut self) {
        if self.screen == TuiScreen::Recovery
            && let Some(cp) = self.selected_checkpoint()
        {
            self.discard_target_op_id = Some(cp.operation_id.clone());
            self.screen = TuiScreen::ConfirmDiscardCheckpoint;
            self.dirty = true;
        }
    }

    pub fn dismiss_discard_confirmation(&mut self) {
        if self.screen == TuiScreen::ConfirmDiscardCheckpoint {
            self.discard_target_op_id = None;
            self.screen = TuiScreen::Recovery;
            self.dirty = true;
        }
    }

    pub fn scroll_detail_down(&mut self, lines: u16) {
        if self.screen == TuiScreen::Review {
            self.candidate_scroll = self.candidate_scroll.saturating_add(lines);
            self.dirty = true;
        }
    }

    pub fn scroll_detail_up(&mut self, lines: u16) {
        if self.screen == TuiScreen::Review {
            self.candidate_scroll = self.candidate_scroll.saturating_sub(lines);
            self.dirty = true;
        }
    }

    pub fn confirm_selected_model(&mut self) -> Option<String> {
        let item = self.models.get(self.model_cursor)?;
        if !item.eligible {
            self.set_banner(
                BannerKind::Warning,
                format!("Model '{}' is not eligible for generation.", item.model_id),
            );
            return None;
        }
        let chosen = item.model_id.clone();
        self.selected_model = Some(chosen.clone());
        self.model_pinned_explicitly = true;
        self.screen = self.previous_screen;
        self.set_banner(BannerKind::Info, format!("Selected model: {chosen}"));
        Some(chosen)
    }

    pub fn selected_candidate(&self) -> Option<&CommitMessageCandidate> {
        self.candidates.get(self.candidate_cursor)
    }

    pub fn can_start_generation(&self) -> bool {
        self.repo.is_git_repo
            && self.repo.staged_files > 0
            && self.ollama_available
            && !self.active_generation
    }

    pub fn begin_generation(&mut self) {
        self.active_generation = true;
        self.cancel_requested = false;
        self.screen = TuiScreen::Generating;
        self.operation_state = OperationState::Preparing;
        self.current_phase = phase_label(OperationState::Preparing).to_string();
        self.elapsed = Duration::ZERO;
        self.streaming_preview.clear();
        self.live_input_tokens = None;
        self.live_output_tokens = None;
        self.dropped_events = 0;
        self.error_title = None;
        self.error_detail = None;
        self.partial_output = None;
        self.banner = None;
        self.dirty = true;
    }

    pub fn request_cancel_confirmation(&mut self) {
        if self.active_generation && self.screen != TuiScreen::ConfirmCancel {
            self.previous_screen = self.screen;
            self.screen = TuiScreen::ConfirmCancel;
            self.dirty = true;
        }
    }

    pub fn dismiss_cancel_confirmation(&mut self) {
        if self.screen == TuiScreen::ConfirmCancel {
            self.screen = self.previous_screen;
            self.dirty = true;
        }
    }

    /// Apply a supervisor/provider event (never treated as overriding final `GenerationResult`).
    pub fn apply_operation_event(&mut self, event: OperationEvent) {
        match event.kind {
            OperationEventKind::OperationStateChanged { to, detail, .. } => {
                self.operation_state = to;
                if matches!(
                    to,
                    OperationState::Pausing
                        | OperationState::Paused
                        | OperationState::Resuming
                        | OperationState::Executing
                ) && !detail.is_empty()
                {
                    self.current_phase = detail.clone();
                    if to == OperationState::Resuming {
                        self.streaming_preview.clear();
                    }
                } else {
                    self.current_phase = phase_label(to).to_string();
                }
                if matches!(to, OperationState::Cancelling | OperationState::Cancelled) {
                    self.cancel_requested = true;
                }
                if !detail.is_empty() && matches!(to, OperationState::Invalidated) {
                    self.error_detail = Some(detail);
                }
            }
            OperationEventKind::StageStateChanged { to, .. } => {
                if to == crate::supervisor::StageState::Running {
                    // Start each sequential analysis/synthesis stage with a clean preview.
                    self.streaming_preview.clear();
                }
            }
            OperationEventKind::Provider { event, .. } => match *event {
                ProviderEvent::TextDelta { text } => {
                    // Bound streaming preview buffer to keep memory small.
                    if self.streaming_preview.len() < 16_384 {
                        self.streaming_preview.push_str(&text);
                    }
                }
                ProviderEvent::Usage(usage) => {
                    self.live_input_tokens = usage.input_tokens;
                    self.live_output_tokens = usage.output_tokens;
                }
                ProviderEvent::Warning { message, .. } => {
                    self.warnings.push(message);
                }
                ProviderEvent::Failed {
                    partial_text,
                    message,
                    ..
                } => {
                    if !partial_text.is_empty() {
                        self.partial_output = Some(partial_text);
                    }
                    if !message.is_empty() {
                        self.error_detail = Some(message);
                    }
                }
                _ => {}
            },
            OperationEventKind::Warning { message, .. } => {
                self.warnings.push(message);
            }
            OperationEventKind::SnapshotInvalidated { reason } => {
                self.operation_state = OperationState::Invalidated;
                self.error_title = Some("Staged Snapshot Changed".to_string());
                self.error_detail = Some(reason);
            }
            OperationEventKind::Failed { message, .. } => {
                self.error_detail = Some(message);
            }
            _ => {}
        }
        self.dirty = true;
    }

    /// Apply the authoritative [`GenerationResult`] when generation completes or stops.
    pub fn apply_generation_result(&mut self, result: GenerationResult) {
        self.active_generation = false;
        self.operation_state = result.final_state;
        self.checkpoint_retained = result.checkpoint_retained;
        self.last_operation_id = Some(result.operation_id.clone());
        self.failures = result.failures.clone();

        match result.final_state {
            OperationState::Completed if !result.candidates.is_empty() => {
                if self.pending_revision && !self.candidates.is_empty() {
                    let start_idx = self.candidates.len();
                    for mut cand in result.candidates.clone() {
                        // Ensure revised candidate IDs stay unique across repeated regenerations.
                        if self
                            .candidates
                            .iter()
                            .any(|existing| existing.candidate_id == cand.candidate_id)
                        {
                            cand.candidate_id =
                                format!("{}-v{}", cand.candidate_id, self.candidates.len() + 1);
                        }
                        self.candidates.push(cand);
                    }
                    self.candidate_cursor = start_idx;
                    self.candidate_scroll = 0;
                    self.show_candidate_detail = true;
                    self.current_phase = "Candidate review".to_string();
                    self.screen = TuiScreen::Review;
                    self.set_banner(
                        BannerKind::Success,
                        format!(
                            "Added {} revised candidate(s) (total: {}). Compare with ↑/↓.",
                            result.candidates.len(),
                            self.candidates.len()
                        ),
                    );
                } else {
                    self.candidates = result.candidates.clone();
                    self.candidate_cursor = 0;
                    self.candidate_scroll = 0;
                    self.show_candidate_detail = true;
                    self.current_phase = "Candidate review".to_string();
                    self.screen = TuiScreen::Review;
                    self.set_banner(
                        BannerKind::Success,
                        format!(
                            "Generated {} candidate(s). Human review required.",
                            self.candidates.len()
                        ),
                    );
                }
                self.pending_revision = false;
            }
            OperationState::Paused => {
                self.pending_revision = false;
                self.current_phase = "Paused".to_string();
                self.screen = TuiScreen::Paused;
                self.set_banner(
                    BannerKind::Warning,
                    "Operation paused cleanly; checkpoint retained.",
                );
            }
            OperationState::Cancelled => {
                self.pending_revision = false;
                self.current_phase = "Cancelled".to_string();
                self.error_title = Some("Generation Cancelled".to_string());
                self.error_detail = Some(
                    "Client stream cancelled. Note: Ollama server-side abort is best-effort."
                        .to_string(),
                );
                self.partial_output = result
                    .failures
                    .first()
                    .and_then(|f| f.raw_partial_output.clone());
                self.screen = TuiScreen::Error;
            }
            OperationState::Invalidated => {
                self.pending_revision = false;
                self.current_phase = "Invalidated".to_string();
                let first = result.failures.first();
                self.error_title = Some("Snapshot Invalidated".to_string());
                self.error_detail = first.map(|f| f.message.clone()).or_else(|| {
                    Some("Staged index or HEAD changed during generation.".to_string())
                });
                self.partial_output = first.and_then(|f| f.raw_partial_output.clone());
                self.screen = TuiScreen::Error;
            }
            _ => {
                self.pending_revision = false;
                self.current_phase = "Failed".to_string();
                let first = result.failures.first();
                self.error_title = Some(match first.map(|f| f.kind) {
                    Some(ExecutionFailureKind::TimedOut) => "Generation Timed Out".to_string(),
                    Some(ExecutionFailureKind::ModelUnavailable) => "Model Unavailable".to_string(),
                    _ => "Generation Failed".to_string(),
                });
                self.error_detail = first
                    .map(|f| f.message.clone())
                    .or_else(|| Some("No valid candidate produced.".to_string()));
                self.partial_output = first.and_then(|f| f.raw_partial_output.clone());
                self.screen = TuiScreen::Error;
            }
        }
        self.last_result = Some(result);
        self.dirty = true;
    }

    pub fn format_selected_message(&self) -> Option<String> {
        self.selected_candidate()
            .map(CommitMessageCandidate::effective_message_text)
    }

    /// Open the Generation Settings screen seeded from the current session settings.
    pub fn open_settings(&mut self) {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Active generation uses its captured snapshot; settings open after it completes.",
            );
            return;
        }
        if self.screen != TuiScreen::Settings {
            self.settings_return_screen = self.screen;
            self.screen = TuiScreen::Settings;
        }
        self.settings_cursor = 0;
        self.settings_draft = GenerationSettingsDraft {
            profile: self.profile,
            message_style: self.message_style,
            strategy: self.generation_strategy,
            model: self.selected_model.clone(),
            workload_mode: self.workload_mode,
        };
        self.dirty = true;
    }

    /// Cancel unsaved edits in Generation Settings and return to the previous screen.
    pub fn cancel_settings(&mut self) {
        if self.screen == TuiScreen::Settings {
            self.screen = self.settings_return_screen;
            self.dirty = true;
        }
    }

    /// Apply draft settings to the current session only (never writes `config.toml`).
    pub fn apply_settings_session(&mut self) {
        self.profile = self.settings_draft.profile;
        self.message_style = self.settings_draft.message_style;
        self.generation_strategy = self.settings_draft.strategy;
        self.selected_model = self.settings_draft.model.clone();
        self.workload_mode = self.settings_draft.workload_mode;
        self.screen = self.settings_return_screen;
        self.set_banner(
            BannerKind::Success,
            format!(
                "Session settings updated: {:?} · {:?} · {} (saved defaults unchanged).",
                self.profile,
                self.message_style,
                self.generation_strategy.label(),
            ),
        );
    }

    pub fn settings_move_up(&mut self) {
        if self.settings_cursor > 0 {
            self.settings_cursor -= 1;
            self.dirty = true;
        }
    }

    pub fn settings_move_down(&mut self) {
        if self.settings_cursor < 4 {
            self.settings_cursor += 1;
            self.dirty = true;
        }
    }

    pub fn settings_cycle(&mut self, forward: bool) {
        match self.settings_cursor {
            0 => {
                self.settings_draft.profile = if forward {
                    next_profile(self.settings_draft.profile)
                } else {
                    prev_profile(self.settings_draft.profile)
                };
            }
            1 => {
                self.settings_draft.message_style = match self.settings_draft.message_style {
                    MessageStyle::Detailed => MessageStyle::Concise,
                    MessageStyle::Concise => MessageStyle::Detailed,
                };
            }
            2 => {
                self.settings_draft.strategy = if forward {
                    self.settings_draft.strategy.next()
                } else {
                    self.settings_draft.strategy.prev()
                };
            }
            3 => {
                let mut options: Vec<Option<String>> = vec![None];
                for m in &self.models {
                    if m.eligible || !options.iter().any(|o| o.as_deref() == Some(&m.model_id)) {
                        options.push(Some(m.model_id.clone()));
                    }
                }
                if let Some(cur) = &self.settings_draft.model
                    && !options.iter().any(|o| o.as_ref() == Some(cur))
                {
                    options.push(Some(cur.clone()));
                }
                let pos = options
                    .iter()
                    .position(|o| o == &self.settings_draft.model)
                    .unwrap_or(0);
                let next_pos = if forward {
                    (pos + 1) % options.len()
                } else {
                    (pos + options.len() - 1) % options.len()
                };
                self.settings_draft.model = options[next_pos].clone();
            }
            4 => {
                self.settings_draft.workload_mode = match self.settings_draft.workload_mode {
                    WorkloadMode::Standard => WorkloadMode::Extended,
                    WorkloadMode::Extended | WorkloadMode::Custom => WorkloadMode::Standard,
                };
            }
            _ => {}
        }
        self.dirty = true;
    }

    /// Cycle active session profile (`Simple` -> `Balanced` -> `Quality`) without touching disk.
    pub fn quick_cycle_profile(&mut self) {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot change profile while generation is active.",
            );
            return;
        }
        self.profile = next_profile(self.profile);
        let note = if self.profile == self.default_profile {
            "matches saved default"
        } else {
            "session only — saved default unchanged"
        };
        self.set_banner(
            BannerKind::Info,
            format!("Profile: {:?} ({note}).", self.profile),
        );
    }

    /// Toggle active session message style (`Detailed` <-> `Concise`) without touching disk.
    pub fn quick_toggle_style(&mut self) {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot change style while generation is active.",
            );
            return;
        }
        self.message_style = match self.message_style {
            MessageStyle::Detailed => MessageStyle::Concise,
            MessageStyle::Concise => MessageStyle::Detailed,
        };
        let note = if self.message_style == self.default_message_style {
            "matches saved default"
        } else {
            "session only — saved default unchanged"
        };
        self.set_banner(
            BannerKind::Info,
            format!("Style: {:?} ({note}).", self.message_style),
        );
    }

    /// Open the inline commit-message editor pre-populated with the selected candidate's exact text.
    pub fn open_edit_message(&mut self) -> bool {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot edit message while generation is active.",
            );
            return false;
        }
        let Some(cand) = self.candidates.get(self.candidate_cursor) else {
            return false;
        };
        let text = cand.effective_message_text();
        self.edit_target_candidate_id = Some(cand.candidate_id.clone());
        self.edit_target_index = Some(self.candidate_cursor);
        self.edit_cursor_char = text.chars().count();
        self.edit_input = text;
        self.screen = TuiScreen::EditMessage;
        self.dirty = true;
        true
    }

    /// Cancel inline editing and return to Review without modifying any candidate.
    pub fn cancel_edit_message(&mut self) {
        self.edit_target_candidate_id = None;
        self.edit_target_index = None;
        self.edit_input.clear();
        self.edit_cursor_char = 0;
        if self.screen == TuiScreen::EditMessage {
            self.screen = TuiScreen::Review;
        }
        self.dirty = true;
    }

    pub fn edit_insert_char(&mut self, ch: char) {
        let byte_idx = char_to_byte_idx(&self.edit_input, self.edit_cursor_char);
        self.edit_input.insert(byte_idx, ch);
        self.edit_cursor_char += 1;
        self.dirty = true;
    }

    pub fn edit_insert_newline(&mut self) {
        self.edit_insert_char('\n');
    }

    pub fn edit_backspace(&mut self) {
        if self.edit_cursor_char == 0 {
            return;
        }
        let start = char_to_byte_idx(&self.edit_input, self.edit_cursor_char - 1);
        let end = char_to_byte_idx(&self.edit_input, self.edit_cursor_char);
        self.edit_input.replace_range(start..end, "");
        self.edit_cursor_char -= 1;
        self.dirty = true;
    }

    pub fn edit_delete(&mut self) {
        let len = self.edit_input.chars().count();
        if self.edit_cursor_char >= len {
            return;
        }
        let start = char_to_byte_idx(&self.edit_input, self.edit_cursor_char);
        let end = char_to_byte_idx(&self.edit_input, self.edit_cursor_char + 1);
        self.edit_input.replace_range(start..end, "");
        self.dirty = true;
    }

    pub fn edit_move_left(&mut self) {
        if self.edit_cursor_char > 0 {
            self.edit_cursor_char -= 1;
            self.dirty = true;
        }
    }

    pub fn edit_move_right(&mut self) {
        if self.edit_cursor_char < self.edit_input.chars().count() {
            self.edit_cursor_char += 1;
            self.dirty = true;
        }
    }

    pub fn edit_move_home(&mut self) {
        let mut idx = self.edit_cursor_char;
        let chars: Vec<char> = self.edit_input.chars().collect();
        while idx > 0 && chars[idx - 1] != '\n' {
            idx -= 1;
        }
        self.edit_cursor_char = idx;
        self.dirty = true;
    }

    pub fn edit_move_end(&mut self) {
        let chars: Vec<char> = self.edit_input.chars().collect();
        let mut idx = self.edit_cursor_char;
        while idx < chars.len() && chars[idx] != '\n' {
            idx += 1;
        }
        self.edit_cursor_char = idx;
        self.dirty = true;
    }

    /// Persist the user's exact text as a new `CandidateProvenance::UserEdited` candidate.
    ///
    /// Preserves the original LLM candidate untouched in history (`parent_candidate_id`),
    /// never mutates or rewrites the user's text, never triggers LLM regeneration, and clears
    /// `quality_approved` so a user edit never falsely inherits LLM quality-gate approval.
    pub fn apply_user_edit(
        &mut self,
        convention_rules: &crate::generation::CommitConventionRules,
    ) -> Result<(), String> {
        let exact_text = self.edit_input.clone();
        if exact_text.trim().is_empty() {
            return Err("Commit message cannot be empty.".to_string());
        }
        let parent_id = self
            .edit_target_candidate_id
            .clone()
            .or_else(|| self.selected_candidate().map(|c| c.candidate_id.clone()))
            .ok_or_else(|| "No candidate selected to edit.".to_string())?;
        let base_cand = self
            .candidates
            .iter()
            .find(|c| c.candidate_id == parent_id)
            .cloned()
            .ok_or_else(|| "Target candidate no longer exists.".to_string())?;

        // Parse subject/body structure solely for display and informational diagnostics.
        // The exact `user_edited_text` is NEVER rewritten or replaced.
        let mut lines = exact_text.lines();
        let subject = lines
            .by_ref()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .to_string();
        let body_rest = lines.collect::<Vec<_>>().join("\n");
        let body = if body_rest.trim().is_empty() {
            None
        } else {
            crate::generation::CommitMessageBody::from_raw_text(&body_rest)
        };
        let parsed_msg = crate::generation::CommitMessage {
            subject: subject.clone(),
            body,
            footers: Vec::new(),
        };

        // Collect purely informational style warnings for user-edited messages.
        let mut warnings = Vec::new();
        if convention_rules.convention == crate::generation::CommitConvention::ConventionalCommits
            && !subject.contains(':')
        {
            warnings.push(crate::generation::ValidationWarning {
                code: "user_non_conventional_subject",
                field: "subject",
                message: "subject does not follow Conventional Commit syntax (informational only)"
                    .to_string(),
            });
        }
        if let Some(max_s) = convention_rules.max_subject_chars
            && subject.chars().count() > max_s
        {
            warnings.push(crate::generation::ValidationWarning {
                code: "subject_length_preference",
                field: "subject",
                message: format!(
                    "subject length ({}) exceeds preferred limit ({max_s}) (informational only)",
                    subject.chars().count()
                ),
            });
        }
        if let Some(msg) = crate::generation::validator::has_subject_repeats_type(&subject) {
            warnings.push(crate::generation::ValidationWarning {
                code: "subject_repeats_type",
                field: "subject",
                message: format!("{msg} (informational only)"),
            });
        }
        let status = if warnings.is_empty() {
            crate::generation::ValidationStatus::Valid
        } else {
            crate::generation::ValidationStatus::ValidWithWarnings
        };
        let new_id = format!("{parent_id}-edit-{}", self.candidates.len() + 1);
        let new_cand = CommitMessageCandidate {
            candidate_id: new_id,
            message: parsed_msg,
            evidence_references: base_cand.evidence_references.clone(),
            validation: crate::generation::CandidateValidation {
                status,
                convention_compliant: !warnings
                    .iter()
                    .any(|w| w.code == "user_non_conventional_subject"),
                issues: Vec::new(),
                warnings,
                review_required: false,
                verified_evidence_count: base_cand.validation.verified_evidence_count,
                direct_diff_evidence_count: base_cand.validation.direct_diff_evidence_count,
                partial_diff_evidence_count: base_cand.validation.partial_diff_evidence_count,
                manifest_summary_only_evidence_count: base_cand
                    .validation
                    .manifest_summary_only_evidence_count,
                hierarchical_summary_evidence_count: base_cand
                    .validation
                    .hierarchical_summary_evidence_count,
                unknown_evidence_ids: base_cand.validation.unknown_evidence_ids.clone(),
            },
            provider_model_id: "user".to_string(),
            stage_id: base_cand.stage_id,
            usage: None,
            metrics: None,
            is_duplicate_of: None,
            parent_candidate_id: Some(parent_id),
            revision_feedback: Some("user edit".to_string()),
            provenance: crate::generation::CandidateProvenance::UserEdited,
            quality_approved: false,
            user_edited_text: Some(exact_text),
            review_required: false,
        };
        self.candidates.push(new_cand);
        self.candidate_cursor = self.candidates.len() - 1;
        self.candidate_scroll = 0;
        self.edit_target_candidate_id = None;
        self.edit_target_index = None;
        self.edit_input.clear();
        self.edit_cursor_char = 0;
        self.screen = TuiScreen::Review;
        self.current_phase = "User edited".to_string();
        self.set_banner(
            BannerKind::Success,
            "Saved USER EDITED message (original LLM candidate preserved in history — h).",
        );
        Ok(())
    }

    /// Indices of candidates shown in the primary review list.
    ///
    /// When `show_revision_history` is `false`, intermediate superseded revisions (candidates
    /// whose `candidate_id` appears as `parent_candidate_id` of another candidate) are collapsed
    /// so the latest revision stays prominent without cluttering the list. All candidates remain
    /// stored and selectable when history is expanded.
    pub fn visible_candidate_indices(&self) -> Vec<usize> {
        if self.show_revision_history {
            return (0..self.candidates.len()).collect();
        }
        let parents: std::collections::BTreeSet<&str> = self
            .candidates
            .iter()
            .filter_map(|c| c.parent_candidate_id.as_deref())
            .collect();
        let leaves: Vec<usize> = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| !parents.contains(c.candidate_id.as_str()))
            .map(|(i, _)| i)
            .collect();
        if leaves.is_empty() {
            (0..self.candidates.len()).collect()
        } else {
            leaves
        }
    }

    /// Number of collapsed intermediate revision candidates hidden from the primary list.
    pub fn hidden_revision_count(&self) -> usize {
        self.candidates
            .len()
            .saturating_sub(self.visible_candidate_indices().len())
    }

    pub fn toggle_validation_details(&mut self) {
        self.show_validation_details = !self.show_validation_details;
        self.dirty = true;
    }

    pub fn toggle_revision_history(&mut self) {
        self.show_revision_history = !self.show_revision_history;
        let vis = self.visible_candidate_indices();
        if !vis.contains(&self.candidate_cursor)
            && let Some(&last) = vis.last()
        {
            self.candidate_cursor = last;
            self.candidate_scroll = 0;
        }
        self.dirty = true;
    }

    /// Open the multiline feedback screen targeting the currently selected candidate.
    pub fn open_feedback_input(&mut self) -> bool {
        if self.active_generation {
            self.set_banner(
                BannerKind::Warning,
                "Cannot start revision while generation is active.",
            );
            return false;
        }
        let Some(cand) = self.candidates.get(self.candidate_cursor) else {
            return false;
        };
        self.feedback_target_candidate_id = Some(cand.candidate_id.clone());
        self.feedback_target_index = Some(self.candidate_cursor);
        self.feedback_target_subject = Some(cand.message.subject.clone());
        self.feedback_input.clear();
        self.feedback_cursor_char = 0;
        self.screen = TuiScreen::RegenerateFeedback;
        self.dirty = true;
        true
    }

    /// Cancel feedback entry and return cleanly to candidate review without losing candidates.
    pub fn cancel_feedback_input(&mut self) {
        self.feedback_target_candidate_id = None;
        self.feedback_target_index = None;
        self.feedback_target_subject = None;
        self.feedback_input.clear();
        self.feedback_cursor_char = 0;
        self.pending_revision = false;
        self.screen = if self.candidates.is_empty() {
            TuiScreen::Overview
        } else {
            TuiScreen::Review
        };
        self.dirty = true;
    }

    fn feedback_byte_index(&self, char_idx: usize) -> usize {
        self.feedback_input
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.feedback_input.len())
    }

    pub fn feedback_insert_char(&mut self, ch: char) {
        const MAX_FEEDBACK_CHARS: usize = 2_000;
        if self.feedback_input.chars().count() >= MAX_FEEDBACK_CHARS {
            return;
        }
        let idx = self.feedback_byte_index(self.feedback_cursor_char);
        self.feedback_input.insert(idx, ch);
        self.feedback_cursor_char += 1;
        self.dirty = true;
    }

    pub fn feedback_insert_newline(&mut self) {
        self.feedback_insert_char('\n');
    }

    pub fn feedback_backspace(&mut self) {
        if self.feedback_cursor_char == 0 {
            return;
        }
        let end = self.feedback_byte_index(self.feedback_cursor_char);
        let start = self.feedback_byte_index(self.feedback_cursor_char - 1);
        self.feedback_input.replace_range(start..end, "");
        self.feedback_cursor_char -= 1;
        self.dirty = true;
    }

    pub fn feedback_delete(&mut self) {
        let len = self.feedback_input.chars().count();
        if self.feedback_cursor_char >= len {
            return;
        }
        let start = self.feedback_byte_index(self.feedback_cursor_char);
        let end = self.feedback_byte_index(self.feedback_cursor_char + 1);
        self.feedback_input.replace_range(start..end, "");
        self.dirty = true;
    }

    pub fn feedback_move_left(&mut self) {
        if self.feedback_cursor_char > 0 {
            self.feedback_cursor_char -= 1;
            self.dirty = true;
        }
    }

    pub fn feedback_move_right(&mut self) {
        if self.feedback_cursor_char < self.feedback_input.chars().count() {
            self.feedback_cursor_char += 1;
            self.dirty = true;
        }
    }

    pub fn feedback_move_home(&mut self) {
        let prefix: String = self
            .feedback_input
            .chars()
            .take(self.feedback_cursor_char)
            .collect();
        if let Some(pos) = prefix.rfind('\n') {
            self.feedback_cursor_char = prefix[..=pos].chars().count();
        } else {
            self.feedback_cursor_char = 0;
        }
        self.dirty = true;
    }

    pub fn feedback_move_end(&mut self) {
        let chars: Vec<char> = self.feedback_input.chars().collect();
        let mut i = self.feedback_cursor_char;
        while i < chars.len() && chars[i] != '\n' {
            i += 1;
        }
        self.feedback_cursor_char = i;
        self.dirty = true;
    }

    /// Build a focused single-candidate [`RevisionContext`] and mark the next run as a revision.
    pub fn take_revision_context(&mut self) -> Option<crate::generation::RevisionContext> {
        let target_id = self
            .feedback_target_candidate_id
            .clone()
            .or_else(|| self.selected_candidate().map(|c| c.candidate_id.clone()))?;
        let target_msg = self
            .candidates
            .iter()
            .find(|c| c.candidate_id == target_id)?
            .message
            .format_plain();
        let fb = if self.feedback_input.trim().is_empty() {
            None
        } else {
            Some(self.feedback_input.trim().to_string())
        };
        self.pending_revision = true;
        self.feedback_target_candidate_id = None;
        self.feedback_target_index = None;
        self.feedback_target_subject = None;
        self.feedback_input.clear();
        self.feedback_cursor_char = 0;
        Some(crate::generation::RevisionContext::new(
            target_id, target_msg, fb,
        ))
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn next_profile(p: ResourceProfile) -> ResourceProfile {
    match p {
        ResourceProfile::Simple => ResourceProfile::Balanced,
        ResourceProfile::Balanced => ResourceProfile::Quality,
        ResourceProfile::Quality => ResourceProfile::Simple,
    }
}

fn prev_profile(p: ResourceProfile) -> ResourceProfile {
    match p {
        ResourceProfile::Simple => ResourceProfile::Quality,
        ResourceProfile::Balanced => ResourceProfile::Simple,
        ResourceProfile::Quality => ResourceProfile::Balanced,
    }
}

pub fn phase_label(state: OperationState) -> &'static str {
    match state {
        OperationState::Created => "Ready",
        OperationState::Preparing => "1/8 Environment assessment",
        OperationState::CapturingSnapshot => "2/8 Git snapshot",
        OperationState::ProcessingDiff => "3/8 Diff processing",
        OperationState::AnalyzingChanges => "4/8 Structural analysis",
        OperationState::CompilingContext => "5/8 Context compilation",
        OperationState::Routing => "6/8 Model evaluation & routing",
        OperationState::Ready => "Starting inference",
        OperationState::Executing => "7/8 Inference & validation",
        OperationState::Pausing => "Pausing...",
        OperationState::Paused => "Paused",
        OperationState::Resuming => "Resuming...",
        OperationState::Cancelling => "Cancelling...",
        OperationState::Cancelled => "Cancelled",
        OperationState::Completed => "8/8 Candidate review",
        OperationState::Failed => "Failed",
        OperationState::Invalidated => "Invalidated",
    }
}
