//! Operation and stage state-transition helpers, remaining-stage skipping, and event emission.

use crate::provider::ProviderErrorKind;
use crate::routing::RouteStage;
use crate::supervisor::lifecycle::{
    OperationEvent, OperationEventKind, OperationState, StageState, SupervisorError,
    validate_operation_transition, validate_stage_transition,
};
use std::collections::BTreeMap;
use std::time::SystemTime;
use tokio::sync::mpsc;

pub(super) fn to_vec_states(map: &BTreeMap<usize, StageState>) -> Vec<(usize, StageState)> {
    map.iter().map(|(&id, &st)| (id, st)).collect()
}

pub(super) fn transition_op(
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

pub(super) fn transition_stage(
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

pub(super) fn mark_remaining_skipped(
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

pub(super) fn cancel_error(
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

pub(super) fn emit_event(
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
