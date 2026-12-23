//! Operation and route-stage lifecycle state machines, transition validation, and bounded events.

use crate::provider::{ProviderErrorKind, ProviderEvent, ProviderMetrics, ProviderUsage};
use crate::routing::TaskPurpose;
use serde::{Deserialize, Serialize};
use std::time::SystemTime;
use thiserror::Error;

/// Distinct states for the overall supervised operation lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OperationState {
    Created,
    Preparing,
    CapturingSnapshot,
    ProcessingDiff,
    AnalyzingChanges,
    CompilingContext,
    Routing,
    Ready,
    Executing,
    Pausing,
    Paused,
    Resuming,
    Cancelling,
    Cancelled,
    Completed,
    Failed,
    Invalidated,
}

impl OperationState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Completed | Self::Failed | Self::Invalidated
        )
    }
}

/// Distinct lifecycle states for an individual route stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StageState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    RestartRequired,
    Skipped,
}

/// Explicit pause mode requested by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PauseMode {
    /// Let the active provider request finish and checkpoint before pausing prior to the next stage.
    Graceful,
    /// Cancel the active provider request, mark it `RestartRequired`, and checkpoint as `Paused`.
    CancelAndPause,
}

/// Classification distinguishing cancellation, timeout, invalidation, and failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecutionFailureKind {
    Cancelled,
    StageCancelled,
    TimedOut,
    Failed,
    Invalidated,
    PolicyRejected,
    ModelUnavailable,
    SnapshotError,
    CheckpointError,
}

/// Errors produced by execution supervision, lifecycle transitions, or checkpoints.
#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("invalid operation state transition from {from:?} to {to:?}")]
    InvalidOperationTransition {
        from: OperationState,
        to: OperationState,
    },

    #[error("invalid stage state transition for stage #{stage_id} from {from:?} to {to:?}")]
    InvalidStageTransition {
        stage_id: usize,
        from: StageState,
        to: StageState,
    },

    #[error("invalid operation identifier: {0}")]
    InvalidOperationId(String),

    #[error("stage request construction failed: {0}")]
    RequestBuildFailed(String),

    #[error("snapshot error: {0}")]
    Snapshot(String),

    #[error("diff processing error: {0}")]
    Diff(String),

    #[error("context compilation error: {0}")]
    Context(String),

    #[error("checkpoint error: {0}")]
    Checkpoint(String),

    #[error("unsupported checkpoint schema version {found} (expected {expected})")]
    UnsupportedSchemaVersion { found: u32, expected: u32 },

    #[error("checkpoint checksum mismatch for operation '{operation_id}'")]
    CheckpointChecksumMismatch { operation_id: String },

    #[error("checkpoint invalidated and cannot be resumed: {0}")]
    CheckpointInvalidated(String),

    #[error("checkpoint expired for operation '{0}'")]
    CheckpointExpired(String),

    #[error("repository identity mismatch for checkpoint resume")]
    RepositoryMismatch,

    #[error("snapshot fingerprint mismatch: expected {expected}, found {found}")]
    SnapshotMismatch { expected: String, found: String },

    #[error("provider error ({kind:?}): {message}")]
    Provider {
        kind: ProviderErrorKind,
        message: String,
    },
}

/// Validate an operation lifecycle transition against the centralized state machine.
pub fn validate_operation_transition(
    from: OperationState,
    to: OperationState,
) -> Result<(), SupervisorError> {
    if from == to {
        return Ok(());
    }
    let allowed = match from {
        OperationState::Created => matches!(
            to,
            OperationState::Preparing | OperationState::Cancelling | OperationState::Failed
        ),
        OperationState::Preparing => matches!(
            to,
            OperationState::CapturingSnapshot
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::CapturingSnapshot => matches!(
            to,
            OperationState::ProcessingDiff
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::ProcessingDiff => matches!(
            to,
            OperationState::AnalyzingChanges
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::AnalyzingChanges => matches!(
            to,
            OperationState::CompilingContext
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::CompilingContext => matches!(
            to,
            OperationState::Routing
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Routing => matches!(
            to,
            OperationState::Ready
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Ready => matches!(
            to,
            OperationState::Executing
                | OperationState::Paused
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Executing => matches!(
            to,
            OperationState::Pausing
                | OperationState::Paused
                | OperationState::Cancelling
                | OperationState::Completed
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Pausing => matches!(
            to,
            OperationState::Paused
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Paused => matches!(
            to,
            OperationState::Resuming | OperationState::Cancelling | OperationState::Invalidated
        ),
        OperationState::Resuming => matches!(
            to,
            OperationState::Executing
                | OperationState::Paused
                | OperationState::Cancelling
                | OperationState::Failed
                | OperationState::Invalidated
        ),
        OperationState::Cancelling => matches!(to, OperationState::Cancelled),
        OperationState::Cancelled
        | OperationState::Completed
        | OperationState::Failed
        | OperationState::Invalidated => false,
    };

    if allowed {
        Ok(())
    } else {
        Err(SupervisorError::InvalidOperationTransition { from, to })
    }
}

/// Validate a route-stage lifecycle transition against the centralized state machine.
pub fn validate_stage_transition(
    stage_id: usize,
    from: StageState,
    to: StageState,
) -> Result<(), SupervisorError> {
    if from == to {
        return Ok(());
    }
    let allowed = match from {
        StageState::Pending => matches!(
            to,
            StageState::Running | StageState::Cancelled | StageState::Skipped | StageState::Failed
        ),
        StageState::Running => matches!(
            to,
            StageState::Completed
                | StageState::Failed
                | StageState::Cancelled
                | StageState::RestartRequired
        ),
        StageState::RestartRequired => matches!(
            to,
            StageState::Running | StageState::Cancelled | StageState::Skipped | StageState::Failed
        ),
        StageState::Completed
        | StageState::Failed
        | StageState::Cancelled
        | StageState::Skipped => false,
    };

    if allowed {
        Ok(())
    } else {
        Err(SupervisorError::InvalidStageTransition { stage_id, from, to })
    }
}

/// Completed output of one route stage, available to dependent stages.
///
/// Treated as potentially sensitive when persisted inside owner-only checkpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageOutput {
    pub stage_id: usize,
    pub role_name: String,
    pub model_id: String,
    pub purpose: TaskPurpose,
    pub text: String,
    pub thinking: Option<String>,
    pub done_reason: Option<String>,
    pub usage: Option<ProviderUsage>,
    pub metrics: Option<ProviderMetrics>,
    pub completed_at_epoch_ms: u64,
}

/// Partial output preserved on failure/cancellation (NOT executable input for dependent stages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialStageOutput {
    pub stage_id: usize,
    pub text: String,
    pub thinking: Option<String>,
    pub usage: Option<ProviderUsage>,
    pub metrics: Option<ProviderMetrics>,
}

/// Timestamped, operation-scoped event forwarded over a bounded channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationEvent {
    pub operation_id: String,
    pub timestamp: SystemTime,
    pub stage_id: Option<usize>,
    pub kind: OperationEventKind,
}

/// Distinct operation-level event payloads (keeping provider events cleanly wrapped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationEventKind {
    OperationStateChanged {
        from: OperationState,
        to: OperationState,
        detail: String,
    },
    StageStateChanged {
        stage_id: usize,
        role_name: String,
        from: StageState,
        to: StageState,
        detail: String,
    },
    Provider {
        stage_id: usize,
        event: Box<ProviderEvent>,
    },
    PauseRequested {
        mode: PauseMode,
    },
    Resumed {
        pending_stage_id: Option<usize>,
    },
    PolicyReevaluated {
        stage_id: usize,
        disposition: String,
        warnings: Vec<String>,
        reasons: Vec<String>,
    },
    Warning {
        code: &'static str,
        message: String,
    },
    SnapshotInvalidated {
        reason: String,
    },
    Completed {
        completed_stages: usize,
    },
    Failed {
        stage_id: Option<usize>,
        kind: ExecutionFailureKind,
        message: String,
    },
}
