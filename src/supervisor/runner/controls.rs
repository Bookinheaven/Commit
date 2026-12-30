//! Execution configuration, cooperative cancellation/pause controls, and request factory contracts.

use crate::analysis::StructuralAnalysis;
use crate::context::ContextPackage;
use crate::diff::ParsedStagedDiff;
use crate::environment::EnvironmentAssessment;
use crate::git::RepositorySnapshot;
use crate::policy::{EffectivePolicyInputs, FinalExecutionPolicy, PreliminaryPolicy};
use crate::provider::ProviderRequest;
use crate::routing::{
    RouteDecision, RouteStage, RoutingConstraints, RoutingPreferences, TaskRequirements,
};
use crate::supervisor::lifecycle::{
    ExecutionFailureKind, OperationEvent, OperationState, PartialStageOutput, PauseMode,
    StageOutput, StageState, SupervisorError,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Default bounded capacity for the supervisor event stream.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 128;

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

    pub(super) fn take_pause_request(&self) -> Option<PauseMode> {
        self.pause_mode.lock().unwrap().take()
    }

    pub(super) fn current_pause_request(&self) -> Option<PauseMode> {
        *self.pause_mode.lock().unwrap()
    }

    pub(super) fn set_active_stage_token(&self, stage_id: usize, token: CancellationToken) {
        let should_cancel = self.op_cancel.is_cancelled()
            || *self.pause_mode.lock().unwrap() == Some(PauseMode::CancelAndPause);
        if should_cancel {
            token.cancel();
        }
        *self.active_stage_cancel.lock().unwrap() = Some((stage_id, token));
    }

    pub(super) fn clear_active_stage_token(&self) {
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
