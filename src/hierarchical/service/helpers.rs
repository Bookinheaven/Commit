//! Shared internal helpers for hierarchical execution (streaming deadlines, JSON fences, diagnostics).

use super::HierarchicalAnalysisRequest;
use crate::hierarchical::model::{AnalysisCoverageReport, HierarchicalExecutionResult};
use crate::policy::ResourcePressureLevel;
use crate::provider::{AiProvider, ProviderEvent, ProviderRequest, ProviderUsage};
use crate::supervisor::{ExecutionFailureKind, OperationEvent, OperationEventKind, OperationState};
use std::collections::BTreeSet;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) fn emit_hier_event(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    operation_id: &str,
    stage_id: Option<usize>,
    kind: OperationEventKind,
) {
    if let Some(sender) = tx {
        let _ = sender.try_send(OperationEvent {
            operation_id: operation_id.to_string(),
            timestamp: SystemTime::now(),
            stage_id,
            kind,
        });
    }
}

pub(super) fn emit_hier_phase(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    operation_id: &str,
    to: OperationState,
    detail: impl Into<String>,
) {
    emit_hier_event(
        tx,
        operation_id,
        None,
        OperationEventKind::OperationStateChanged {
            from: to,
            to,
            detail: detail.into(),
        },
    );
}

pub(super) fn emit_hier_stage_running(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    operation_id: &str,
    stage_id: usize,
    role_name: impl Into<String>,
    detail: impl Into<String>,
) {
    emit_hier_event(
        tx,
        operation_id,
        Some(stage_id),
        OperationEventKind::StageStateChanged {
            stage_id,
            role_name: role_name.into(),
            from: crate::supervisor::StageState::Pending,
            to: crate::supervisor::StageState::Running,
            detail: detail.into(),
        },
    );
}

pub(super) fn emit_hier_usage(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    operation_id: &str,
    stage_id: usize,
    total_input_tokens: u64,
    total_output_tokens: u64,
) {
    emit_hier_event(
        tx,
        operation_id,
        Some(stage_id),
        OperationEventKind::Provider {
            stage_id,
            event: Box::new(ProviderEvent::Usage(ProviderUsage {
                input_tokens: Some(total_input_tokens),
                output_tokens: Some(total_output_tokens),
                raw_metadata: None,
            })),
        },
    );
}

pub(super) fn forward_hier_provider_event(
    tx: Option<&mpsc::Sender<OperationEvent>>,
    operation_id: &str,
    stage_id: usize,
    event: ProviderEvent,
) {
    // Skip raw per-request Usage events so the UI cumulative token counter never regresses;
    // the orchestrator emits cumulative Usage after each completed request.
    if matches!(
        event,
        ProviderEvent::TextDelta { .. }
            | ProviderEvent::Warning { .. }
            | ProviderEvent::Failed { .. }
    ) {
        emit_hier_event(
            tx,
            operation_id,
            Some(stage_id),
            OperationEventKind::Provider {
                stage_id,
                event: Box::new(event),
            },
        );
    }
}

pub(super) fn failed_empty_result(
    req: &HierarchicalAnalysisRequest,
    snap_fp: &str,
    state: OperationState,
    kind: ExecutionFailureKind,
    msg: String,
) -> HierarchicalExecutionResult {
    HierarchicalExecutionResult {
        operation_id: req.operation_id.clone(),
        snapshot_fingerprint: snap_fp.to_string(),
        final_state: state,
        failure_kind: Some(kind),
        group_failure_kind: None,
        failure_message: Some(msg),
        failed_stage_partial_output: None,
        plan: crate::hierarchical::model::HierarchicalAnalysisPlan {
            snapshot_fingerprint: snap_fp.to_string(),
            strategy: crate::hierarchical::model::ProcessingStrategy::HierarchicalSequential,
            staged_file_count: 0,
            analysis_unit_count: 0,
            estimated_request_count: 0,
            estimated_prompt_tokens: 0,
            max_input_tokens: 0,
            estimated_total_input_budget: 0,
            estimated_total_output_budget: 0,
            max_analysis_units: req.limits.max_analysis_units,
            max_requests_per_operation: req.limits.max_requests_per_operation,
            pressure_level: ResourcePressureLevel::Normal,
            planned_partitions: 0,
            batch_count: 0,
            max_batches: req.limits.max_batches,
            max_units_per_batch: req.limits.max_units_per_batch,
            max_total_analysis_units: req.limits.max_total_analysis_units,
            workload_mode: req.limits.workload_mode,
            requires_workload_approval: false,
            approval_preview: None,
            workload_estimate: Default::default(),
            batches: Vec::new(),
            unit_labels: Vec::new(),
            known_omissions: Vec::new(),
            warnings: Vec::new(),
        },
        group_summaries: Vec::new(),
        synthesis_coverage_ledger: None,
        synthesis_plan: None,
        synthesis_output: None,
        coverage_report: AnalysisCoverageReport::default(),
        final_generation: None,
        requests_executed: 0,
        total_input_tokens: 0,
        total_output_tokens: 0,
        stage_timings: Vec::new(),
        warnings: Vec::new(),
        checkpoint_retained: false,
        incomplete_coverage: true,
        synthesis_correction_attempted: false,
        synthesis_correction_applied: false,
        profile_recovery: None,
        interruption_classification: None,
        remaining_input_token_budget: None,
        remaining_output_token_budget: None,
        reused_units_from_checkpoint: 0,
        newly_executed_units: 0,
        current_pressure_level: None,
        workload_approval_preview: None,
    }
}

pub(super) fn push_unique_warning(
    warnings: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
    msg: String,
) {
    if seen.insert(msg.clone()) {
        warnings.push(msg);
    }
}

pub(super) fn looks_truncated_json(raw: &str) -> bool {
    let trimmed = strip_json_fence(raw.trim());
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return false;
    }
    if !trimmed.ends_with('}') {
        return true;
    }
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for ch in trimmed.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else {
            match ch {
                '"' => in_str = true,
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
    }
    in_str || depth != 0
}

pub(super) fn strip_json_fence(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest)
            .trim_start_matches(['\r', '\n']);
        if let Some(body) = after_lang.strip_suffix("```") {
            return body.trim();
        }
        return after_lang.trim();
    }
    trimmed
}

pub(crate) fn estimate_group_prompt_envelope_tokens_for_unit(
    file_count: usize,
    is_partitioned: bool,
) -> u64 {
    // Measure the REAL group-analysis system prompt (currently ~527 tok, not hardcoded ~300),
    // plus analysis-unit header framing, optional partition metadata/symbols, and evidence-ID lines.
    let cpt = crate::context::DEFAULT_CHARS_PER_TOKEN;
    let sys_tokens =
        (super::group_analysis::group_analysis_system_prompt().len() as u64).div_ceil(cpt);
    let unit_hdr = if is_partitioned { 180u64 } else { 110u64 };
    let ev_ids = (file_count.min(28) as u64)
        .saturating_mul(20)
        .max(if is_partitioned { 220 } else { 100 });
    sys_tokens.saturating_add(unit_hdr).saturating_add(ev_ids)
}

/// Non-blocking event routing context for hierarchical provider streaming.
#[derive(Clone, Copy)]
pub(super) struct StreamEventCtx<'a> {
    pub(super) tx: Option<&'a mpsc::Sender<OperationEvent>>,
    pub(super) operation_id: &'a str,
    pub(super) stage_id: usize,
}

pub(super) async fn stream_chat_with_deadline<P: AiProvider>(
    provider: &P,
    req: &ProviderRequest,
    op_cancel: &CancellationToken,
    deadline: std::time::Duration,
    stage_label: &str,
    events: StreamEventCtx<'_>,
) -> Result<crate::provider::ProviderResponse, crate::provider::ProviderError> {
    let stage_cancel = CancellationToken::new();
    let linked_cancel = op_cancel.child_token();
    tokio::select! {
        biased;
        _ = linked_cancel.cancelled() => {
            stage_cancel.cancel();
            Err(crate::provider::ProviderError::simple(
                crate::provider::ProviderErrorKind::Cancelled,
                format!("cancelled during {stage_label}"),
            ))
        }
        _ = tokio::time::sleep(deadline) => {
            stage_cancel.cancel();
            Err(crate::provider::ProviderError::simple(
                crate::provider::ProviderErrorKind::RequestTimeout,
                format!("per-request deadline exceeded during {stage_label}"),
            ))
        }
        r = provider.stream_chat(req, &stage_cancel, |ev| {
            forward_hier_provider_event(events.tx, events.operation_id, events.stage_id, ev);
        }) => r,
    }
}

pub(super) fn map_synthesis_warning_code(qw: &str) -> &'static str {
    if qw.contains("subject length") {
        "subject_length_preference"
    } else if qw.contains("cross-slot anchor mismatch") {
        "cross_slot_anchor_mismatch"
    } else if qw.contains("repeats commit type") || qw.contains("redundantly says 'new feature'") {
        "subject_repeats_type"
    } else if qw.contains("overview repeats") && qw.contains("subject") {
        "overview_repeats_subject"
    } else if qw.contains("concatenates implementation bullets") {
        "overview_concatenates_bullets"
    } else if qw.contains("relationship metadata") {
        "relationship_noise_in_body"
    } else if qw.contains("internal analysis metadata") {
        "internal_metadata_leak"
    } else if qw.contains("omits concrete anchors") {
        "missing_specificity_anchor"
    } else if qw.contains("copies generic group purpose") {
        "copied_generic_purpose"
    } else if qw.contains("generic") {
        "generic_bullet"
    } else if qw.contains("filename") {
        "filename_only_body"
    } else if qw.contains("unsupported test-execution") {
        "unsupported_test_claim"
    } else {
        "synthesis_quality_note"
    }
}

pub(super) fn truncate_partial_output(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 1_024;
    if trimmed.chars().count() <= MAX_CHARS {
        Some(trimmed.to_string())
    } else {
        let prefix: String = trimmed.chars().take(MAX_CHARS).collect();
        Some(format!("{prefix}...[truncated]"))
    }
}

/// Compact overly verbose raw import / `pub use` blobs inside group-summary change items
/// without losing the leading symbol or behavior description.
pub(super) fn compact_change_item(raw: &str) -> String {
    const MAX_LEN: usize = 140;
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= MAX_LEN {
        return normalized;
    }
    if let Some((prefix, _)) = normalized.split_once(": {") {
        let p = prefix.trim();
        if p.chars().count() <= MAX_LEN {
            return format!("{p} (...)");
        }
    }
    if let Some((prefix, _)) = normalized.split_once("pub use ") {
        let head: String = normalized.chars().take(MAX_LEN - 5).collect();
        let cut = head.rfind(',').unwrap_or(head.len());
        let _ = prefix;
        return format!("{} ...", head[..cut].trim_end());
    }
    let head: String = normalized.chars().take(MAX_LEN - 4).collect();
    let cut = head.rfind([',', ' ']).unwrap_or(head.len());
    format!("{} ...", head[..cut].trim_end())
}
