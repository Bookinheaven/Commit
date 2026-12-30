//! Execution supervisor, lifecycle state machines, and atomic BLAKE3 checkpoints.

pub mod checkpoint;
pub mod lifecycle;
pub mod runner;

pub use checkpoint::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointExecutionMetadata, CheckpointInspection,
    CheckpointInspectionIssue, CheckpointRecord, CheckpointScanResult, CheckpointStagePlan,
    CheckpointStatus, CheckpointStore, compute_repo_identity_fingerprint, system_time_to_epoch_ms,
    validate_operation_id,
};
pub use lifecycle::{
    ExecutionFailureKind, OperationEvent, OperationEventKind, OperationState, PartialStageOutput,
    PauseMode, StageOutput, StageState, SupervisorError, validate_operation_transition,
    validate_stage_transition,
};
pub use runner::{
    DEFAULT_EVENT_CHANNEL_CAPACITY, ExecutionControls, ExecutionResult, ExecutionSupervisor,
    PreparedExecution, StageRequestContext, StageRequestFactory, SupervisorConfig,
    create_event_channel,
};
