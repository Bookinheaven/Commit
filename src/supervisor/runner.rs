//! Execution supervisor coordinating preparation, sequential stage execution,
//! pause/resume, cancellation, snapshot consistency, runtime policy checks, and checkpoints.

use crate::analysis::{StructuralAnalysis, analyze_staged_changes};
use crate::context::{ContextPackage, compile_context_with_default_estimator};
use crate::diff::{ParsedStagedDiff, parse_snapshot_diff};
use crate::environment::{EnvironmentAssessment, ResourceMonitor, SystemProbe};
use crate::git::{GitBackend, RepositorySnapshot};
use crate::policy::{
    EffectivePolicyInputs, ExecutionDisposition, FinalExecutionPolicy, PreliminaryPolicy,
    evaluate_preliminary_policy,
};
use crate::provider::{AiProvider, ProviderErrorKind, ProviderRequest};
use crate::routing::{
    RouteDecision, RoutePlan, RouteStage, RoutingConstraints, RoutingPreferences, TaskRequirements,
    evaluate_model_capability, plan_route,
};
use crate::supervisor::checkpoint::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointRecord, CheckpointStagePlan, CheckpointStatus,
    CheckpointStore, compute_repo_identity_fingerprint, system_time_to_epoch_ms,
    validate_operation_id,
};
use crate::supervisor::lifecycle::{
    ExecutionFailureKind, OperationEvent, OperationEventKind, OperationState, PartialStageOutput,
    PauseMode, StageOutput, StageState, SupervisorError, validate_operation_transition,
    validate_stage_transition,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Default bounded capacity for the supervisor event stream.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 128;

/// Default periodic interval for lightweight CPU thermal checks during active inference.
pub const DEFAULT_ACTIVE_THERMAL_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Default maximum wait for CPU cooldown before leaving the operation cleanly `Paused`.
pub const DEFAULT_THERMAL_COOLDOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// Default maximum number of thermal pause-and-resume cycles allowed per stage.
pub const DEFAULT_MAX_THERMAL_PAUSES_PER_STAGE: usize = 5;

/// Inputs supplied to a [`StageRequestFactory`] to build one stage's request.
pub struct StageRequestContext<'a> {
    pub stage: &'a RouteStage,
    pub context_package: &'a ContextPackage,
    pub completed_stages: &'a [StageOutput],
    pub requirements: &'a TaskRequirements,
    pub final_policy: &'a FinalExecutionPolicy,
}

/// Separation boundary between orchestration (M5.4) and prompt construction (future milestone).
pub trait StageRequestFactory: Send + Sync {
    fn build_request(
        &self,
        ctx: &StageRequestContext<'_>,
    ) -> Result<ProviderRequest, SupervisorError>;
}

/// Configuration controlling bounded resources, deadlines, and checkpoint retention.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub event_channel_capacity: usize,
    pub overall_deadline: Duration,
    pub checkpoint_ttl: Duration,
    pub delete_checkpoint_on_cancel: bool,
    pub delete_checkpoint_on_complete: bool,
    pub constraints: RoutingConstraints,
    pub routing_preferences: RoutingPreferences,
    pub policy_inputs: EffectivePolicyInputs,
    pub primary_task: TaskRequirements,
    /// Estimated prompt-envelope overhead (system, rules, IDs, framing) reserved
    /// before context compilation so evidence does not crowd out the request envelope.
    pub prompt_envelope_tokens: u64,
}

impl SupervisorConfig {
    pub fn new(primary_task: TaskRequirements) -> Self {
        Self {
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            overall_deadline: Duration::from_secs(300),
            checkpoint_ttl: Duration::from_secs(24 * 60 * 60),
            delete_checkpoint_on_cancel: true,
            delete_checkpoint_on_complete: true,
            constraints: RoutingConstraints::default(),
            routing_preferences: RoutingPreferences::default(),
            policy_inputs: EffectivePolicyInputs::default(),
            primary_task,
            prompt_envelope_tokens: 0,
        }
    }
}

/// Cloneable control handle allowing callers to request pause or cancel operation/stage.
#[derive(Debug, Clone)]
pub struct ExecutionControls {
    op_cancel: CancellationToken,
    pause_mode: Arc<Mutex<Option<PauseMode>>>,
    active_stage_cancel: Arc<Mutex<Option<(usize, CancellationToken)>>>,
}

impl Default for ExecutionControls {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionControls {
    pub fn new() -> Self {
        Self {
            op_cancel: CancellationToken::new(),
            pause_mode: Arc::new(Mutex::new(None)),
            active_stage_cancel: Arc::new(Mutex::new(None)),
        }
    }

    /// Construct controls backed by an existing operation cancellation token.
    pub fn with_cancellation_token(token: CancellationToken) -> Self {
        Self {
            op_cancel: token,
            pause_mode: Arc::new(Mutex::new(None)),
            active_stage_cancel: Arc::new(Mutex::new(None)),
        }
    }

    pub fn operation_token(&self) -> CancellationToken {
        self.op_cancel.clone()
    }

    /// Cancel the entire operation (propagates into the active stage).
    pub fn cancel_operation(&self) {
        self.op_cancel.cancel();
        if let Some((_, tok)) = self.active_stage_cancel.lock().unwrap().as_ref() {
            tok.cancel();
        }
    }

    /// Cancel ONLY the currently running stage (if matching `stage_id`), leaving the operation token intact.
    pub fn cancel_stage(&self, stage_id: usize) {
        if let Some((active_id, tok)) = self.active_stage_cancel.lock().unwrap().as_ref()
            && *active_id == stage_id
        {
            tok.cancel();
        }
    }

    /// Request a graceful or cancel-and-pause stop.
    pub fn request_pause(&self, mode: PauseMode) {
        *self.pause_mode.lock().unwrap() = Some(mode);
        if mode == PauseMode::CancelAndPause
            && let Some((_, tok)) = self.active_stage_cancel.lock().unwrap().as_ref()
        {
            tok.cancel();
        }
    }

    fn take_pause_request(&self) -> Option<PauseMode> {
        self.pause_mode.lock().unwrap().take()
    }

    fn current_pause_request(&self) -> Option<PauseMode> {
        *self.pause_mode.lock().unwrap()
    }

    fn set_active_stage_token(&self, stage_id: usize, token: CancellationToken) {
        *self.active_stage_cancel.lock().unwrap() = Some((stage_id, token));
    }

    fn clear_active_stage_token(&self) {
        *self.active_stage_cancel.lock().unwrap() = None;
    }
}

/// Output of the preparation phase before any model inference starts.
pub struct PreparedExecution {
    pub operation_id: String,
    pub repo_identity_fingerprint: String,
    pub snapshot: RepositorySnapshot,
    pub parsed_diff: ParsedStagedDiff,
    pub analysis: StructuralAnalysis,
    pub context_package: ContextPackage,
    pub assessment: EnvironmentAssessment,
    pub preliminary_policy: PreliminaryPolicy,
    pub route_decision: RouteDecision,
    pub state: OperationState,
    pub created_at: SystemTime,
}

/// Final outcome returned by `execute` or `resume_from_checkpoint`.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub operation_id: String,
    pub final_state: OperationState,
    pub failure_kind: Option<ExecutionFailureKind>,
    pub message: Option<String>,
    pub completed_stages: Vec<StageOutput>,
    pub stage_states: Vec<(usize, StageState)>,
    pub failed_stage_id: Option<usize>,
    pub partial_output: Option<PartialStageOutput>,
    pub checkpoint_retained: bool,
    pub diagnostics: Vec<String>,
}

/// Create a bounded event channel suitable for observing supervisor lifecycle updates.
pub fn create_event_channel(
    capacity: usize,
) -> (mpsc::Sender<OperationEvent>, mpsc::Receiver<OperationEvent>) {
    mpsc::channel(capacity.max(1))
}

/// Reusable orchestrator connecting M4.1–M5.3 components without owning prompts or UI.
pub struct ExecutionSupervisor<G, P, S>
where
    G: GitBackend,
    P: AiProvider,
    S: SystemProbe,
{
    git: G,
    provider: P,
    monitor: ResourceMonitor<S>,
    checkpoints: Option<CheckpointStore>,
    config: SupervisorConfig,
    thermal_poll_interval: Duration,
    thermal_cooldown_timeout: Duration,
    max_thermal_pauses_per_stage: usize,
}

impl<G, P, S> ExecutionSupervisor<G, P, S>
where
    G: GitBackend,
    P: AiProvider,
    S: SystemProbe,
{
    pub fn new(
        git: G,
        provider: P,
        monitor: ResourceMonitor<S>,
        checkpoints: Option<CheckpointStore>,
        config: SupervisorConfig,
    ) -> Self {
        Self {
            git,
            provider,
            monitor,
            checkpoints,
            config,
            thermal_poll_interval: DEFAULT_ACTIVE_THERMAL_POLL_INTERVAL,
            thermal_cooldown_timeout: DEFAULT_THERMAL_COOLDOWN_TIMEOUT,
            max_thermal_pauses_per_stage: DEFAULT_MAX_THERMAL_PAUSES_PER_STAGE,
        }
    }

    /// Override the periodic CPU thermal check interval used during active stage inference.
    pub fn with_thermal_poll_interval(mut self, interval: Duration) -> Self {
        self.thermal_poll_interval = interval.max(Duration::from_millis(10));
        self
    }

    /// Override the maximum wait duration for a single thermal cooldown pause.
    pub fn with_thermal_cooldown_timeout(mut self, timeout: Duration) -> Self {
        self.thermal_cooldown_timeout = timeout.max(Duration::from_millis(20));
        self
    }

    /// Override the maximum number of thermal pause-and-resume cycles permitted per stage.
    pub fn with_max_thermal_pauses(mut self, max_pauses: usize) -> Self {
        self.max_thermal_pauses_per_stage = max_pauses;
        self
    }

    pub fn checkpoint_store(&self) -> Option<&CheckpointStore> {
        self.checkpoints.as_ref()
    }

    /// Run preparation strictly through the acyclic pipeline without invoking model inference.
    pub async fn prepare(
        &self,
        operation_id: &str,
        repo_path: &Path,
        controls: &ExecutionControls,
        events: Option<&mpsc::Sender<OperationEvent>>,
        now: SystemTime,
    ) -> Result<PreparedExecution, SupervisorError> {
        validate_operation_id(operation_id)?;
        let mut state = OperationState::Created;
        let op_cancel = controls.operation_token();

        transition_op(
            &mut state,
            OperationState::Preparing,
            operation_id,
            now,
            "assessing environment and preliminary policy",
            events,
        )?;
        if op_cancel.is_cancelled() {
            transition_op(
                &mut state,
                OperationState::Cancelling,
                operation_id,
                now,
                "cancelled before environment assessment",
                events,
            )?;
            transition_op(
                &mut state,
                OperationState::Cancelled,
                operation_id,
                now,
                "cancelled",
                events,
            )?;
            return Err(SupervisorError::Provider {
                kind: ProviderErrorKind::Cancelled,
                message: "operation cancelled during preparation".to_string(),
            });
        }

        let assessment = self
            .monitor
            .assess_environment(Some(&self.provider), &op_cancel)
            .await;
        let preliminary_policy = crate::policy::evaluate_preliminary_policy_for_model(
            &self.config.policy_inputs,
            &assessment,
            self.config.routing_preferences.pinned_model.as_deref(),
            now,
        );
        if preliminary_policy.pressure_level == crate::policy::ResourcePressureLevel::Critical {
            let detail = preliminary_policy.reasons.join("; ");
            return Err(SupervisorError::Context(format!(
                "rejected due to critical resource pressure: {detail}"
            )));
        }

        transition_op(
            &mut state,
            OperationState::CapturingSnapshot,
            operation_id,
            now,
            "capturing staged Git snapshot",
            events,
        )?;
        if op_cancel.is_cancelled() {
            return Err(cancel_error(&mut state, operation_id, now, events));
        }
        let snapshot = self
            .git
            .capture_snapshot(repo_path)
            .map_err(|e| SupervisorError::Snapshot(e.to_string()))?;
        let repo_identity_fingerprint = compute_repo_identity_fingerprint(&snapshot.repo_root);

        transition_op(
            &mut state,
            OperationState::ProcessingDiff,
            operation_id,
            now,
            "parsing staged diff",
            events,
        )?;
        if op_cancel.is_cancelled() {
            return Err(cancel_error(&mut state, operation_id, now, events));
        }
        let parsed_diff =
            parse_snapshot_diff(&snapshot).map_err(|e| SupervisorError::Diff(e.to_string()))?;

        transition_op(
            &mut state,
            OperationState::AnalyzingChanges,
            operation_id,
            now,
            "analyzing staged blobs",
            events,
        )?;
        if op_cancel.is_cancelled() {
            return Err(cancel_error(&mut state, operation_id, now, events));
        }
        let analysis = analyze_staged_changes(&self.git, &snapshot, &parsed_diff);

        transition_op(
            &mut state,
            OperationState::CompilingContext,
            operation_id,
            now,
            "compiling context package",
            events,
        )?;
        if op_cancel.is_cancelled() {
            return Err(cancel_error(&mut state, operation_id, now, events));
        }
        let budget = preliminary_policy
            .to_preliminary_budget()
            .with_prompt_envelope(self.config.prompt_envelope_tokens);
        let context_package =
            compile_context_with_default_estimator(&snapshot, &parsed_diff, &analysis, &budget)
                .map_err(|e| SupervisorError::Context(e.to_string()))?;

        transition_op(
            &mut state,
            OperationState::Routing,
            operation_id,
            now,
            "evaluating capabilities and planning route",
            events,
        )?;
        if op_cancel.is_cancelled() {
            return Err(cancel_error(&mut state, operation_id, now, events));
        }
        let route_decision = plan_route(
            &self.config.primary_task,
            &self.config.routing_preferences,
            &self.config.constraints,
            &context_package.cost,
            &assessment,
            &self.config.policy_inputs,
            now,
        );

        match &route_decision {
            RouteDecision::Selected { .. } => {
                transition_op(
                    &mut state,
                    OperationState::Ready,
                    operation_id,
                    now,
                    "route selected and ready to execute",
                    events,
                )?;
            }
            _ => {
                transition_op(
                    &mut state,
                    OperationState::Failed,
                    operation_id,
                    now,
                    "no selectable route plan",
                    events,
                )?;
            }
        }

        Ok(PreparedExecution {
            operation_id: operation_id.to_string(),
            repo_identity_fingerprint,
            snapshot,
            parsed_diff,
            analysis,
            context_package,
            assessment,
            preliminary_policy,
            route_decision,
            state,
            created_at: now,
        })
    }

    /// Execute a prepared operation strictly sequentially (`allowed_concurrency = 1`).
    pub async fn execute<F: StageRequestFactory>(
        &self,
        prepared: &mut PreparedExecution,
        request_factory: &F,
        controls: &ExecutionControls,
        events: Option<&mpsc::Sender<OperationEvent>>,
        now: SystemTime,
    ) -> ExecutionResult {
        let plan = match &prepared.route_decision {
            RouteDecision::Selected { plan, .. } => plan.clone(),
            RouteDecision::RequiresSelection { .. } => {
                return ExecutionResult {
                    operation_id: prepared.operation_id.clone(),
                    final_state: OperationState::Failed,
                    failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                    message: Some("user model selection is required before execution".to_string()),
                    completed_stages: Vec::new(),
                    stage_states: Vec::new(),
                    failed_stage_id: None,
                    partial_output: None,
                    checkpoint_retained: false,
                    diagnostics: Vec::new(),
                };
            }
            RouteDecision::Unavailable { reason, .. } => {
                return ExecutionResult {
                    operation_id: prepared.operation_id.clone(),
                    final_state: OperationState::Failed,
                    failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                    message: Some(reason.clone()),
                    completed_stages: Vec::new(),
                    stage_states: Vec::new(),
                    failed_stage_id: None,
                    partial_output: None,
                    checkpoint_retained: false,
                    diagnostics: Vec::new(),
                };
            }
        };

        let mut stage_states: BTreeMap<usize, StageState> = plan
            .stages
            .iter()
            .map(|s| (s.stage_id, StageState::Pending))
            .collect();

        let created_ms = system_time_to_epoch_ms(prepared.created_at);
        let mut checkpoint = CheckpointRecord {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            operation_id: prepared.operation_id.clone(),
            repo_identity_fingerprint: prepared.repo_identity_fingerprint.clone(),
            snapshot_fingerprint: prepared.snapshot.fingerprint.to_string(),
            resource_profile: self
                .config
                .policy_inputs
                .global_prefs
                .profile
                .unwrap_or_default(),
            route_stages: plan
                .stages
                .iter()
                .map(|s| CheckpointStagePlan {
                    stage_id: s.stage_id,
                    purpose: s.purpose,
                    role_name: s.role_name.clone(),
                    model_id: s.model_id.clone(),
                    depends_on_stages: s.depends_on_stages.clone(),
                })
                .collect(),
            stage_states: stage_states.iter().map(|(&id, &st)| (id, st)).collect(),
            completed_stages: Vec::new(),
            pending_stage_id: plan.stages.first().map(|s| s.stage_id),
            interrupted_stage_id: None,
            policy_notes: Vec::new(),
            created_at_epoch_ms: created_ms,
            updated_at_epoch_ms: system_time_to_epoch_ms(now),
            status: CheckpointStatus::Active,
        };

        self.run_stages(
            prepared,
            &plan,
            &mut stage_states,
            Vec::new(),
            &mut checkpoint,
            request_factory,
            controls,
            events,
            now,
        )
        .await
    }

    /// Resume a paused or interrupted checkpoint after revalidating snapshot, environment,
    /// model eligibility, and final policy. Never silently substitutes models or resumes tokens.
    #[allow(clippy::too_many_arguments)]
    pub async fn resume_from_checkpoint<F: StageRequestFactory>(
        &self,
        operation_id: &str,
        repo_path: &Path,
        request_factory: &F,
        controls: &ExecutionControls,
        events: Option<&mpsc::Sender<OperationEvent>>,
        now: SystemTime,
    ) -> Result<ExecutionResult, SupervisorError> {
        let store = self.checkpoints.as_ref().ok_or_else(|| {
            SupervisorError::Checkpoint("checkpoint store not configured".to_string())
        })?;

        let mut cp = store.load(operation_id)?;
        if cp.is_expired(now, self.config.checkpoint_ttl) {
            return Err(SupervisorError::CheckpointExpired(operation_id.to_string()));
        }
        if !cp.is_resumable() {
            return Err(SupervisorError::CheckpointInvalidated(format!(
                "checkpoint status {:?} is not resumable",
                cp.status
            )));
        }

        // Capture fresh snapshot & verify repository identity + staged snapshot fingerprint.
        let snapshot = self
            .git
            .capture_snapshot(repo_path)
            .map_err(|e| SupervisorError::Snapshot(e.to_string()))?;
        let current_repo_fp = compute_repo_identity_fingerprint(&snapshot.repo_root);
        if current_repo_fp != cp.repo_identity_fingerprint {
            return Err(SupervisorError::RepositoryMismatch);
        }
        if snapshot.fingerprint.as_str() != cp.snapshot_fingerprint {
            cp.status = CheckpointStatus::Invalidated;
            cp.updated_at_epoch_ms = system_time_to_epoch_ms(now);
            let _ = store.save(&cp);
            return Err(SupervisorError::SnapshotMismatch {
                expected: cp.snapshot_fingerprint.clone(),
                found: snapshot.fingerprint.to_string(),
            });
        }

        // Rebuild diff, analysis, and context fresh from the verified staged snapshot.
        let op_cancel = controls.operation_token();
        let assessment = self
            .monitor
            .assess_environment(Some(&self.provider), &op_cancel)
            .await;
        let preliminary_policy = crate::policy::evaluate_preliminary_policy_for_model(
            &self.config.policy_inputs,
            &assessment,
            self.config.routing_preferences.pinned_model.as_deref(),
            now,
        );
        if preliminary_policy.pressure_level == crate::policy::ResourcePressureLevel::Critical {
            let detail = preliminary_policy.reasons.join("; ");
            return Err(SupervisorError::Context(format!(
                "rejected due to critical resource pressure: {detail}"
            )));
        }
        let parsed_diff =
            parse_snapshot_diff(&snapshot).map_err(|e| SupervisorError::Diff(e.to_string()))?;
        let analysis = analyze_staged_changes(&self.git, &snapshot, &parsed_diff);
        let budget = preliminary_policy
            .to_preliminary_budget()
            .with_prompt_envelope(self.config.prompt_envelope_tokens);
        let context_package =
            compile_context_with_default_estimator(&snapshot, &parsed_diff, &analysis, &budget)
                .map_err(|e| SupervisorError::Context(e.to_string()))?;

        // Rebuild remaining RoutePlan using exact previously selected models (no silent substitution).
        let Some(ollama) = &assessment.ollama else {
            return Ok(ExecutionResult {
                operation_id: cp.operation_id.clone(),
                final_state: OperationState::Paused,
                failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                message: Some("provider environment unavailable during resume".to_string()),
                completed_stages: cp.completed_stages,
                stage_states: cp.stage_states,
                failed_stage_id: None,
                partial_output: None,
                checkpoint_retained: true,
                diagnostics: vec!["resume halted: provider unavailable".to_string()],
            });
        };
        if !ollama.available {
            return Ok(ExecutionResult {
                operation_id: cp.operation_id.clone(),
                final_state: OperationState::Paused,
                failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                message: Some("provider unavailable during resume".to_string()),
                completed_stages: cp.completed_stages,
                stage_states: cp.stage_states,
                failed_stage_id: None,
                partial_output: None,
                checkpoint_retained: true,
                diagnostics: vec!["resume halted: local provider unavailable".to_string()],
            });
        }

        let completed_ids: BTreeMap<usize, ()> = cp
            .completed_stages
            .iter()
            .map(|o| (o.stage_id, ()))
            .collect();
        let installed_map: BTreeMap<&str, &crate::environment::InstalledModelSummary> = ollama
            .installed_models
            .iter()
            .map(|m| (m.name.as_str(), m))
            .collect();
        let loaded_map: BTreeMap<&str, &crate::provider::LoadedModel> = ollama
            .loaded_models
            .iter()
            .map(|m| (m.name.as_str(), m))
            .collect();

        let mut stages = Vec::with_capacity(cp.route_stages.len());
        let mut stage_states: BTreeMap<usize, StageState> =
            cp.stage_states.iter().copied().collect();

        for spec in &cp.route_stages {
            let mut req = self.config.primary_task.clone();
            req.purpose = spec.purpose;

            let Some(inst) = installed_map.get(spec.model_id.as_str()).copied() else {
                if !completed_ids.contains_key(&spec.stage_id) {
                    return Ok(ExecutionResult {
                        operation_id: cp.operation_id.clone(),
                        final_state: OperationState::Paused,
                        failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                        message: Some(format!(
                            "selected model '{}' for stage #{} is no longer installed (refusing silent replacement)",
                            spec.model_id, spec.stage_id
                        )),
                        completed_stages: cp.completed_stages,
                        stage_states: cp.stage_states,
                        failed_stage_id: Some(spec.stage_id),
                        partial_output: None,
                        checkpoint_retained: true,
                        diagnostics: vec!["resume halted: pinned stage model missing".to_string()],
                    });
                }
                continue;
            };
            let loaded = loaded_map.get(spec.model_id.as_str()).copied();
            let assess = evaluate_model_capability(
                inst,
                loaded,
                ollama.available,
                &req,
                &self.config.constraints,
                &context_package.cost,
                &assessment,
                &self.config.policy_inputs,
                now,
            );
            if !completed_ids.contains_key(&spec.stage_id) && !assess.eligibility.is_selectable() {
                return Ok(ExecutionResult {
                    operation_id: cp.operation_id.clone(),
                    final_state: OperationState::Paused,
                    failure_kind: Some(ExecutionFailureKind::ModelUnavailable),
                    message: Some(format!(
                        "selected model '{}' for stage #{} is no longer eligible ({:?})",
                        spec.model_id, spec.stage_id, assess.eligibility
                    )),
                    completed_stages: cp.completed_stages,
                    stage_states: cp.stage_states,
                    failed_stage_id: Some(spec.stage_id),
                    partial_output: None,
                    checkpoint_retained: true,
                    diagnostics: assess.reasons,
                });
            }
            // Any stage previously marked Running when crashed becomes RestartRequired.
            if stage_states.get(&spec.stage_id) == Some(&StageState::Running) {
                stage_states.insert(spec.stage_id, StageState::RestartRequired);
            }
            stages.push(RouteStage {
                stage_id: spec.stage_id,
                purpose: spec.purpose,
                role_name: spec.role_name.clone(),
                model_id: spec.model_id.clone(),
                depends_on_stages: spec.depends_on_stages.clone(),
                requirements: req,
                assessment: assess,
            });
        }

        let plan = RoutePlan {
            is_multi_model: cp.route_stages.len() > 1,
            total_estimated_input_tokens: context_package.cost.estimated_input_tokens,
            total_reserved_output_tokens: stages
                .iter()
                .map(|s| s.assessment.final_policy.max_output_tokens)
                .sum(),
            max_request_deadline: stages
                .iter()
                .map(|s| s.assessment.final_policy.request_deadline)
                .max()
                .unwrap_or(self.config.overall_deadline),
            allowed_concurrency: 1,
            stages,
        };

        emit_event(
            events,
            &cp.operation_id,
            now,
            cp.pending_stage_id,
            OperationEventKind::Resumed {
                pending_stage_id: cp.pending_stage_id,
            },
        );

        let mut prepared = PreparedExecution {
            operation_id: cp.operation_id.clone(),
            repo_identity_fingerprint: current_repo_fp,
            snapshot,
            parsed_diff,
            analysis,
            context_package,
            assessment,
            preliminary_policy,
            route_decision: RouteDecision::Selected {
                plan: plan.clone(),
                explanation: crate::routing::RoutingExplanation {
                    evaluated_candidates: Vec::new(),
                    selected_model_ids: cp
                        .route_stages
                        .iter()
                        .map(|s| s.model_id.clone())
                        .collect(),
                    fallback_alternatives: Vec::new(),
                    loaded_status_influenced_decision: false,
                    resource_constraints_considered: Vec::new(),
                    reasons: vec!["resumed from validated checkpoint".to_string()],
                    warnings: Vec::new(),
                },
            },
            state: OperationState::Resuming,
            created_at: now,
        };

        let completed_outputs = cp.completed_stages.clone();
        Ok(self
            .run_stages(
                &mut prepared,
                &plan,
                &mut stage_states,
                completed_outputs,
                &mut cp,
                request_factory,
                controls,
                events,
                now,
            )
            .await)
    }

    /// Reconstruct a read-only `ContextPackage` strictly matching `expected_snapshot_fp`
    /// so post-resume candidate validation uses the exact staged evidence without duplicating Git logic.
    pub async fn compile_context_for_snapshot(
        &self,
        repo_path: &Path,
        expected_snapshot_fp: &str,
        controls: &ExecutionControls,
        now: SystemTime,
    ) -> Result<ContextPackage, SupervisorError> {
        let snapshot = self
            .git
            .capture_snapshot(repo_path)
            .map_err(|e| SupervisorError::Snapshot(e.to_string()))?;
        if snapshot.fingerprint.as_str() != expected_snapshot_fp {
            return Err(SupervisorError::SnapshotMismatch {
                expected: expected_snapshot_fp.to_string(),
                found: snapshot.fingerprint.to_string(),
            });
        }
        let op_cancel = controls.operation_token();
        let assessment = self
            .monitor
            .assess_environment(Some(&self.provider), &op_cancel)
            .await;
        let prelim = evaluate_preliminary_policy(&self.config.policy_inputs, &assessment, now);
        let parsed_diff =
            parse_snapshot_diff(&snapshot).map_err(|e| SupervisorError::Diff(e.to_string()))?;
        let analysis = analyze_staged_changes(&self.git, &snapshot, &parsed_diff);
        compile_context_with_default_estimator(
            &snapshot,
            &parsed_diff,
            &analysis,
            &prelim
                .to_preliminary_budget()
                .with_prompt_envelope(self.config.prompt_envelope_tokens),
        )
        .map_err(|e| SupervisorError::Context(e.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_stages<F: StageRequestFactory>(
        &self,
        prepared: &mut PreparedExecution,
        plan: &RoutePlan,
        stage_states: &mut BTreeMap<usize, StageState>,
        mut completed_stages: Vec<StageOutput>,
        checkpoint: &mut CheckpointRecord,
        request_factory: &F,
        controls: &ExecutionControls,
        events: Option<&mpsc::Sender<OperationEvent>>,
        now: SystemTime,
    ) -> ExecutionResult {
        let op_id = prepared.operation_id.clone();
        let mut diagnostics = Vec::new();
        let overall_deadline = tokio::time::Instant::now() + self.config.overall_deadline;
        let op_cancel = controls.operation_token();

        let _ = transition_op(
            &mut prepared.state,
            OperationState::Executing,
            &op_id,
            now,
            "starting sequential stage execution",
            events,
        );

        let completed_ids: std::collections::BTreeSet<usize> =
            completed_stages.iter().map(|o| o.stage_id).collect();
        let mut completed_set = completed_ids;

        for stage in &plan.stages {
            if completed_set.contains(&stage.stage_id) {
                continue;
            }

            // 1. Cooperative cancellation check before starting stage.
            if op_cancel.is_cancelled() {
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Cancelling,
                    &op_id,
                    now,
                    "operation cancelled before stage",
                    events,
                );
                let _ = transition_stage(
                    stage_states,
                    stage,
                    StageState::Cancelled,
                    &op_id,
                    now,
                    "cancelled before start",
                    events,
                );
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Cancelled,
                    &op_id,
                    now,
                    "cancelled",
                    events,
                );
                let retained = self.persist_terminal_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    CheckpointStatus::Cancelled,
                    now,
                );
                return ExecutionResult {
                    operation_id: op_id,
                    final_state: OperationState::Cancelled,
                    failure_kind: Some(ExecutionFailureKind::Cancelled),
                    message: Some("operation cancelled before starting stage".to_string()),
                    completed_stages,
                    stage_states: to_vec_states(stage_states),
                    failed_stage_id: Some(stage.stage_id),
                    partial_output: None,
                    checkpoint_retained: retained,
                    diagnostics,
                };
            }

            // 2. Overall execution deadline check.
            if tokio::time::Instant::now() >= overall_deadline {
                let _ = transition_stage(
                    stage_states,
                    stage,
                    StageState::Failed,
                    &op_id,
                    now,
                    "overall deadline exceeded",
                    events,
                );
                mark_remaining_skipped(
                    stage_states,
                    &plan.stages,
                    stage.stage_id,
                    &op_id,
                    now,
                    events,
                );
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Failed,
                    &op_id,
                    now,
                    "overall deadline exceeded",
                    events,
                );
                let retained = self.persist_active_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    Some(stage.stage_id),
                    None,
                    CheckpointStatus::Interrupted,
                    now,
                );
                return ExecutionResult {
                    operation_id: op_id,
                    final_state: OperationState::Failed,
                    failure_kind: Some(ExecutionFailureKind::TimedOut),
                    message: Some("overall execution deadline exceeded".to_string()),
                    completed_stages,
                    stage_states: to_vec_states(stage_states),
                    failed_stage_id: Some(stage.stage_id),
                    partial_output: None,
                    checkpoint_retained: retained,
                    diagnostics,
                };
            }

            // 3. Check pending pause request between stages.
            if let Some(mode) = controls.take_pause_request() {
                emit_event(
                    events,
                    &op_id,
                    now,
                    Some(stage.stage_id),
                    OperationEventKind::PauseRequested { mode },
                );
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Pausing,
                    &op_id,
                    now,
                    "pausing between stages",
                    events,
                );
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Paused,
                    &op_id,
                    now,
                    "paused cleanly before stage",
                    events,
                );
                let retained = self.persist_active_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    Some(stage.stage_id),
                    None,
                    CheckpointStatus::Paused,
                    now,
                );
                return ExecutionResult {
                    operation_id: op_id,
                    final_state: OperationState::Paused,
                    failure_kind: None,
                    message: Some(format!("paused cleanly before stage #{}", stage.stage_id)),
                    completed_stages,
                    stage_states: to_vec_states(stage_states),
                    failed_stage_id: None,
                    partial_output: None,
                    checkpoint_retained: retained,
                    diagnostics,
                };
            }

            // 4. Verify staged Git snapshot consistency before EVERY stage.
            match self.git.verify_snapshot_unchanged(&prepared.snapshot) {
                Ok(true) => {}
                Ok(false) => {
                    return self.handle_invalidation(
                        prepared,
                        checkpoint,
                        stage_states,
                        completed_stages,
                        Some(stage.stage_id),
                        "staged index, HEAD, or repository identity changed during execution",
                        diagnostics,
                        events,
                        now,
                    );
                }
                Err(err) => {
                    let msg = format!("failed to verify snapshot consistency: {err}");
                    let _ = transition_op(
                        &mut prepared.state,
                        OperationState::Failed,
                        &op_id,
                        now,
                        &msg,
                        events,
                    );
                    let retained = self.persist_active_checkpoint(
                        checkpoint,
                        stage_states,
                        &completed_stages,
                        Some(stage.stage_id),
                        None,
                        CheckpointStatus::Interrupted,
                        now,
                    );
                    return ExecutionResult {
                        operation_id: op_id,
                        final_state: OperationState::Failed,
                        failure_kind: Some(ExecutionFailureKind::SnapshotError),
                        message: Some(msg),
                        completed_stages,
                        stage_states: to_vec_states(stage_states),
                        failed_stage_id: Some(stage.stage_id),
                        partial_output: None,
                        checkpoint_retained: retained,
                        diagnostics,
                    };
                }
            }

            // 5. Verify explicit dependencies have completed.
            for &dep in &stage.depends_on_stages {
                if !completed_set.contains(&dep) {
                    let msg = format!(
                        "stage #{} cannot run because dependency stage #{} has not completed",
                        stage.stage_id, dep
                    );
                    let _ = transition_stage(
                        stage_states,
                        stage,
                        StageState::Skipped,
                        &op_id,
                        now,
                        &msg,
                        events,
                    );
                    let _ = transition_op(
                        &mut prepared.state,
                        OperationState::Failed,
                        &op_id,
                        now,
                        &msg,
                        events,
                    );
                    let retained = self.persist_active_checkpoint(
                        checkpoint,
                        stage_states,
                        &completed_stages,
                        Some(stage.stage_id),
                        None,
                        CheckpointStatus::Interrupted,
                        now,
                    );
                    return ExecutionResult {
                        operation_id: op_id,
                        final_state: OperationState::Failed,
                        failure_kind: Some(ExecutionFailureKind::Failed),
                        message: Some(msg),
                        completed_stages,
                        stage_states: to_vec_states(stage_states),
                        failed_stage_id: Some(stage.stage_id),
                        partial_output: None,
                        checkpoint_retained: retained,
                        diagnostics,
                    };
                }
            }

            let cpu_temp_stop_c = self.config.policy_inputs.hard_limits.cpu_temp_stop_c;
            let cpu_temp_resume_c = self
                .config
                .policy_inputs
                .hard_limits
                .cpu_temp_warn_c
                .min(cpu_temp_stop_c - 5.0);
            let mut thermal_pause_count: usize = 0;

            let (output, stage_paused_result) = 'stage_attempt: loop {
                // 6. Reassess live runtime resources & re-evaluate final execution policy before stage.
                let fresh_assess = self
                    .monitor
                    .assess_environment(Some(&self.provider), &op_cancel)
                    .await;
                let current_policy = match Self::reassess_stage_policy(
                    stage,
                    &prepared.context_package,
                    &fresh_assess,
                    &self.config,
                    now,
                ) {
                    Ok((pol, notes)) => {
                        diagnostics.extend(notes.clone());
                        checkpoint.policy_notes.extend(notes);
                        emit_event(
                            events,
                            &op_id,
                            now,
                            Some(stage.stage_id),
                            OperationEventKind::PolicyReevaluated {
                                stage_id: stage.stage_id,
                                disposition: format!("{:?}", pol.disposition),
                                warnings: pol.warnings.clone(),
                                reasons: pol.reasons.clone(),
                            },
                        );
                        pol
                    }
                    Err((kind, reason)) => {
                        diagnostics.push(reason.clone());
                        let _ = transition_stage(
                            stage_states,
                            stage,
                            StageState::Failed,
                            &op_id,
                            now,
                            &reason,
                            events,
                        );
                        mark_remaining_skipped(
                            stage_states,
                            &plan.stages,
                            stage.stage_id,
                            &op_id,
                            now,
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Failed,
                            &op_id,
                            now,
                            &reason,
                            events,
                        );
                        let retained = self.persist_active_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            Some(stage.stage_id),
                            None,
                            CheckpointStatus::Paused,
                            now,
                        );
                        break 'stage_attempt (
                            None,
                            Some(ExecutionResult {
                                operation_id: op_id.clone(),
                                final_state: OperationState::Failed,
                                failure_kind: Some(kind),
                                message: Some(reason),
                                completed_stages: completed_stages.clone(),
                                stage_states: to_vec_states(stage_states),
                                failed_stage_id: Some(stage.stage_id),
                                partial_output: None,
                                checkpoint_retained: retained,
                                diagnostics: diagnostics.clone(),
                            }),
                        );
                    }
                };

                // 7. Build provider request via caller-supplied factory (no commit prompt logic here).
                let req_ctx = StageRequestContext {
                    stage,
                    context_package: &prepared.context_package,
                    completed_stages: &completed_stages,
                    requirements: &stage.requirements,
                    final_policy: &current_policy,
                };
                let request = match request_factory.build_request(&req_ctx) {
                    Ok(r) => r,
                    Err(err) => {
                        let msg = err.to_string();
                        let _ = transition_stage(
                            stage_states,
                            stage,
                            StageState::Failed,
                            &op_id,
                            now,
                            &msg,
                            events,
                        );
                        mark_remaining_skipped(
                            stage_states,
                            &plan.stages,
                            stage.stage_id,
                            &op_id,
                            now,
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Failed,
                            &op_id,
                            now,
                            &msg,
                            events,
                        );
                        let retained = self.persist_active_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            Some(stage.stage_id),
                            None,
                            CheckpointStatus::Interrupted,
                            now,
                        );
                        break 'stage_attempt (
                            None,
                            Some(ExecutionResult {
                                operation_id: op_id.clone(),
                                final_state: OperationState::Failed,
                                failure_kind: Some(ExecutionFailureKind::Failed),
                                message: Some(msg),
                                completed_stages: completed_stages.clone(),
                                stage_states: to_vec_states(stage_states),
                                failed_stage_id: Some(stage.stage_id),
                                partial_output: None,
                                checkpoint_retained: retained,
                                diagnostics: diagnostics.clone(),
                            }),
                        );
                    }
                };

                // 8. Transition stage to Running & persist Interrupted checkpoint for crash recovery.
                let _ = transition_stage(
                    stage_states,
                    stage,
                    StageState::Running,
                    &op_id,
                    now,
                    "dispatching provider request",
                    events,
                );
                self.persist_active_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    Some(stage.stage_id),
                    Some(stage.stage_id),
                    CheckpointStatus::Interrupted,
                    now,
                );

                let stage_cancel = op_cancel.child_token();
                controls.set_active_stage_token(stage.stage_id, stage_cancel.clone());
                let stage_id = stage.stage_id;
                let op_id_for_ev = op_id.clone();
                let ev_sender = events.cloned();

                let mut thermal_interval = tokio::time::interval(self.thermal_poll_interval);
                thermal_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // Step 6 already evaluated temperature; wait one poll interval before the first mid-stream check.
                thermal_interval.tick().await;
                let mut thermal_pause_trigger: Option<(f64, String)> = None;
                let mut missing_temp_warned = false;
                let mut stream_fut = std::pin::pin!(self.provider.stream_chat(
                    &request,
                    &stage_cancel,
                    move |ev| {
                        if let Some(tx) = &ev_sender {
                            let _ = tx.try_send(OperationEvent {
                                operation_id: op_id_for_ev.clone(),
                                timestamp: SystemTime::now(),
                                stage_id: Some(stage_id),
                                kind: OperationEventKind::Provider {
                                    stage_id,
                                    event: Box::new(ev),
                                },
                            });
                        }
                    }
                ));

                let provider_result = loop {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(overall_deadline) => {
                            stage_cancel.cancel();
                            break Err(crate::provider::ProviderError::simple(
                                ProviderErrorKind::RequestTimeout,
                                "overall execution deadline exceeded during active stage",
                            ));
                        }
                        _ = thermal_interval.tick() => {
                            let obs = self.monitor.sample_cpu_temperature();
                            if let Some(temp_c) = obs.value {
                                if temp_c >= cpu_temp_stop_c {
                                    let src = obs
                                        .source
                                        .unwrap_or_else(|| "unknown sensor".to_string());
                                    stage_cancel.cancel();
                                    thermal_pause_trigger = Some((temp_c, src));
                                    break Err(crate::provider::ProviderError::simple(
                                        ProviderErrorKind::Cancelled,
                                        format!(
                                            "thermal pause triggered at {temp_c:.1}C ({cpu_temp_stop_c:.1}C stop threshold)"
                                        ),
                                    ));
                                }
                            } else if !missing_temp_warned {
                                missing_temp_warned = true;
                                diagnostics.push(
                                    "active thermal monitoring unavailable: CPU temperature sensor reading missing; continuing with pre-stage policy limits"
                                        .to_string(),
                                );
                            }
                        }
                        res = &mut stream_fut => break res,
                    }
                };
                controls.clear_active_stage_token();

                if let Some((hit_temp_c, sensor_src)) = thermal_pause_trigger {
                    thermal_pause_count += 1;
                    let pause_msg = format!(
                        "Thermal pause ({thermal_pause_count}/{}): CPU at {hit_temp_c:.1}C ({sensor_src}, stop={cpu_temp_stop_c:.1}C) — waiting to cool to <= {cpu_temp_resume_c:.1}C",
                        self.max_thermal_pauses_per_stage
                    );
                    diagnostics.push(format!(
                        "{pause_msg}; provider stream cancelled (best-effort server abort) and stage will restart cleanly after cooldown"
                    ));
                    let _ = transition_op(
                        &mut prepared.state,
                        OperationState::Pausing,
                        &op_id,
                        now,
                        &pause_msg,
                        events,
                    );
                    let _ = transition_stage(
                        stage_states,
                        stage,
                        StageState::RestartRequired,
                        &op_id,
                        now,
                        "paused for CPU thermal cooldown; stage will restart after cooling",
                        events,
                    );
                    let _ = transition_op(
                        &mut prepared.state,
                        OperationState::Paused,
                        &op_id,
                        now,
                        &pause_msg,
                        events,
                    );
                    let retained = self.persist_active_checkpoint(
                        checkpoint,
                        stage_states,
                        &completed_stages,
                        Some(stage.stage_id),
                        Some(stage.stage_id),
                        CheckpointStatus::Paused,
                        now,
                    );

                    if thermal_pause_count > self.max_thermal_pauses_per_stage {
                        let msg = format!(
                            "paused after exceeding maximum thermal pause cycles ({}) for stage #{}: CPU reached {hit_temp_c:.1}C ({sensor_src}, stop={cpu_temp_stop_c:.1}C); checkpoint retained",
                            self.max_thermal_pauses_per_stage, stage.stage_id
                        );
                        diagnostics.push(msg.clone());
                        break 'stage_attempt (
                            None,
                            Some(ExecutionResult {
                                operation_id: op_id.clone(),
                                final_state: OperationState::Paused,
                                failure_kind: Some(ExecutionFailureKind::PolicyRejected),
                                message: Some(msg),
                                completed_stages: completed_stages.clone(),
                                stage_states: to_vec_states(stage_states),
                                failed_stage_id: Some(stage.stage_id),
                                partial_output: None,
                                checkpoint_retained: retained,
                                diagnostics: diagnostics.clone(),
                            }),
                        );
                    }

                    // Wait for CPU cooldown to <= cpu_temp_resume_c, honoring cancel & deadlines.
                    let cooldown_deadline = (tokio::time::Instant::now()
                        + self.thermal_cooldown_timeout)
                        .min(overall_deadline);
                    let mut cool_interval = tokio::time::interval(self.thermal_poll_interval);
                    cool_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    cool_interval.tick().await;

                    let cooldown_outcome = loop {
                        tokio::select! {
                            biased;
                            _ = op_cancel.cancelled() => break Err(true),
                            _ = tokio::time::sleep_until(cooldown_deadline) => break Err(false),
                            _ = cool_interval.tick() => {
                                let obs = self.monitor.sample_cpu_temperature();
                                if let Some(temp_c) = obs.value {
                                    if temp_c <= cpu_temp_resume_c {
                                        break Ok(temp_c);
                                    }
                                    emit_event(
                                        events,
                                        &op_id,
                                        now,
                                        Some(stage.stage_id),
                                        OperationEventKind::OperationStateChanged {
                                            from: OperationState::Paused,
                                            to: OperationState::Paused,
                                            detail: format!(
                                                "Thermal pause ({thermal_pause_count}/{}): CPU at {temp_c:.1}C — waiting to cool to <= {cpu_temp_resume_c:.1}C",
                                                self.max_thermal_pauses_per_stage
                                            ),
                                        },
                                    );
                                } else {
                                    emit_event(
                                        events,
                                        &op_id,
                                        now,
                                        Some(stage.stage_id),
                                        OperationEventKind::OperationStateChanged {
                                            from: OperationState::Paused,
                                            to: OperationState::Paused,
                                            detail: format!(
                                                "Thermal pause ({thermal_pause_count}/{}): waiting for readable CPU sensor <= {cpu_temp_resume_c:.1}C",
                                                self.max_thermal_pauses_per_stage
                                            ),
                                        },
                                    );
                                }
                            }
                        }
                    };

                    match cooldown_outcome {
                        Ok(cooled_temp_c) => {
                            // Verify staged Git snapshot stayed intact during cooldown.
                            match self.git.verify_snapshot_unchanged(&prepared.snapshot) {
                                Ok(true) => {}
                                Ok(false) => {
                                    break 'stage_attempt (
                                        None,
                                        Some(self.handle_invalidation(
                                            prepared,
                                            checkpoint,
                                            stage_states,
                                            completed_stages.clone(),
                                            Some(stage.stage_id),
                                            "staged index, HEAD, or repository identity changed during thermal pause",
                                            diagnostics.clone(),
                                            events,
                                            now,
                                        )),
                                    );
                                }
                                Err(err) => {
                                    let msg = format!(
                                        "failed to verify snapshot after thermal pause: {err}"
                                    );
                                    break 'stage_attempt (
                                        None,
                                        Some(ExecutionResult {
                                            operation_id: op_id.clone(),
                                            final_state: OperationState::Paused,
                                            failure_kind: Some(ExecutionFailureKind::SnapshotError),
                                            message: Some(msg),
                                            completed_stages: completed_stages.clone(),
                                            stage_states: to_vec_states(stage_states),
                                            failed_stage_id: Some(stage.stage_id),
                                            partial_output: None,
                                            checkpoint_retained: retained,
                                            diagnostics: diagnostics.clone(),
                                        }),
                                    );
                                }
                            }
                            let resume_msg = format!(
                                "CPU cooled to {cooled_temp_c:.1}C (<= {cpu_temp_resume_c:.1}C) — restarting stage #{}",
                                stage.stage_id
                            );
                            diagnostics.push(resume_msg.clone());
                            emit_event(
                                events,
                                &op_id,
                                now,
                                Some(stage.stage_id),
                                OperationEventKind::Resumed {
                                    pending_stage_id: Some(stage.stage_id),
                                },
                            );
                            let _ = transition_op(
                                &mut prepared.state,
                                OperationState::Resuming,
                                &op_id,
                                now,
                                &resume_msg,
                                events,
                            );
                            let _ = transition_op(
                                &mut prepared.state,
                                OperationState::Executing,
                                &op_id,
                                now,
                                &resume_msg,
                                events,
                            );
                            continue 'stage_attempt;
                        }
                        Err(true) => {
                            let _ = transition_op(
                                &mut prepared.state,
                                OperationState::Cancelling,
                                &op_id,
                                now,
                                "cancelled during thermal cooldown pause",
                                events,
                            );
                            let _ = transition_stage(
                                stage_states,
                                stage,
                                StageState::Cancelled,
                                &op_id,
                                now,
                                "cancelled during thermal cooldown pause",
                                events,
                            );
                            mark_remaining_skipped(
                                stage_states,
                                &plan.stages,
                                stage.stage_id,
                                &op_id,
                                now,
                                events,
                            );
                            let _ = transition_op(
                                &mut prepared.state,
                                OperationState::Cancelled,
                                &op_id,
                                now,
                                "cancelled",
                                events,
                            );
                            let c_retained = self.persist_terminal_checkpoint(
                                checkpoint,
                                stage_states,
                                &completed_stages,
                                CheckpointStatus::Cancelled,
                                now,
                            );
                            break 'stage_attempt (
                                None,
                                Some(ExecutionResult {
                                    operation_id: op_id.clone(),
                                    final_state: OperationState::Cancelled,
                                    failure_kind: Some(ExecutionFailureKind::Cancelled),
                                    message: Some(
                                        "operation cancelled during thermal cooldown pause"
                                            .to_string(),
                                    ),
                                    completed_stages: completed_stages.clone(),
                                    stage_states: to_vec_states(stage_states),
                                    failed_stage_id: Some(stage.stage_id),
                                    partial_output: None,
                                    checkpoint_retained: c_retained,
                                    diagnostics: diagnostics.clone(),
                                }),
                            );
                        }
                        Err(false) => {
                            let msg = format!(
                                "paused during stage #{}: CPU reached {hit_temp_c:.1}C ({sensor_src}, stop={cpu_temp_stop_c:.1}C) and did not cool to <= {cpu_temp_resume_c:.1}C before cooldown timeout ({}s); checkpoint retained",
                                stage.stage_id,
                                self.thermal_cooldown_timeout.as_secs()
                            );
                            diagnostics.push(msg.clone());
                            break 'stage_attempt (
                                None,
                                Some(ExecutionResult {
                                    operation_id: op_id.clone(),
                                    final_state: OperationState::Paused,
                                    failure_kind: Some(ExecutionFailureKind::PolicyRejected),
                                    message: Some(msg),
                                    completed_stages: completed_stages.clone(),
                                    stage_states: to_vec_states(stage_states),
                                    failed_stage_id: Some(stage.stage_id),
                                    partial_output: None,
                                    checkpoint_retained: retained,
                                    diagnostics: diagnostics.clone(),
                                }),
                            );
                        }
                    }
                }

                break 'stage_attempt (Some(provider_result), None);
            };

            if let Some(early_res) = stage_paused_result {
                return early_res;
            }
            let provider_result = output.expect("provider_result present when no early return");

            match provider_result {
                Ok(resp) => {
                    let output = StageOutput {
                        stage_id: stage.stage_id,
                        role_name: stage.role_name.clone(),
                        model_id: stage.model_id.clone(),
                        purpose: stage.purpose,
                        text: resp.text,
                        thinking: resp.thinking,
                        done_reason: resp.done_reason,
                        usage: resp.usage,
                        metrics: resp.metrics,
                        completed_at_epoch_ms: system_time_to_epoch_ms(now),
                    };
                    completed_stages.push(output);
                    completed_set.insert(stage.stage_id);
                    let _ = transition_stage(
                        stage_states,
                        stage,
                        StageState::Completed,
                        &op_id,
                        now,
                        "stage completed",
                        events,
                    );

                    // Honor graceful pause requested while this active stage was running.
                    if controls.current_pause_request() == Some(PauseMode::Graceful) {
                        controls.take_pause_request();
                        emit_event(
                            events,
                            &op_id,
                            now,
                            Some(stage.stage_id),
                            OperationEventKind::PauseRequested {
                                mode: PauseMode::Graceful,
                            },
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Pausing,
                            &op_id,
                            now,
                            "active stage finished; pausing",
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Paused,
                            &op_id,
                            now,
                            "paused after completing active stage",
                            events,
                        );
                        let next_pending = plan
                            .stages
                            .iter()
                            .find(|s| !completed_set.contains(&s.stage_id))
                            .map(|s| s.stage_id);
                        let retained = self.persist_active_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            next_pending,
                            None,
                            CheckpointStatus::Paused,
                            now,
                        );
                        return ExecutionResult {
                            operation_id: op_id,
                            final_state: OperationState::Paused,
                            failure_kind: None,
                            message: Some(
                                "gracefully paused after active stage completed".to_string(),
                            ),
                            completed_stages,
                            stage_states: to_vec_states(stage_states),
                            failed_stage_id: None,
                            partial_output: None,
                            checkpoint_retained: retained,
                            diagnostics,
                        };
                    }

                    // Persist intermediate checkpoint with completed stage output.
                    let next_pending = plan
                        .stages
                        .iter()
                        .find(|s| !completed_set.contains(&s.stage_id))
                        .map(|s| s.stage_id);
                    self.persist_active_checkpoint(
                        checkpoint,
                        stage_states,
                        &completed_stages,
                        next_pending,
                        None,
                        CheckpointStatus::Active,
                        now,
                    );
                }
                Err(err) => {
                    let partial = PartialStageOutput {
                        stage_id: stage.stage_id,
                        text: err.partial_text.clone(),
                        thinking: err.partial_thinking.clone(),
                        usage: err.usage.as_deref().cloned(),
                        metrics: err.metrics.as_deref().cloned(),
                    };

                    // Check CancelAndPause first!
                    if controls.current_pause_request() == Some(PauseMode::CancelAndPause)
                        && err.kind == ProviderErrorKind::Cancelled
                    {
                        controls.take_pause_request();
                        emit_event(
                            events,
                            &op_id,
                            now,
                            Some(stage.stage_id),
                            OperationEventKind::PauseRequested {
                                mode: PauseMode::CancelAndPause,
                            },
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Pausing,
                            &op_id,
                            now,
                            "cancel-and-pause requested",
                            events,
                        );
                        let _ = transition_stage(
                            stage_states,
                            stage,
                            StageState::RestartRequired,
                            &op_id,
                            now,
                            "interrupted for cancel-and-pause; restart required on resume",
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Paused,
                            &op_id,
                            now,
                            "paused with active stage marked RestartRequired",
                            events,
                        );
                        let retained = self.persist_active_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            Some(stage.stage_id),
                            Some(stage.stage_id),
                            CheckpointStatus::Paused,
                            now,
                        );
                        return ExecutionResult {
                            operation_id: op_id,
                            final_state: OperationState::Paused,
                            failure_kind: None,
                            message: Some(format!(
                                "paused during stage #{}; partial output discarded as executable input and stage marked RestartRequired",
                                stage.stage_id
                            )),
                            completed_stages,
                            stage_states: to_vec_states(stage_states),
                            failed_stage_id: Some(stage.stage_id),
                            partial_output: Some(partial),
                            checkpoint_retained: retained,
                            diagnostics,
                        };
                    }

                    // Operation-wide cancellation vs Stage-only cancellation vs Timeout vs Failure.
                    if op_cancel.is_cancelled() && err.kind == ProviderErrorKind::Cancelled {
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Cancelling,
                            &op_id,
                            now,
                            "operation cancelled",
                            events,
                        );
                        let _ = transition_stage(
                            stage_states,
                            stage,
                            StageState::Cancelled,
                            &op_id,
                            now,
                            "stage cancelled by operation cancel",
                            events,
                        );
                        mark_remaining_skipped(
                            stage_states,
                            &plan.stages,
                            stage.stage_id,
                            &op_id,
                            now,
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Cancelled,
                            &op_id,
                            now,
                            "cancelled",
                            events,
                        );
                        let retained = self.persist_terminal_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            CheckpointStatus::Cancelled,
                            now,
                        );
                        return ExecutionResult {
                            operation_id: op_id,
                            final_state: OperationState::Cancelled,
                            failure_kind: Some(ExecutionFailureKind::Cancelled),
                            message: Some(err.message),
                            completed_stages,
                            stage_states: to_vec_states(stage_states),
                            failed_stage_id: Some(stage.stage_id),
                            partial_output: Some(partial),
                            checkpoint_retained: retained,
                            diagnostics,
                        };
                    }

                    if err.kind == ProviderErrorKind::Cancelled {
                        // Stage-only cancellation: operation is Failed(StageCancelled), NOT OperationState::Cancelled.
                        let _ = transition_stage(
                            stage_states,
                            stage,
                            StageState::Cancelled,
                            &op_id,
                            now,
                            "stage cancelled individually",
                            events,
                        );
                        mark_remaining_skipped(
                            stage_states,
                            &plan.stages,
                            stage.stage_id,
                            &op_id,
                            now,
                            events,
                        );
                        let _ = transition_op(
                            &mut prepared.state,
                            OperationState::Failed,
                            &op_id,
                            now,
                            "stage cancelled (operation not cancelled)",
                            events,
                        );
                        emit_event(
                            events,
                            &op_id,
                            now,
                            Some(stage.stage_id),
                            OperationEventKind::Failed {
                                stage_id: Some(stage.stage_id),
                                kind: ExecutionFailureKind::StageCancelled,
                                message: err.message.clone(),
                            },
                        );
                        let retained = self.persist_active_checkpoint(
                            checkpoint,
                            stage_states,
                            &completed_stages,
                            Some(stage.stage_id),
                            Some(stage.stage_id),
                            CheckpointStatus::Interrupted,
                            now,
                        );
                        return ExecutionResult {
                            operation_id: op_id,
                            final_state: OperationState::Failed,
                            failure_kind: Some(ExecutionFailureKind::StageCancelled),
                            message: Some(format!(
                                "stage #{} cancelled: {}",
                                stage.stage_id, err.message
                            )),
                            completed_stages,
                            stage_states: to_vec_states(stage_states),
                            failed_stage_id: Some(stage.stage_id),
                            partial_output: Some(partial),
                            checkpoint_retained: retained,
                            diagnostics,
                        };
                    }

                    let failure_kind = if matches!(
                        err.kind,
                        ProviderErrorKind::ConnectionTimeout
                            | ProviderErrorKind::RequestTimeout
                            | ProviderErrorKind::StreamIdleTimeout
                    ) {
                        ExecutionFailureKind::TimedOut
                    } else {
                        ExecutionFailureKind::Failed
                    };

                    let _ = transition_stage(
                        stage_states,
                        stage,
                        StageState::Failed,
                        &op_id,
                        now,
                        &err.message,
                        events,
                    );
                    mark_remaining_skipped(
                        stage_states,
                        &plan.stages,
                        stage.stage_id,
                        &op_id,
                        now,
                        events,
                    );
                    let _ = transition_op(
                        &mut prepared.state,
                        OperationState::Failed,
                        &op_id,
                        now,
                        &err.message,
                        events,
                    );
                    emit_event(
                        events,
                        &op_id,
                        now,
                        Some(stage.stage_id),
                        OperationEventKind::Failed {
                            stage_id: Some(stage.stage_id),
                            kind: failure_kind,
                            message: err.message.clone(),
                        },
                    );
                    let retained = self.persist_active_checkpoint(
                        checkpoint,
                        stage_states,
                        &completed_stages,
                        Some(stage.stage_id),
                        Some(stage.stage_id),
                        CheckpointStatus::Interrupted,
                        now,
                    );
                    return ExecutionResult {
                        operation_id: op_id,
                        final_state: OperationState::Failed,
                        failure_kind: Some(failure_kind),
                        message: Some(err.message),
                        completed_stages,
                        stage_states: to_vec_states(stage_states),
                        failed_stage_id: Some(stage.stage_id),
                        partial_output: Some(partial),
                        checkpoint_retained: retained,
                        diagnostics,
                    };
                }
            }
        }

        // Final snapshot verification before accepting Completed result.
        match self.git.verify_snapshot_unchanged(&prepared.snapshot) {
            Ok(true) => {
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Completed,
                    &op_id,
                    now,
                    "all route stages completed",
                    events,
                );
                emit_event(
                    events,
                    &op_id,
                    now,
                    None,
                    OperationEventKind::Completed {
                        completed_stages: completed_stages.len(),
                    },
                );
                let retained = self.persist_terminal_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    CheckpointStatus::Completed,
                    now,
                );
                ExecutionResult {
                    operation_id: op_id,
                    final_state: OperationState::Completed,
                    failure_kind: None,
                    message: None,
                    completed_stages,
                    stage_states: to_vec_states(stage_states),
                    failed_stage_id: None,
                    partial_output: None,
                    checkpoint_retained: retained,
                    diagnostics,
                }
            }
            Ok(false) => self.handle_invalidation(
                prepared,
                checkpoint,
                stage_states,
                completed_stages,
                None,
                "staged snapshot changed before accepting final execution result",
                diagnostics,
                events,
                now,
            ),
            Err(err) => {
                let msg = format!("final snapshot verification failed: {err}");
                let _ = transition_op(
                    &mut prepared.state,
                    OperationState::Failed,
                    &op_id,
                    now,
                    &msg,
                    events,
                );
                let retained = self.persist_active_checkpoint(
                    checkpoint,
                    stage_states,
                    &completed_stages,
                    None,
                    None,
                    CheckpointStatus::Interrupted,
                    now,
                );
                ExecutionResult {
                    operation_id: op_id,
                    final_state: OperationState::Failed,
                    failure_kind: Some(ExecutionFailureKind::SnapshotError),
                    message: Some(msg),
                    completed_stages,
                    stage_states: to_vec_states(stage_states),
                    failed_stage_id: None,
                    partial_output: None,
                    checkpoint_retained: retained,
                    diagnostics,
                }
            }
        }
    }

    fn reassess_stage_policy(
        stage: &RouteStage,
        context_package: &ContextPackage,
        assessment: &EnvironmentAssessment,
        config: &SupervisorConfig,
        now: SystemTime,
    ) -> Result<(FinalExecutionPolicy, Vec<String>), (ExecutionFailureKind, String)> {
        let mut notes = Vec::new();
        let Some(ollama) = &assessment.ollama else {
            return Err((
                ExecutionFailureKind::ModelUnavailable,
                "provider environment unavailable during runtime reassessment".to_string(),
            ));
        };
        if !ollama.available {
            return Err((
                ExecutionFailureKind::ModelUnavailable,
                format!(
                    "local provider became unavailable before stage #{}",
                    stage.stage_id
                ),
            ));
        }

        let Some(inst) = ollama
            .installed_models
            .iter()
            .find(|m| m.name == stage.model_id)
        else {
            return Err((
                ExecutionFailureKind::ModelUnavailable,
                format!(
                    "model '{}' for stage #{} is no longer installed",
                    stage.model_id, stage.stage_id
                ),
            ));
        };
        let loaded = ollama
            .loaded_models
            .iter()
            .find(|m| m.name == stage.model_id);
        let eval = evaluate_model_capability(
            inst,
            loaded,
            ollama.available,
            &stage.requirements,
            &config.constraints,
            &context_package.cost,
            assessment,
            &config.policy_inputs,
            now,
        );

        let prev_disp = stage.assessment.final_policy.disposition;
        let next_disp = eval.final_policy.disposition;
        if prev_disp != next_disp {
            notes.push(format!(
                "stage #{} policy disposition shifted from {prev_disp:?} to {next_disp:?}",
                stage.stage_id
            ));
        }

        match next_disp {
            ExecutionDisposition::Reject => Err((
                ExecutionFailureKind::PolicyRejected,
                format!(
                    "stage #{} rejected by updated final execution policy: {}",
                    stage.stage_id,
                    eval.final_policy.reasons.join("; ")
                ),
            )),
            ExecutionDisposition::Reduce | ExecutionDisposition::Allow => {
                if !eval.eligibility.is_selectable() {
                    Err((
                        ExecutionFailureKind::ModelUnavailable,
                        format!(
                            "stage #{} model '{}' became {:?}: {}",
                            stage.stage_id,
                            stage.model_id,
                            eval.eligibility,
                            eval.reasons.join("; ")
                        ),
                    ))
                } else {
                    Ok((eval.final_policy, notes))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_invalidation(
        &self,
        prepared: &mut PreparedExecution,
        checkpoint: &mut CheckpointRecord,
        stage_states: &BTreeMap<usize, StageState>,
        completed_stages: Vec<StageOutput>,
        failed_stage_id: Option<usize>,
        reason: &str,
        mut diagnostics: Vec<String>,
        events: Option<&mpsc::Sender<OperationEvent>>,
        now: SystemTime,
    ) -> ExecutionResult {
        diagnostics.push(reason.to_string());
        emit_event(
            events,
            &prepared.operation_id,
            now,
            failed_stage_id,
            OperationEventKind::SnapshotInvalidated {
                reason: reason.to_string(),
            },
        );
        let _ = transition_op(
            &mut prepared.state,
            OperationState::Invalidated,
            &prepared.operation_id,
            now,
            reason,
            events,
        );
        let retained = self.persist_active_checkpoint(
            checkpoint,
            stage_states,
            &completed_stages,
            None,
            failed_stage_id,
            CheckpointStatus::Invalidated,
            now,
        );
        ExecutionResult {
            operation_id: prepared.operation_id.clone(),
            final_state: OperationState::Invalidated,
            failure_kind: Some(ExecutionFailureKind::Invalidated),
            message: Some(reason.to_string()),
            completed_stages,
            stage_states: to_vec_states(stage_states),
            failed_stage_id,
            partial_output: None,
            checkpoint_retained: retained,
            diagnostics,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_active_checkpoint(
        &self,
        checkpoint: &mut CheckpointRecord,
        stage_states: &BTreeMap<usize, StageState>,
        completed_stages: &[StageOutput],
        pending_stage_id: Option<usize>,
        interrupted_stage_id: Option<usize>,
        status: CheckpointStatus,
        now: SystemTime,
    ) -> bool {
        let Some(store) = &self.checkpoints else {
            return false;
        };
        checkpoint.stage_states = to_vec_states(stage_states);
        checkpoint.completed_stages = completed_stages.to_vec();
        checkpoint.pending_stage_id = pending_stage_id;
        checkpoint.interrupted_stage_id = interrupted_stage_id;
        checkpoint.updated_at_epoch_ms = system_time_to_epoch_ms(now);
        checkpoint.status = status;
        store.save(checkpoint).is_ok()
    }

    fn persist_terminal_checkpoint(
        &self,
        checkpoint: &mut CheckpointRecord,
        stage_states: &BTreeMap<usize, StageState>,
        completed_stages: &[StageOutput],
        status: CheckpointStatus,
        now: SystemTime,
    ) -> bool {
        let Some(store) = &self.checkpoints else {
            return false;
        };
        let should_delete = match status {
            CheckpointStatus::Completed => self.config.delete_checkpoint_on_complete,
            CheckpointStatus::Cancelled => self.config.delete_checkpoint_on_cancel,
            _ => false,
        };
        if should_delete {
            let _ = store.delete(&checkpoint.operation_id);
            false
        } else {
            self.persist_active_checkpoint(
                checkpoint,
                stage_states,
                completed_stages,
                None,
                None,
                status,
                now,
            )
        }
    }
}

fn to_vec_states(map: &BTreeMap<usize, StageState>) -> Vec<(usize, StageState)> {
    map.iter().map(|(&id, &st)| (id, st)).collect()
}

fn transition_op(
    current: &mut OperationState,
    next: OperationState,
    op_id: &str,
    now: SystemTime,
    detail: &str,
    events: Option<&mpsc::Sender<OperationEvent>>,
) -> Result<(), SupervisorError> {
    validate_operation_transition(*current, next)?;
    let from = *current;
    *current = next;
    emit_event(
        events,
        op_id,
        now,
        None,
        OperationEventKind::OperationStateChanged {
            from,
            to: next,
            detail: detail.to_string(),
        },
    );
    Ok(())
}

fn transition_stage(
    states: &mut BTreeMap<usize, StageState>,
    stage: &RouteStage,
    next: StageState,
    op_id: &str,
    now: SystemTime,
    detail: &str,
    events: Option<&mpsc::Sender<OperationEvent>>,
) -> Result<(), SupervisorError> {
    let from = states
        .get(&stage.stage_id)
        .copied()
        .unwrap_or(StageState::Pending);
    validate_stage_transition(stage.stage_id, from, next)?;
    states.insert(stage.stage_id, next);
    emit_event(
        events,
        op_id,
        now,
        Some(stage.stage_id),
        OperationEventKind::StageStateChanged {
            stage_id: stage.stage_id,
            role_name: stage.role_name.clone(),
            from,
            to: next,
            detail: detail.to_string(),
        },
    );
    Ok(())
}

fn mark_remaining_skipped(
    states: &mut BTreeMap<usize, StageState>,
    stages: &[RouteStage],
    after_stage_id: usize,
    op_id: &str,
    now: SystemTime,
    events: Option<&mpsc::Sender<OperationEvent>>,
) {
    let mut past = false;
    for s in stages {
        if s.stage_id == after_stage_id {
            past = true;
            continue;
        }
        if past && states.get(&s.stage_id) == Some(&StageState::Pending) {
            let _ = transition_stage(
                states,
                s,
                StageState::Skipped,
                op_id,
                now,
                "skipped because an earlier stage did not complete",
                events,
            );
        }
    }
}

fn cancel_error(
    state: &mut OperationState,
    op_id: &str,
    now: SystemTime,
    events: Option<&mpsc::Sender<OperationEvent>>,
) -> SupervisorError {
    let _ = transition_op(
        state,
        OperationState::Cancelling,
        op_id,
        now,
        "cancelled during preparation",
        events,
    );
    let _ = transition_op(
        state,
        OperationState::Cancelled,
        op_id,
        now,
        "cancelled",
        events,
    );
    SupervisorError::Provider {
        kind: ProviderErrorKind::Cancelled,
        message: "operation cancelled during preparation".to_string(),
    }
}

fn emit_event(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    op_id: &str,
    now: SystemTime,
    stage_id: Option<usize>,
    kind: OperationEventKind,
) {
    if let Some(sender) = tx {
        let _ = sender.try_send(OperationEvent {
            operation_id: op_id.to_string(),
            timestamp: now,
            stage_id,
            kind,
        });
    }
}
