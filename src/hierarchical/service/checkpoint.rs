//! Strict checkpoint loading, integrity/identity verification, and atomic persistence.
//!
//! Owns cumulative token/request restoration across resumes and lossless raw-summary
//! persistence. Never silently substitutes models, profiles, or mismatched snapshots.

use super::HierarchicalAnalysisRequest;
use crate::hierarchical::model::{
    AnalysisCoverageReport, AnalysisUnitPlan, ChangeGroupSummary, InterruptionClassification,
};
use crate::provider::ProviderUsage;
use crate::routing::TaskPurpose;
use crate::supervisor::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointExecutionMetadata, CheckpointRecord, CheckpointStagePlan,
    CheckpointStatus, CheckpointStore, ExecutionFailureKind, OperationState, StageOutput,
    StageState, system_time_to_epoch_ms,
};
use std::collections::BTreeMap;
use std::time::SystemTime;

#[allow(clippy::type_complexity)]
pub(super) fn validate_and_load_checkpoint(
    store_opt: Option<&CheckpointStore>,
    repo_fp: &str,
    snap_fp: &str,
    req: &HierarchicalAnalysisRequest,
    unit_plan: &AnalysisUnitPlan,
    resume_strict: bool,
    now: SystemTime,
) -> Result<
    LoadedCheckpoint,
    (
        OperationState,
        ExecutionFailureKind,
        InterruptionClassification,
        String,
        bool,
    ),
> {
    let Some(store) = store_opt else {
        if resume_strict {
            return Err((
                OperationState::Failed,
                ExecutionFailureKind::CheckpointError,
                InterruptionClassification::ExternalInterruption,
                "no checkpoint store configured for resume".to_string(),
                false,
            ));
        }
        return Ok(LoadedCheckpoint::empty(None));
    };

    let cp_exists = store.path_for(&req.operation_id).is_ok_and(|p| p.exists());
    match store.load(&req.operation_id) {
        Ok(existing) => {
            // Verify identity, schema, profile, model, resumability, and unit plan shape.
            if existing.repo_identity_fingerprint != repo_fp {
                if resume_strict {
                    return Err((
                        OperationState::Failed,
                        ExecutionFailureKind::CheckpointError,
                        InterruptionClassification::ExternalInterruption,
                        "checkpoint belongs to a different repository (preserved untouched)"
                            .to_string(),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }
            if existing.snapshot_fingerprint != snap_fp {
                if resume_strict {
                    return Err((
                        OperationState::Invalidated,
                        ExecutionFailureKind::Invalidated,
                        InterruptionClassification::ExternalInterruption,
                        "staged snapshot fingerprint changed since checkpoint was saved (preserved untouched)"
                            .to_string(),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }
            if existing.resource_profile != req.limits.profile {
                if resume_strict {
                    return Err((
                        OperationState::Failed,
                        ExecutionFailureKind::PolicyRejected,
                        InterruptionClassification::PermanentPolicyLimit,
                        format!(
                            "checkpoint profile {:?} does not match requested profile {:?} (refusing silent profile change)",
                            existing.resource_profile, req.limits.profile
                        ),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }
            if let Some(mismatched) = existing
                .route_stages
                .iter()
                .find(|s| !s.model_id.is_empty() && s.model_id != req.model_id)
            {
                if resume_strict {
                    return Err((
                        OperationState::Failed,
                        ExecutionFailureKind::ModelUnavailable,
                        InterruptionClassification::PermanentPolicyLimit,
                        format!(
                            "checkpoint model '{}' does not match requested model '{}' (refusing silent model substitution)",
                            mismatched.model_id, req.model_id
                        ),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }
            if !existing.is_resumable() {
                if resume_strict {
                    return Err((
                        OperationState::Failed,
                        ExecutionFailureKind::CheckpointError,
                        InterruptionClassification::ExternalInterruption,
                        format!(
                            "checkpoint status {:?} is not resumable (preserved untouched)",
                            existing.status
                        ),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }
            let expected_stages = unit_plan.units.len() + 1;
            if existing.route_stages.len() != expected_stages {
                if resume_strict {
                    return Err((
                        OperationState::Failed,
                        ExecutionFailureKind::CheckpointError,
                        InterruptionClassification::ExternalInterruption,
                        format!(
                            "checkpoint stage count ({}) does not match current plan ({expected_stages}) — refusing unsafe partial reuse",
                            existing.route_stages.len()
                        ),
                        true,
                    ));
                }
                return Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                    repo_fp, snap_fp, req, unit_plan, now,
                ))));
            }

            let mut completed_summaries = BTreeMap::new();
            let mut completed_usage = BTreeMap::new();
            let mut summed_in = 0u64;
            let mut summed_out = 0u64;
            for stage in &existing.completed_stages {
                if stage.purpose != TaskPurpose::Analyzer {
                    continue;
                }
                let summary = match serde_json::from_str::<ChangeGroupSummary>(&stage.text) {
                    Ok(s) if s.group_id < unit_plan.units.len() => s,
                    Ok(s) => {
                        return Err((
                            OperationState::Failed,
                            ExecutionFailureKind::CheckpointError,
                            InterruptionClassification::ExecutionFailure,
                            format!(
                                "checkpoint contains out-of-range group summary id #{} (preserved untouched)",
                                s.group_id
                            ),
                            true,
                        ));
                    }
                    Err(e) => {
                        return Err((
                            OperationState::Failed,
                            ExecutionFailureKind::CheckpointError,
                            InterruptionClassification::ExecutionFailure,
                            format!(
                                "checkpoint contains invalid group summary JSON for stage #{}: {e} (preserved untouched)",
                                stage.stage_id
                            ),
                            true,
                        ));
                    }
                };
                if let Some(u) = &stage.usage {
                    summed_in = summed_in.saturating_add(u.input_tokens.unwrap_or(0));
                    summed_out = summed_out.saturating_add(u.output_tokens.unwrap_or(0));
                    completed_usage.insert(summary.group_id, u.clone());
                }
                completed_summaries.insert(summary.group_id, summary);
            }

            let meta = &existing.execution_metadata;
            let mut warnings = Vec::new();
            let total_in = if meta.cumulative_input_tokens > 0 {
                meta.cumulative_input_tokens.max(summed_in)
            } else {
                if !completed_summaries.is_empty() && summed_in == 0 {
                    warnings.push(
                        "legacy v1 checkpoint lacks exact persisted cumulative token counts; continuing from saved summaries while enforcing cumulative request floor"
                            .to_string(),
                    );
                }
                summed_in
            };
            let total_out = if meta.cumulative_output_tokens > 0 {
                meta.cumulative_output_tokens.max(summed_out)
            } else {
                summed_out
            };
            let requests_executed = meta
                .cumulative_requests_executed
                .max(completed_summaries.len());
            let cumulative_elapsed_ms = meta.cumulative_elapsed_ms;

            Ok(LoadedCheckpoint {
                record: Some(existing),
                completed_summaries,
                completed_usage,
                total_in_tokens: total_in,
                total_out_tokens: total_out,
                requests_executed,
                cumulative_elapsed_ms,
                warnings,
            })
        }
        Err(err) => {
            if resume_strict {
                let msg = if cp_exists {
                    format!(
                        "failed to load checkpoint '{}': {err} (preserved untouched)",
                        req.operation_id
                    )
                } else {
                    format!("checkpoint '{}' not found", req.operation_id)
                };
                return Err((
                    OperationState::Failed,
                    ExecutionFailureKind::CheckpointError,
                    InterruptionClassification::ExternalInterruption,
                    msg,
                    cp_exists,
                ));
            }
            Ok(LoadedCheckpoint::empty(Some(init_checkpoint_record(
                repo_fp, snap_fp, req, unit_plan, now,
            ))))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_checkpoint(
    store_opt: Option<&CheckpointStore>,
    cp_opt: &mut Option<CheckpointRecord>,
    completed: &BTreeMap<usize, ChangeGroupSummary>,
    completed_usage: &BTreeMap<usize, ProviderUsage>,
    coverage: &AnalysisCoverageReport,
    total_in_tokens: u64,
    total_out_tokens: u64,
    requests_executed: usize,
    cumulative_elapsed_ms: u64,
    next_stage_id: Option<usize>,
    status: CheckpointStatus,
    is_temporary_pause: bool,
    interruption_kind: Option<&str>,
    interruption_reason: Option<&str>,
    now: SystemTime,
) -> bool {
    let (Some(store), Some(cp)) = (store_opt, cp_opt.as_mut()) else {
        return false;
    };
    let ts = system_time_to_epoch_ms(now);
    cp.status = status;
    cp.updated_at_epoch_ms = ts;
    cp.pending_stage_id = next_stage_id;
    cp.interrupted_stage_id = if matches!(status, CheckpointStatus::Interrupted) {
        next_stage_id
    } else {
        None
    };
    cp.execution_metadata = CheckpointExecutionMetadata {
        cumulative_input_tokens: total_in_tokens,
        cumulative_output_tokens: total_out_tokens,
        cumulative_requests_executed: requests_executed,
        cumulative_elapsed_ms,
        strategy_label: Some("HierarchicalSequential".to_string()),
        batch_count: coverage.batch_count,
        completed_batches: coverage.completed_batches,
        planned_partitions: coverage.planned_partitions,
        analyzed_partitions: coverage.analyzed_partitions,
        failed_partitions: coverage.failed_partitions,
        is_temporary_pause,
        interruption_kind: interruption_kind.map(ToString::to_string),
        interruption_reason: interruption_reason.map(ToString::to_string),
    };
    cp.completed_stages = completed
        .values()
        .filter_map(|s| {
            serde_json::to_string(s).ok().map(|json| StageOutput {
                stage_id: s.group_id,
                role_name: format!("Group#{}", s.group_id),
                model_id: cp
                    .route_stages
                    .first()
                    .map(|r| r.model_id.clone())
                    .unwrap_or_default(),
                purpose: TaskPurpose::Analyzer,
                text: json,
                thinking: None,
                done_reason: Some("stop".to_string()),
                usage: completed_usage.get(&s.group_id).cloned(),
                metrics: None,
                completed_at_epoch_ms: ts,
            })
        })
        .collect();
    cp.stage_states = cp
        .route_stages
        .iter()
        .map(|r| {
            let st = if completed.contains_key(&r.stage_id) {
                StageState::Completed
            } else if cp.interrupted_stage_id == Some(r.stage_id) {
                StageState::RestartRequired
            } else {
                StageState::Pending
            };
            (r.stage_id, st)
        })
        .collect();
    store.save(cp).is_ok()
}

pub(super) struct LoadedCheckpoint {
    pub(super) record: Option<CheckpointRecord>,
    pub(super) completed_summaries: BTreeMap<usize, ChangeGroupSummary>,
    pub(super) completed_usage: BTreeMap<usize, ProviderUsage>,
    pub(super) total_in_tokens: u64,
    pub(super) total_out_tokens: u64,
    pub(super) requests_executed: usize,
    pub(super) cumulative_elapsed_ms: u64,
    pub(super) warnings: Vec<String>,
}

impl LoadedCheckpoint {
    fn empty(record: Option<CheckpointRecord>) -> Self {
        Self {
            record,
            completed_summaries: BTreeMap::new(),
            completed_usage: BTreeMap::new(),
            total_in_tokens: 0,
            total_out_tokens: 0,
            requests_executed: 0,
            cumulative_elapsed_ms: 0,
            warnings: Vec::new(),
        }
    }
}

pub(super) fn init_checkpoint_record(
    repo_fp: &str,
    snap_fp: &str,
    req: &HierarchicalAnalysisRequest,
    unit_plan: &AnalysisUnitPlan,
    now: SystemTime,
) -> CheckpointRecord {
    let ts = system_time_to_epoch_ms(now);
    let mut route_stages: Vec<CheckpointStagePlan> = unit_plan
        .units
        .iter()
        .map(|u| CheckpointStagePlan {
            stage_id: u.unit_id,
            purpose: TaskPurpose::Analyzer,
            role_name: format!("Group#{}", u.unit_id),
            model_id: req.model_id.clone(),
            depends_on_stages: Vec::new(),
        })
        .collect();
    route_stages.push(CheckpointStagePlan {
        stage_id: unit_plan.units.len(),
        purpose: TaskPurpose::Synthesizer,
        role_name: "Synthesizer".to_string(),
        model_id: req.model_id.clone(),
        depends_on_stages: unit_plan.units.iter().map(|u| u.unit_id).collect(),
    });

    CheckpointRecord {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        operation_id: req.operation_id.clone(),
        repo_identity_fingerprint: repo_fp.to_string(),
        snapshot_fingerprint: snap_fp.to_string(),
        resource_profile: req.limits.profile,
        route_stages,
        stage_states: unit_plan
            .units
            .iter()
            .map(|u| (u.unit_id, StageState::Pending))
            .collect(),
        completed_stages: Vec::new(),
        pending_stage_id: unit_plan.units.first().map(|u| u.unit_id),
        interrupted_stage_id: None,
        policy_notes: vec!["hierarchical sequential analysis".to_string()],
        created_at_epoch_ms: ts,
        updated_at_epoch_ms: ts,
        status: CheckpointStatus::Active,
        execution_metadata: CheckpointExecutionMetadata {
            strategy_label: Some("HierarchicalSequential".to_string()),
            ..Default::default()
        },
    }
}
