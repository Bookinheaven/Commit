//! Sequential, checkpoint-aware hierarchical group analysis and final synthesis facade.
//!
//! Owns operation orchestration (`HierarchicalAnalysisService::execute` and `execute_resume`).
//! Delegates cohesive responsibilities to focused submodules:
//! - [`checkpoint`] — strict checkpoint validation, cumulative usage restoration, persistence.
//! - [`progress`] — single-source-of-truth mutually exclusive unit/batch/partition accounting.
//! - [`group_analysis`] — focused evidence catalogs, group prompts/schemas, summary validation.
//! - [`partition_slice`] — snapshot/diff/AST slicing and multi-partition file aggregation.
//! - [`synthesis`] — synthesis schemas, isolated slot prompts, parsing, quality warnings.
//! - [`correction`] — bounded subject/slot correction and strict non-regression checks.
//! - [`anchors`] — changed-symbol and backtick specificity anchor extraction.
//! - [`helpers`] — shared JSON stripping, deadline streaming, warning mapping, failure builders.
//!
//! Does NOT own: git subprocess execution, diff parsing, Tree-sitter extraction, or policy rules.

mod anchors;
mod checkpoint;
mod correction;
pub(crate) mod group_analysis;
pub(crate) mod helpers;
pub(crate) mod partition_slice;
mod progress;
mod synthesis;

pub use anchors::extract_changed_symbol_anchors;
pub use correction::{
    build_slot_correction_schema, build_slot_id_correction_schema, build_subject_correction_schema,
    parse_slot_correction_fixes, parse_slot_id_correction_results, validate_subject_correction,
};
pub use group_analysis::{
    build_focused_group_catalog, build_group_summary_schema, parse_and_validate_group_summary,
    parse_and_validate_group_summary_detailed, prioritized_evidence_ids,
};
pub use partition_slice::aggregate_file_partition_summaries;
pub use synthesis::{
    MAX_SLOTS_PER_SYNTHESIS_GROUP, SMALL_MODEL_SYNTHESIS_CHUNK_SIZE, approx_model_billions,
    assemble_multistage_synthesis_output, build_group_synthesis_schema, build_synthesis_schema,
    build_synthesis_schema_for_plan, detect_cross_slot_mismatches, parse_and_validate_synthesis,
    parse_and_validate_synthesis_for_plan, parse_group_synthesis_results,
    select_synthesis_chunk_size,
};

use crate::analysis::{EvidenceCategory, ParserStatus, analyze_staged_changes};
use crate::context::{
    ApproxCharsPerTokenEstimator, PreliminaryBudget, TokenEstimator, canonical_path_id,
    compile_context_with_default_estimator, render_context_package,
};
use crate::diff::parse_snapshot_diff;
use crate::environment::{ResourceMonitor, SystemProbe};
use crate::generation::prompt::EvidenceCatalog;
use crate::generation::{
    CommitConventionRules, CommitMessage, CommitMessageBody, CommitMessageCandidate,
    GenerationDiagnostics, GenerationOptions, GenerationResult, ValidationWarning,
    validate_candidate_with_style,
};
use crate::git::GitBackend;
use crate::hierarchical::model::{
    AnalysisCoverageReport, GroupFailureKind, HierarchicalBudgetLimits,
    HierarchicalExecutionResult, InterruptionClassification, StageTimingRecord,
    SynthesisCoverageLedger, SynthesisPlan,
};
use crate::hierarchical::partition::{build_analysis_unit_plan, build_dry_run_plan};
use crate::policy::{
    EffectivePolicyInputs, ResourcePressureLevel, evaluate_preliminary_policy_for_model,
};
use crate::provider::{AiProvider, ProviderMessage, ProviderRequest};
use crate::supervisor::{
    CheckpointStatus, CheckpointStore, ExecutionControls, ExecutionFailureKind, OperationEvent,
    OperationState, compute_repo_identity_fingerprint,
};
use anchors::merge_specificity_anchors;
use checkpoint::{persist_checkpoint, validate_and_load_checkpoint};
use correction::{
    build_slot_id_correction_prompt, build_subject_correction_prompt_with_scope_len,
    build_synthesis_revision_prompt, is_strict_non_regression, synthesis_revision_defects,
    synthesis_subject_defects,
};
use group_analysis::build_group_analysis_prompt;
use helpers::{
    StreamEventCtx, emit_hier_phase, emit_hier_stage_running, emit_hier_usage,
    estimate_group_prompt_envelope_tokens_for_unit, failed_empty_result,
    forward_hier_provider_event, looks_truncated_json, map_synthesis_warning_code,
    push_unique_warning, stream_chat_with_deadline, truncate_partial_output,
};
use partition_slice::{
    slice_analysis_for_partition, slice_parsed_diff_for_partition, slice_snapshot,
};
use progress::{ProgressTracker, batch_plan_for_empty, count_summarized_files};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Instant, SystemTime};
use synthesis::{
    build_final_header_synthesis_prompt, build_final_header_synthesis_schema,
    build_group_synthesis_prompt, build_manifest_validation_package,
    build_synthesis_prompt_for_plan, compute_synthesis_quality_warnings,
};
use tokio_util::sync::CancellationToken;

/// Request parameters for sequential hierarchical analysis + synthesis.
#[derive(Debug, Clone)]
pub struct HierarchicalAnalysisRequest {
    pub operation_id: String,
    pub model_id: String,
    pub convention_rules: CommitConventionRules,
    pub options: GenerationOptions,
    pub limits: HierarchicalBudgetLimits,
    pub policy_inputs: EffectivePolicyInputs,
}

/// Service executing bounded sequential group analysis followed by synthesis.
pub struct HierarchicalAnalysisService<G, P, S: SystemProbe> {
    git: G,
    provider: P,
    monitor: ResourceMonitor<S>,
    checkpoints: Option<CheckpointStore>,
    event_tx: Option<tokio::sync::mpsc::Sender<OperationEvent>>,
}

impl<G, P, S> HierarchicalAnalysisService<G, P, S>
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
    ) -> Self {
        Self {
            git,
            provider,
            monitor,
            checkpoints,
            event_tx: None,
        }
    }

    /// Attach an optional bounded event channel for live UI progress and streaming previews.
    /// Events are sent non-blockingly (`try_send`) so slow renderers never stall inference.
    pub fn with_event_sender(mut self, tx: tokio::sync::mpsc::Sender<OperationEvent>) -> Self {
        self.event_tx = Some(tx);
        self
    }

    /// Run sequential group analysis across all units, checkpointing each completed
    /// summary, and synthesize one validated `Detailed` commit message.
    pub async fn execute(
        &self,
        repo_path: &Path,
        req: &HierarchicalAnalysisRequest,
        controls: &ExecutionControls,
        now: SystemTime,
    ) -> HierarchicalExecutionResult {
        self.execute_inner(repo_path, req, controls, now, false, None)
            .await
    }

    /// Execute with an explicit, envelope-bound [`crate::policy::WorkloadApproval`]
    /// (required for `Extended` and `Custom` workload modes).
    pub async fn execute_with_approval(
        &self,
        repo_path: &Path,
        req: &HierarchicalAnalysisRequest,
        approval: Option<&crate::policy::WorkloadApproval>,
        controls: &ExecutionControls,
        now: SystemTime,
    ) -> HierarchicalExecutionResult {
        self.execute_inner(repo_path, req, controls, now, false, approval)
            .await
    }

    /// Strictly resume an existing checkpointed operation.
    ///
    /// Fails explicitly (preserving the checkpoint untouched) if the checkpoint is
    /// missing, corrupt, unsupported, belongs to another repository/snapshot, uses
    /// a different model or profile, is not resumable, or contains invalid summaries.
    pub async fn execute_resume(
        &self,
        repo_path: &Path,
        req: &HierarchicalAnalysisRequest,
        controls: &ExecutionControls,
        now: SystemTime,
    ) -> HierarchicalExecutionResult {
        self.execute_inner(repo_path, req, controls, now, true, None)
            .await
    }

    /// Strictly resume an existing checkpointed operation with an optional fresh
    /// [`crate::policy::WorkloadApproval`] (required when switching modes or raising limits).
    pub async fn execute_resume_with_approval(
        &self,
        repo_path: &Path,
        req: &HierarchicalAnalysisRequest,
        approval: Option<&crate::policy::WorkloadApproval>,
        controls: &ExecutionControls,
        now: SystemTime,
    ) -> HierarchicalExecutionResult {
        self.execute_inner(repo_path, req, controls, now, true, approval)
            .await
    }

    async fn execute_inner(
        &self,
        repo_path: &Path,
        req: &HierarchicalAnalysisRequest,
        controls: &ExecutionControls,
        now: SystemTime,
        resume_strict: bool,
        approval: Option<&crate::policy::WorkloadApproval>,
    ) -> HierarchicalExecutionResult {
        let overall_start = Instant::now();
        let op_cancel = controls.operation_token();

        // 1. Capture authoritative snapshot & build deterministic plan.
        emit_hier_phase(
            self.event_tx.as_ref(),
            &req.operation_id,
            OperationState::CapturingSnapshot,
            "",
        );
        let snapshot = match self.git.capture_snapshot(repo_path) {
            Ok(s) => s,
            Err(err) => {
                return failed_empty_result(
                    req,
                    "",
                    OperationState::Failed,
                    ExecutionFailureKind::SnapshotError,
                    err.to_string(),
                );
            }
        };
        let repo_fp = compute_repo_identity_fingerprint(&snapshot.repo_root);
        let snap_fp = snapshot.fingerprint.to_string();

        emit_hier_phase(
            self.event_tx.as_ref(),
            &req.operation_id,
            OperationState::ProcessingDiff,
            "",
        );
        let parsed_diff = match parse_snapshot_diff(&snapshot) {
            Ok(d) => d,
            Err(err) => {
                return failed_empty_result(
                    req,
                    &snap_fp,
                    OperationState::Failed,
                    ExecutionFailureKind::Failed,
                    err.to_string(),
                );
            }
        };
        emit_hier_phase(
            self.event_tx.as_ref(),
            &req.operation_id,
            OperationState::AnalyzingChanges,
            "",
        );
        let analysis = analyze_staged_changes(&self.git, &snapshot, &parsed_diff);
        let raw_unit_plan =
            build_analysis_unit_plan(&snapshot, &parsed_diff, &analysis, &req.limits);

        // 2. Assess initial environment & policy.
        emit_hier_phase(
            self.event_tx.as_ref(),
            &req.operation_id,
            OperationState::Routing,
            "",
        );
        let assessment = self
            .monitor
            .assess_environment(Some(&self.provider), &op_cancel)
            .await;
        let prelim = crate::policy::evaluate_preliminary_policy_for_model(
            &req.policy_inputs,
            &assessment,
            Some(&req.model_id),
            now,
        );
        let (eff_limits, _) = req.limits.adjust_for_pressure(prelim.pressure_level);
        let (unit_plan, part_diag) =
            crate::hierarchical::partition::refine_unit_plan_for_rendered_budget(
                &snapshot,
                &parsed_diff,
                &analysis,
                raw_unit_plan,
                prelim.max_estimated_input_tokens,
                prelim.max_serialized_bytes,
                eff_limits.per_unit_output_tokens,
                prelim.safety_margin_tokens,
            );
        // Build exact changed-line index `(file_path, hunk_index) -> Vec<line_idx>` once.
        let mut changed_line_map: BTreeMap<(String, usize), Vec<usize>> = BTreeMap::new();
        for f in &parsed_diff.files {
            let p_str = f.change.path.display_lossy();
            for (hi, h) in f.hunks.iter().enumerate() {
                let idxs: Vec<usize> = h
                    .lines
                    .iter()
                    .enumerate()
                    .filter_map(|(li, l)| {
                        matches!(
                            l.kind,
                            crate::diff::DiffLineKind::Added | crate::diff::DiffLineKind::Removed
                        )
                        .then_some(li)
                    })
                    .collect();
                changed_line_map.insert((p_str.clone(), hi), idxs);
            }
        }
        let disable_thinking = assessment
            .ollama
            .as_ref()
            .and_then(|o| o.installed_models.iter().find(|m| m.name == req.model_id))
            .and_then(|m| m.capabilities.as_ref())
            .and_then(|c| c.supports_thinking)
            == Some(true);
        let thinking_mode = if disable_thinking { Some(false) } else { None };
        let est_total_diff_tokens =
            (parsed_diff.raw_byte_len / crate::context::DEFAULT_CHARS_PER_TOKEN).max(1);
        let mut dry_plan = build_dry_run_plan(
            &unit_plan,
            &req.limits,
            prelim.pressure_level,
            prelim.max_estimated_input_tokens,
            est_total_diff_tokens,
        );

        let planned_partitions = unit_plan
            .units
            .iter()
            .filter(|u| u.sub_file_partition.is_some())
            .count();
        let assigned_hunk_set: BTreeSet<(&crate::git::RepoPath, usize)> = unit_plan
            .units
            .iter()
            .flat_map(|u| {
                if let Some(sp) = &u.sub_file_partition {
                    sp.hunk_indices
                        .iter()
                        .map(|&hi| (&sp.file_path, hi))
                        .collect::<Vec<_>>()
                } else {
                    u.files
                        .iter()
                        .flat_map(|f| (0..f.hunk_count).map(move |hi| (&f.path, hi)))
                        .collect::<Vec<_>>()
                }
            })
            .collect();
        let mut coverage = AnalysisCoverageReport {
            captured_by_git: snapshot.manifest.entries.len(),
            parsed_by_diff: parsed_diff.files.len(),
            structurally_analyzed: analysis
                .files
                .iter()
                .filter(|f| {
                    matches!(
                        f.parser_status,
                        ParserStatus::Parsed | ParserStatus::PartialWithErrors
                    )
                })
                .count(),
            included_in_units: unit_plan
                .units
                .iter()
                .flat_map(|u| u.files.iter().map(|f| &f.path))
                .collect::<BTreeSet<_>>()
                .len(),
            total_units: unit_plan.units.len(),
            omitted_or_unsupported: analysis
                .files
                .iter()
                .filter(|f| {
                    matches!(
                        f.parser_status,
                        ParserStatus::UnsupportedLanguage
                            | ParserStatus::SkippedNonText(_)
                            | ParserStatus::Failed
                    )
                })
                .count(),
            parsed_hunks: parsed_diff.total_hunks,
            assigned_hunks: assigned_hunk_set.len(),
            planned_partitions,
            ..Default::default()
        };

        if prelim.pressure_level == ResourcePressureLevel::Critical
            || eff_limits.max_analysis_units == 0
        {
            let is_temp_pressure = prelim.pressure_level == ResourcePressureLevel::Critical
                && req.limits.max_analysis_units > 0;
            let (cp_retained, cp_note) = if resume_strict
                && let Some(store) = &self.checkpoints
                && store.path_for(&req.operation_id).is_ok_and(|p| p.exists())
            {
                (
                    true,
                    "existing checkpoint retained untouched for retry after pressure drops",
                )
            } else {
                (false, "no execution started")
            };
            let tracker = ProgressTracker::default();
            tracker.sync(
                &mut coverage,
                &unit_plan,
                &batch_plan_for_empty(&unit_plan, &eff_limits),
                &BTreeMap::new(),
            );
            coverage.notes.push(format!(
                "paused/rejected due to critical resource pressure ({cp_note})"
            ));
            return early_result(EarlyReturn {
                req,
                snap_fp: &snap_fp,
                state: if is_temp_pressure {
                    OperationState::Paused
                } else {
                    OperationState::Failed
                },
                failure_kind: ExecutionFailureKind::PolicyRejected,
                group_failure_kind: None,
                message: if is_temp_pressure {
                    "critical resource pressure temporarily prevents hierarchical analysis; wait for conditions to recover and retry".to_string()
                } else {
                    "critical resource pressure prevents hierarchical analysis".to_string()
                },
                partial_output: None,
                plan: dry_plan,
                group_summaries: Vec::new(),
                ledger: None,
                synthesis_plan: None,
                coverage,
                requests_executed: 0,
                total_in_tokens: 0,
                total_out_tokens: 0,
                stage_timings: Vec::new(),
                warnings: vec!["critical resource pressure rejected execution".to_string()],
                checkpoint_retained: cp_retained,
                profile_recovery: None,
                interruption_classification: Some(if is_temp_pressure {
                    InterruptionClassification::TemporaryResourcePressure
                } else {
                    InterruptionClassification::PermanentPolicyLimit
                }),
                remaining_in: Some(0),
                remaining_out: Some(0),
                reused_units: 0,
                newly_executed_units: 0,
                pressure: Some(prelim.pressure_level),
            });
        }

        // Verify pinned model exists (never silently substitute or download).
        if let Some(ollama) = &assessment.ollama {
            if !ollama.available {
                return failed_empty_result(
                    req,
                    &snap_fp,
                    OperationState::Failed,
                    ExecutionFailureKind::ModelUnavailable,
                    "local provider is unavailable".to_string(),
                );
            }
            if !ollama
                .installed_models
                .iter()
                .any(|m| m.name == req.model_id)
            {
                return failed_empty_result(
                    req,
                    &snap_fp,
                    OperationState::Failed,
                    ExecutionFailureKind::ModelUnavailable,
                    format!(
                        "pinned model '{}' is not installed (refusing silent substitution)",
                        req.model_id
                    ),
                );
            }
        }

        // Explicit approval gate for Extended / Custom workload modes (fail closed BEFORE any call).
        if !resume_strict && req.limits.workload_mode.requires_explicit_approval() {
            let requested_env = req
                .limits
                .to_resolved_workload()
                .to_envelope(&req.model_id, &snap_fp);
            let approval_err = match approval {
                Some(appr) => appr.verify_for(&requested_env).err(),
                None => Some(crate::policy::WorkloadPolicyError::ApprovalRequired {
                    mode: req.limits.workload_mode,
                    reason: format!(
                        "mode {:?} requires explicit user approval bound to model '{}', snapshot, and finite envelope (in<={}, out<={}, dur<={}s, units<={}, batches<={})",
                        req.limits.workload_mode,
                        req.model_id,
                        requested_env.max_input_tokens,
                        requested_env.max_output_tokens,
                        requested_env.max_duration_secs,
                        requested_env.max_analysis_units,
                        requested_env.max_batches,
                    ),
                }),
            };
            if let Some(err) = approval_err {
                let mut preview = dry_plan.approval_preview.clone();
                if let Some(p) = preview.as_mut() {
                    p.envelope.model_id = req.model_id.clone();
                }
                let mut res = early_result(EarlyReturn {
                    req,
                    snap_fp: &snap_fp,
                    state: OperationState::Failed,
                    failure_kind: ExecutionFailureKind::PolicyRejected,
                    group_failure_kind: None,
                    message: err.to_string(),
                    partial_output: None,
                    plan: dry_plan,
                    group_summaries: Vec::new(),
                    ledger: None,
                    synthesis_plan: None,
                    coverage,
                    requests_executed: 0,
                    total_in_tokens: 0,
                    total_out_tokens: 0,
                    stage_timings: Vec::new(),
                    warnings: vec![err.to_string()],
                    checkpoint_retained: false,
                    profile_recovery: None,
                    interruption_classification: Some(
                        InterruptionClassification::PermanentPolicyLimit,
                    ),
                    remaining_in: Some(eff_limits.max_operation_input_tokens),
                    remaining_out: Some(eff_limits.max_operation_output_tokens),
                    reused_units: 0,
                    newly_executed_units: 0,
                    pressure: Some(prelim.pressure_level),
                });
                res.workload_approval_preview = preview;
                return res;
            }
        }

        // Enforce real resource-budget and hard sequential-batch safety limits.
        // Sequential batch count is NOT concurrency: workloads exceeding the default
        // `max_batches` count are allowed in additional sequential batches whenever they
        // remain within `hard_max_batches()`, `hard_max_total_analysis_units()`, and the
        // cumulative input-token budget (never silently dropping units or raising ceilings).
        let per_batch_cap = eff_limits.max_units_per_batch.max(1);
        let pref_max_batches = eff_limits.max_batches.max(1);
        let hard_max_batches = eff_limits.hard_max_batches().max(1);
        let hard_total_cap = eff_limits.hard_max_total_analysis_units().max(1);
        let batch_plan =
            crate::hierarchical::partition::build_analysis_batches(&unit_plan, per_batch_cap);
        coverage.batch_count = batch_plan.len();
        let required_unit_count = unit_plan.units.len();
        let eff_request_cap = if !eff_limits.enforce_cumulative_limits {
            usize::MAX
        } else if batch_plan.len() > 1 {
            hard_total_cap.saturating_add(1)
        } else {
            eff_limits
                .max_requests_per_operation
                .max(required_unit_count.saturating_add(1))
        };
        let est = crate::hierarchical::partition::estimate_hierarchical_workload_with_cap(
            &unit_plan,
            &eff_limits,
            est_total_diff_tokens,
            Some(prelim.max_estimated_input_tokens),
        );
        // Only enforce cumulative rejections when the user explicitly configured a finite
        // operational budget (`Extended`/`Custom` or `enforce_cumulative_limits = true`).
        let exceeds_hard_cap = eff_limits.enforce_cumulative_limits
            && (required_unit_count > hard_total_cap || batch_plan.len() > hard_max_batches);
        // On fresh execution, refuse predictably over-budget workloads BEFORE making any provider call.
        // On resume, allow checkpoint loading so runtime enforces exact remaining budget against saved usage.
        let exceeds_input_tokens = eff_limits.enforce_cumulative_limits
            && !resume_strict
            && est.total_input_tokens > eff_limits.max_operation_input_tokens;
        let exceeds_output_tokens = eff_limits.enforce_cumulative_limits
            && !resume_strict
            && est.total_output_tokens > eff_limits.max_operation_output_tokens;
        if exceeds_hard_cap || exceeds_input_tokens || exceeds_output_tokens {
            let limiting_reason = if exceeds_hard_cap {
                "hard_unit_limit"
            } else if exceeds_input_tokens {
                "cumulative_input_tokens"
            } else {
                "cumulative_output_tokens"
            };
            let profile_matrix = crate::hierarchical::model::evaluate_profile_compatibility_matrix(
                required_unit_count,
                est.total_input_tokens,
                est.total_output_tokens,
                None,
                prelim.pressure_level,
            );
            let alternatives = crate::hierarchical::model::compatible_profiles_for_workload_full(
                required_unit_count,
                est.total_input_tokens,
                est.total_output_tokens,
                None,
                prelim.pressure_level,
                req.limits.profile,
            );
            let mut ext_preview = dry_plan.approval_preview.clone();
            if let Some(p) = ext_preview.as_mut() {
                p.envelope.model_id = req.model_id.clone();
            }
            let recovery = crate::generation::ProfileRecoveryInfo {
                current_profile: req.limits.profile,
                required_units: required_unit_count,
                current_max_units: hard_total_cap,
                alternatives: alternatives.clone(),
                limiting_reason: Some(limiting_reason.to_string()),
                estimated_input_tokens: Some(est.total_input_tokens),
                current_input_budget: Some(eff_limits.max_operation_input_tokens),
                estimated_output_tokens: Some(est.total_output_tokens),
                current_output_budget: Some(eff_limits.max_operation_output_tokens),
                profile_matrix,
                extended_approval_preview: ext_preview.clone(),
            };
            let alt_hint = if let Some(first) = alternatives.first() {
                format!(
                    "; switch to {:?} (supports up to {} units, ~{} requests, {} in-token budget) with `--profile {}`",
                    first.profile,
                    first.max_analysis_units,
                    first.estimated_request_count,
                    first.estimated_operation_input_tokens,
                    format!("{:?}", first.profile).to_ascii_lowercase(),
                )
            } else {
                "; no configured profile satisfies this workload under current resource pressure"
                    .to_string()
            };
            let detail_msg = if exceeds_output_tokens && !exceeds_input_tokens {
                format!(
                    "workload estimated at {} output tokens ({} units + {} synthesis), exceeding cumulative output-token budget ({}){alt_hint}",
                    est.total_output_tokens,
                    est.unit_analysis_output_tokens,
                    est.synthesis_output_tokens,
                    eff_limits.max_operation_output_tokens
                )
            } else if exceeds_input_tokens {
                format!(
                    "workload estimated at {} input tokens ({required_unit_count} units, avg {}/unit + {} synthesis), exceeding cumulative input-token budget ({}){alt_hint}",
                    est.total_input_tokens,
                    est.per_unit_input_tokens_avg,
                    est.synthesis_input_tokens,
                    eff_limits.max_operation_input_tokens
                )
            } else {
                format!(
                    "analysis requires {required_unit_count} units ({} batches), exceeding hard sequential limit ({hard_total_cap} units, hard_max_batches={hard_max_batches}, per_batch={per_batch_cap}){alt_hint}",
                    batch_plan.len()
                )
            };
            let is_temp_pressure = !exceeds_hard_cap
                && !exceeds_output_tokens
                && est.total_input_tokens <= req.limits.max_operation_input_tokens
                && eff_limits.max_operation_input_tokens < req.limits.max_operation_input_tokens;
            coverage.notes.push(detail_msg.clone());
            dry_plan.warnings.push(detail_msg.clone());
            let err_warnings = dry_plan.warnings.clone();
            let mut res = early_result(EarlyReturn {
                req,
                snap_fp: &snap_fp,
                state: if is_temp_pressure {
                    OperationState::Paused
                } else {
                    OperationState::Failed
                },
                failure_kind: ExecutionFailureKind::PolicyRejected,
                group_failure_kind: None,
                message: detail_msg,
                partial_output: None,
                plan: dry_plan,
                group_summaries: Vec::new(),
                ledger: None,
                synthesis_plan: None,
                coverage,
                requests_executed: 0,
                total_in_tokens: 0,
                total_out_tokens: 0,
                stage_timings: Vec::new(),
                warnings: err_warnings,
                checkpoint_retained: false,
                profile_recovery: Some(recovery),
                interruption_classification: Some(if is_temp_pressure {
                    InterruptionClassification::TemporaryResourcePressure
                } else {
                    InterruptionClassification::PermanentPolicyLimit
                }),
                remaining_in: Some(eff_limits.max_operation_input_tokens),
                remaining_out: Some(eff_limits.max_operation_output_tokens),
                reused_units: 0,
                newly_executed_units: 0,
                pressure: Some(prelim.pressure_level),
            });
            res.workload_approval_preview = ext_preview;
            return res;
        }
        if batch_plan.len() > pref_max_batches {
            dry_plan.warnings.push(format!(
                "executing {required_unit_count} units in {} sequential batches (default={pref_max_batches}, hard_max={hard_max_batches}, per_batch={per_batch_cap}) within cumulative budgets (est. in {}/{}, out {}/{})",
                batch_plan.len(),
                est.total_input_tokens,
                eff_limits.max_operation_input_tokens,
                est.total_output_tokens,
                eff_limits.max_operation_output_tokens
            ));
        }

        // Load & strictly validate checkpoint when resuming (preserving cumulative usage & provenance).
        let loaded = match validate_and_load_checkpoint(
            self.checkpoints.as_ref(),
            &repo_fp,
            &snap_fp,
            req,
            &unit_plan,
            resume_strict,
            approval,
            now,
        ) {
            Ok(l) => l,
            Err((err_state, err_kind, err_class, err_msg, cp_exists)) => {
                let tracker = ProgressTracker::default();
                tracker.sync(&mut coverage, &unit_plan, &batch_plan, &BTreeMap::new());
                coverage.notes.push(err_msg.clone());
                return early_result(EarlyReturn {
                    req,
                    snap_fp: &snap_fp,
                    state: err_state,
                    failure_kind: err_kind,
                    group_failure_kind: None,
                    message: err_msg,
                    partial_output: None,
                    plan: dry_plan,
                    group_summaries: Vec::new(),
                    ledger: None,
                    synthesis_plan: None,
                    coverage,
                    requests_executed: 0,
                    total_in_tokens: 0,
                    total_out_tokens: 0,
                    stage_timings: Vec::new(),
                    warnings: Vec::new(),
                    checkpoint_retained: cp_exists,
                    profile_recovery: None,
                    interruption_classification: Some(err_class),
                    remaining_in: Some(eff_limits.max_operation_input_tokens),
                    remaining_out: Some(eff_limits.max_operation_output_tokens),
                    reused_units: 0,
                    newly_executed_units: 0,
                    pressure: Some(prelim.pressure_level),
                });
            }
        };

        let mut cp_record = loaded.record;
        let mut completed_summaries = loaded.completed_summaries;
        let mut completed_usage = loaded.completed_usage;
        let reused_units_from_checkpoint = completed_summaries.len();
        let mut newly_executed_units = 0usize;
        let mut requests_executed = loaded.requests_executed;
        let mut total_in_tokens = loaded.total_in_tokens;
        let mut total_out_tokens = loaded.total_out_tokens;
        let prior_elapsed = std::time::Duration::from_millis(loaded.cumulative_elapsed_ms);
        let total_elapsed = |start: Instant| prior_elapsed.saturating_add(start.elapsed());
        let mut tracker = ProgressTracker {
            submitted_units: requests_executed.min(unit_plan.units.len()),
            total_changed_lines: part_diag.total_changed_lines,
            assigned_changed_lines: part_diag.assigned_changed_lines,
            duplicate_changed_line_assignments: part_diag.duplicate_changed_line_assignments,
            changed_line_gap_count: part_diag.changed_line_gap_count,
            indivisible_omission_reasons: part_diag.indivisible_units.clone(),
            ..Default::default()
        };
        // Pre-populate changed-line coverage for validated units loaded from checkpoint.
        for u in &unit_plan.units {
            if !completed_summaries.contains_key(&u.unit_id) {
                continue;
            }
            if let Some(sp) = &u.sub_file_partition {
                let p_str = sp.file_path.display_lossy();
                if let Some((s, e)) = sp.line_range {
                    if let Some(&orig_hi) = sp.hunk_indices.first()
                        && let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi))
                    {
                        for &li in cl {
                            if li >= s && li < e {
                                tracker.unique_full_changed_lines.insert((
                                    p_str.clone(),
                                    orig_hi,
                                    li,
                                ));
                            }
                        }
                        tracker.unique_full_hunks.insert((p_str, orig_hi));
                    }
                } else {
                    for &orig_hi in &sp.hunk_indices {
                        if let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi)) {
                            for &li in cl {
                                tracker.unique_full_changed_lines.insert((
                                    p_str.clone(),
                                    orig_hi,
                                    li,
                                ));
                            }
                        }
                        tracker.unique_full_hunks.insert((p_str.clone(), orig_hi));
                    }
                }
            } else {
                for f in &u.files {
                    let p_str = f.path.display_lossy();
                    for orig_hi in 0..f.hunk_count {
                        if let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi)) {
                            for &li in cl {
                                tracker.unique_full_changed_lines.insert((
                                    p_str.clone(),
                                    orig_hi,
                                    li,
                                ));
                            }
                        }
                        tracker.unique_full_hunks.insert((p_str.clone(), orig_hi));
                    }
                }
            }
        }
        let mut stage_timings = Vec::new();
        let mut warnings = Vec::new();
        let mut seen_warnings: BTreeSet<String> = BTreeSet::new();
        for w in &dry_plan.warnings {
            push_unique_warning(&mut warnings, &mut seen_warnings, w.clone());
        }
        for w in loaded.warnings {
            push_unique_warning(&mut warnings, &mut seen_warnings, w);
        }
        let mut cur_pressure = prelim.pressure_level;
        // Preserve any explicit user-configured cumulative budget (including legacy checkpoints
        // like `op-1798630820303` that saved an `Extended`/`Custom` envelope). Default adaptive
        // runs impose NO arbitrary cumulative token, unit, batch, request, or wall cutoff.
        let enforce_cumulative_caps = eff_limits.enforce_cumulative_limits
            || loaded
                .approved_envelope
                .as_ref()
                .is_some_and(|e| e.mode.enforces_cumulative_limits());
        let mut op_input_cap = if enforce_cumulative_caps {
            let mut c = eff_limits
                .max_operation_input_tokens
                .min(req.limits.max_operation_input_tokens);
            if let Some(env) = &loaded.approved_envelope {
                c = c.min(env.max_input_tokens);
            }
            c
        } else {
            u64::MAX
        };
        let mut op_output_cap = if enforce_cumulative_caps {
            let mut c = eff_limits
                .max_operation_output_tokens
                .min(req.limits.max_operation_output_tokens);
            if let Some(env) = &loaded.approved_envelope {
                c = c.min(env.max_output_tokens);
            }
            c
        } else {
            u64::MAX
        };
        let orig_in_cap = if enforce_cumulative_caps {
            req.limits.max_operation_input_tokens
        } else {
            u64::MAX
        };
        let orig_out_cap = if enforce_cumulative_caps {
            req.limits.max_operation_output_tokens
        } else {
            u64::MAX
        };
        let eff_op_deadline = if enforce_cumulative_caps {
            let mut d = eff_limits.max_operation_deadline;
            if let Some(env) = &loaded.approved_envelope {
                d = d.min(std::time::Duration::from_secs(env.max_duration_secs));
            }
            d
        } else {
            std::time::Duration::from_secs(365 * 86_400)
        };
        let eff_request_cap = if enforce_cumulative_caps {
            let mut r = eff_request_cap;
            if let Some(env) = &loaded.approved_envelope {
                r = r.min(env.max_requests);
            }
            r
        } else {
            usize::MAX
        };
        let rem_opt = |cap: u64, used: u64| -> Option<u64> {
            enforce_cumulative_caps.then(|| cap.saturating_sub(used))
        };

        // Immediately sync accurate progress from any restored checkpoint summaries.
        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);

        // 3. Sequential bounded multi-batch group-analysis stages (concurrency = 1).
        for batch in &batch_plan {
            let cur_batch_id = batch.batch_id;
            for &uid in &batch.unit_ids {
                let unit = &unit_plan.units[uid];
                if completed_summaries.contains_key(&unit.unit_id) {
                    continue;
                }

                // Cooperative cancellation check before stage.
                if op_cancel.is_cancelled() {
                    let retained = {
                        tracker.interrupted_unit_ids.insert(unit.unit_id);
                        tracker.paused_batch_id = Some(cur_batch_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Paused,
                            false,
                            Some("UserCancelled"),
                            Some(
                                "operation cancelled by user; completed summaries preserved for resume",
                            ),
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Cancelled,
                        failure_kind: ExecutionFailureKind::Cancelled,
                        group_failure_kind: None,
                        message: "operation cancelled before group analysis".to_string(),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExternalInterruption,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }

                // Operation deadline & request budget enforcement.
                if enforce_cumulative_caps && total_elapsed(overall_start) >= eff_op_deadline {
                    let retained = {
                        tracker.interrupted_unit_ids.insert(unit.unit_id);
                        tracker.paused_batch_id = Some(cur_batch_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Paused,
                            true,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::TimedOut,
                        group_failure_kind: None,
                        message: "operation deadline exceeded during group analysis".to_string(),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExternalInterruption,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }
                if enforce_cumulative_caps && requests_executed >= eff_request_cap {
                    let retained = {
                        tracker.paused_batch_id = Some(cur_batch_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Paused,
                            true,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::PolicyRejected,
                        group_failure_kind: None,
                        message: "max_requests_per_operation reached before completing all units"
                            .to_string(),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::PermanentPolicyLimit,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }

                // Re-verify staged snapshot consistency before EVERY stage.
                let current_fp = match self.git.compute_fingerprint(&snapshot.repo_root) {
                    Ok(f) => f.to_string(),
                    Err(err) => {
                        let retained = {
                            tracker.interrupted_unit_ids.insert(unit.unit_id);
                            tracker.paused_batch_id = Some(cur_batch_id);
                            tracker.sync(
                                &mut coverage,
                                &unit_plan,
                                &batch_plan,
                                &completed_summaries,
                            );
                            persist_checkpoint(
                                self.checkpoints.as_ref(),
                                &mut cp_record,
                                &completed_summaries,
                                &completed_usage,
                                &coverage,
                                total_in_tokens,
                                total_out_tokens,
                                requests_executed,
                                total_elapsed(overall_start).as_millis() as u64,
                                Some(unit.unit_id),
                                CheckpointStatus::Interrupted,
                                false,
                                Some("ExternalInterruption"),
                                None,
                                now,
                            )
                        };
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: OperationState::Invalidated,
                            failure_kind: ExecutionFailureKind::SnapshotError,
                            group_failure_kind: None,
                            message: err.to_string(),
                            partial_output: None,
                            plan: dry_plan,
                            group_summaries: completed_summaries.into_values().collect(),
                            ledger: None,
                            synthesis_plan: None,
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExternalInterruption,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };
                if current_fp != snap_fp {
                    let retained = {
                        tracker.interrupted_unit_ids.insert(unit.unit_id);
                        tracker.paused_batch_id = Some(cur_batch_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Invalidated,
                            false,
                            Some("ExternalInterruption"),
                            None,
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Invalidated,
                        failure_kind: ExecutionFailureKind::Invalidated,
                        group_failure_kind: None,
                        message: "staged snapshot changed between analysis units".to_string(),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExternalInterruption,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }

                // Reassess runtime resource pressure between stages.
                let rt_assess = self
                    .monitor
                    .assess_environment(Some(&self.provider), &op_cancel)
                    .await;
                let rt_prelim = evaluate_preliminary_policy_for_model(
                    &req.policy_inputs,
                    &rt_assess,
                    Some(&req.model_id),
                    now,
                );
                if rt_prelim.pressure_level == ResourcePressureLevel::Critical {
                    let retained = {
                        tracker.paused_batch_id = Some(cur_batch_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Paused,
                            true,
                            Some("TemporaryResourcePressure"),
                            None,
                            now,
                        )
                    };
                    push_unique_warning(
                    &mut warnings,
                    &mut seen_warnings,
                    "critical resource pressure detected between stages; pausing with completed summaries saved".to_string(),
                );
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Paused,
                        failure_kind: ExecutionFailureKind::PolicyRejected,
                        group_failure_kind: None,
                        message: "paused due to critical resource pressure between analysis units"
                            .to_string(),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::TemporaryResourcePressure,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }
                cur_pressure = rt_prelim.pressure_level;
                let (eff_cur, cur_msg) = req.limits.adjust_for_pressure(cur_pressure);
                if enforce_cumulative_caps {
                    op_input_cap = eff_cur.max_operation_input_tokens.min(orig_in_cap);
                    op_output_cap = eff_cur.max_operation_output_tokens.min(orig_out_cap);
                }
                if let Some(m) = cur_msg {
                    push_unique_warning(&mut warnings, &mut seen_warnings, m);
                }

                // Build unit-scoped snapshot/diff/analysis & compile bounded ContextPackage.
                let unit_paths: BTreeSet<&crate::git::RepoPath> =
                    unit.files.iter().map(|f| &f.path).collect();
                let unit_snap = slice_snapshot(&snapshot, &unit_paths);
                let unit_diff = slice_parsed_diff_for_partition(
                    &parsed_diff,
                    &unit_paths,
                    unit.sub_file_partition.as_ref(),
                );
                let unit_ast = slice_analysis_for_partition(
                    &analysis,
                    &unit_paths,
                    unit.sub_file_partition.as_ref(),
                );
                let unit_envelope_est = estimate_group_prompt_envelope_tokens_for_unit(
                    unit.files.len(),
                    unit.sub_file_partition.is_some(),
                );
                let unit_budget = PreliminaryBudget::new(
                    rt_prelim.max_estimated_input_tokens,
                    rt_prelim.max_serialized_bytes,
                )
                .with_reservations(
                    eff_limits.per_unit_output_tokens,
                    rt_prelim.safety_margin_tokens,
                )
                .with_prompt_envelope(unit_envelope_est);

                let unit_pkg = match compile_context_with_default_estimator(
                    &unit_snap,
                    &unit_diff,
                    &unit_ast,
                    &unit_budget,
                ) {
                    Ok(p) => p,
                    Err(err) => {
                        let retained = {
                            tracker.failed_unit_ids.insert(unit.unit_id);
                            tracker.sync(
                                &mut coverage,
                                &unit_plan,
                                &batch_plan,
                                &completed_summaries,
                            );
                            persist_checkpoint(
                                self.checkpoints.as_ref(),
                                &mut cp_record,
                                &completed_summaries,
                                &completed_usage,
                                &coverage,
                                total_in_tokens,
                                total_out_tokens,
                                requests_executed,
                                total_elapsed(overall_start).as_millis() as u64,
                                Some(unit.unit_id),
                                CheckpointStatus::Interrupted,
                                false,
                                Some("ExecutionFailure"),
                                None,
                                now,
                            )
                        };
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: OperationState::Failed,
                            failure_kind: ExecutionFailureKind::Failed,
                            group_failure_kind: None,
                            message: format!(
                                "failed to compile unit #{} context: {err}",
                                unit.unit_id
                            ),
                            partial_output: None,
                            plan: dry_plan,
                            group_summaries: completed_summaries.into_values().collect(),
                            ledger: None,
                            synthesis_plan: None,
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExecutionFailure,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };

                let estimator = ApproxCharsPerTokenEstimator::default();
                let rendered_unit = render_context_package(&unit_pkg, &estimator);
                let unit_catalog = EvidenceCatalog::from_context_package(&unit_pkg);
                let focused_catalog = build_focused_group_catalog(&unit_catalog);
                let (sys_msg, user_msg) =
                    build_group_analysis_prompt(unit, &rendered_unit.text, &focused_catalog);
                let est_req_in =
                    estimator.estimate_text(&sys_msg) + estimator.estimate_text(&user_msg);
                let need_in = total_in_tokens.saturating_add(est_req_in);
                let need_out = total_out_tokens.saturating_add(eff_limits.per_unit_output_tokens);
                if enforce_cumulative_caps && (need_in > op_input_cap || need_out > op_output_cap) {
                    let is_temp_pressure = (op_input_cap < orig_in_cap
                        || op_output_cap < orig_out_cap)
                        && need_in <= orig_in_cap
                        && need_out <= orig_out_cap;
                    let (state, int_class, kind_lbl, msg) = if is_temp_pressure {
                        (
                            OperationState::Paused,
                            InterruptionClassification::TemporaryResourcePressure,
                            "TemporaryResourcePressure",
                            format!(
                                "temporary resource pressure ({cur_pressure:?}) paused execution before unit #{}: effective input cap {op_input_cap} < original ceiling {orig_in_cap} (used={total_in_tokens}, next={est_req_in}); resume when pressure drops",
                                unit.unit_id
                            ),
                        )
                    } else {
                        (
                            OperationState::Failed,
                            InterruptionClassification::PermanentPolicyLimit,
                            "PermanentPolicyLimit",
                            format!(
                                "operation-wide token budget exhausted before completing all units (used_in={total_in_tokens}, next_in={est_req_in}, ceiling_in={orig_in_cap}; used_out={total_out_tokens}, next_out={}, ceiling_out={orig_out_cap})",
                                eff_limits.per_unit_output_tokens
                            ),
                        )
                    };
                    tracker.paused_batch_id = Some(cur_batch_id);
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    let retained = persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        total_elapsed(overall_start).as_millis() as u64,
                        Some(unit.unit_id),
                        CheckpointStatus::Paused,
                        is_temp_pressure,
                        Some(kind_lbl),
                        Some(&msg),
                        now,
                    );
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state,
                        failure_kind: ExecutionFailureKind::PolicyRejected,
                        group_failure_kind: None,
                        message: msg,
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(int_class),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }

                let schema = build_group_summary_schema(&focused_catalog);
                let unit_policy_ceiling = rt_prelim
                    .max_estimated_input_tokens
                    .saturating_add(eff_limits.per_unit_output_tokens)
                    .saturating_add(rt_prelim.safety_margin_tokens)
                    .clamp(2_048, 16_384);
                let unit_needed_ctx = est_req_in
                    .saturating_add(eff_limits.per_unit_output_tokens)
                    .saturating_add(rt_prelim.safety_margin_tokens);
                let ctx_win = if unit_needed_ctx > unit_policy_ceiling {
                    let retained = {
                        tracker.failed_unit_ids.insert(unit.unit_id);
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit.unit_id),
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::PolicyRejected,
                        group_failure_kind: None,
                        message: format!(
                            "group unit #{} requires {} context tokens (prompt={} + output={} + margin={}), exceeding policy ceiling {}",
                            unit.unit_id,
                            unit_needed_ctx,
                            est_req_in,
                            eff_limits.per_unit_output_tokens,
                            rt_prelim.safety_margin_tokens,
                            unit_policy_ceiling
                        ),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: completed_summaries.into_values().collect(),
                        ledger: None,
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExecutionFailure,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                } else {
                    unit_needed_ctx
                        .div_ceil(1024)
                        .saturating_mul(1024)
                        .clamp(2_048, unit_policy_ceiling)
                };
                let provider_req = ProviderRequest::new(
                    &req.model_id,
                    vec![
                        ProviderMessage::system(sys_msg),
                        ProviderMessage::user(user_msg),
                    ],
                )
                .with_max_output_tokens(eff_limits.per_unit_output_tokens)
                .with_context_window_tokens(ctx_win)
                .with_response_schema(schema)
                .with_thinking_mode(thinking_mode)
                .with_temperature(0.1);

                let stage_cancel = CancellationToken::new();
                let linked_cancel = op_cancel.child_token();
                let stage_t0 = Instant::now();
                requests_executed += 1;
                tracker.submitted_units += 1;
                emit_hier_phase(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    OperationState::Executing,
                    format!(
                        "7/8 Analyzing unit {}/{} (batch {}/{}): {}",
                        completed_summaries.len() + 1,
                        unit_plan.units.len(),
                        cur_batch_id + 1,
                        batch_plan.len(),
                        unit.label
                    ),
                );
                emit_hier_stage_running(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    unit.unit_id,
                    format!("Group#{}", unit.unit_id),
                    unit.label.clone(),
                );

                let evt_tx = self.event_tx.as_ref();
                let resp = tokio::select! {
                    biased;
                    _ = linked_cancel.cancelled() => {
                        stage_cancel.cancel();
                        Err(crate::provider::ProviderError::simple(
                            crate::provider::ProviderErrorKind::Cancelled,
                            "cancelled during group analysis",
                        ))
                    }
                    _ = tokio::time::sleep(if enforce_cumulative_caps {
                        eff_op_deadline.saturating_sub(total_elapsed(overall_start)).min(eff_limits.max_request_deadline)
                    } else {
                        eff_limits.max_request_deadline
                    }) => {
                        stage_cancel.cancel();
                        Err(crate::provider::ProviderError::simple(
                            crate::provider::ProviderErrorKind::RequestTimeout,
                            "per-request deadline exceeded during group analysis",
                        ))
                    }
                    r = self.provider.stream_chat(&provider_req, &stage_cancel, |ev| {
                        forward_hier_provider_event(
                            evt_tx,
                            &req.operation_id,
                            unit.unit_id,
                            ev,
                        );
                    }) => r,
                };
                let elapsed_ms = stage_t0.elapsed().as_millis() as u64;

                let response = match resp {
                    Ok(r) => r,
                    Err(err) => {
                        let is_cancel = err.kind == crate::provider::ProviderErrorKind::Cancelled;
                        let group_fail = if is_cancel {
                            None
                        } else if err.kind == crate::provider::ProviderErrorKind::PrematureStreamEnd
                        {
                            Some(GroupFailureKind::PrematureStreamEnd)
                        } else {
                            Some(GroupFailureKind::ProviderFailure)
                        };
                        let partial_diag = truncate_partial_output(&err.partial_text);
                        let retained = {
                            if is_cancel {
                                tracker.interrupted_unit_ids.insert(unit.unit_id);
                                tracker.paused_batch_id = Some(cur_batch_id);
                            } else {
                                tracker.failed_unit_ids.insert(unit.unit_id);
                            }
                            tracker.sync(
                                &mut coverage,
                                &unit_plan,
                                &batch_plan,
                                &completed_summaries,
                            );
                            persist_checkpoint(
                                self.checkpoints.as_ref(),
                                &mut cp_record,
                                &completed_summaries,
                                &completed_usage,
                                &coverage,
                                total_in_tokens,
                                total_out_tokens,
                                requests_executed,
                                total_elapsed(overall_start).as_millis() as u64,
                                Some(unit.unit_id),
                                if is_cancel {
                                    CheckpointStatus::Paused
                                } else {
                                    CheckpointStatus::Interrupted
                                },
                                false,
                                Some(if is_cancel {
                                    "UserCancelled"
                                } else {
                                    "ExecutionFailure"
                                }),
                                if is_cancel {
                                    Some(
                                        "operation cancelled by user; completed summaries preserved for resume",
                                    )
                                } else {
                                    None
                                },
                                now,
                            )
                        };
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: if is_cancel {
                                OperationState::Cancelled
                            } else {
                                OperationState::Failed
                            },
                            failure_kind: if is_cancel {
                                ExecutionFailureKind::Cancelled
                            } else {
                                ExecutionFailureKind::Failed
                            },
                            group_failure_kind: group_fail,
                            message: format!(
                                "group analysis unit #{} failed: {}",
                                unit.unit_id, err.message
                            ),
                            partial_output: partial_diag,
                            plan: dry_plan,
                            group_summaries: completed_summaries.into_values().collect(),
                            ledger: None,
                            synthesis_plan: None,
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExecutionFailure,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };

                let in_tok = response.usage.as_ref().and_then(|u| u.input_tokens);
                let out_tok = response.usage.as_ref().and_then(|u| u.output_tokens);
                total_in_tokens = total_in_tokens.saturating_add(in_tok.unwrap_or(est_req_in));
                total_out_tokens = total_out_tokens.saturating_add(out_tok.unwrap_or(0));
                emit_hier_usage(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    unit.unit_id,
                    total_in_tokens,
                    total_out_tokens,
                );
                stage_timings.push(StageTimingRecord {
                    stage_label: format!("group#{}", unit.unit_id),
                    unit_id: Some(unit.unit_id),
                    batch_id: Some(cur_batch_id),
                    input_tokens: in_tok,
                    output_tokens: out_tok,
                    elapsed_ms,
                });

                // Parse & strictly verify every evidence reference against the full snapshot unit catalog.
                let mut summary = match parse_and_validate_group_summary_detailed(
                    &response.text,
                    unit,
                    &unit_catalog,
                ) {
                    Ok(s) => s,
                    Err((raw_kind, msg)) => {
                        let exhausted = out_tok
                            .is_some_and(|t| t >= eff_limits.per_unit_output_tokens)
                            && (raw_kind == GroupFailureKind::MalformedJson
                                || looks_truncated_json(&response.text));
                        let group_fail = if exhausted {
                            GroupFailureKind::OutputTokenExhaustion
                        } else {
                            raw_kind
                        };
                        let detail = if group_fail == GroupFailureKind::OutputTokenExhaustion {
                            format!(
                                "invalid group summary for unit #{} (output-token exhaustion at {}/{} tokens): {msg}",
                                unit.unit_id,
                                out_tok.unwrap_or(0),
                                eff_limits.per_unit_output_tokens
                            )
                        } else {
                            format!("invalid group summary for unit #{}: {msg}", unit.unit_id)
                        };
                        let retained = {
                            tracker.failed_unit_ids.insert(unit.unit_id);
                            tracker.sync(
                                &mut coverage,
                                &unit_plan,
                                &batch_plan,
                                &completed_summaries,
                            );
                            persist_checkpoint(
                                self.checkpoints.as_ref(),
                                &mut cp_record,
                                &completed_summaries,
                                &completed_usage,
                                &coverage,
                                total_in_tokens,
                                total_out_tokens,
                                requests_executed,
                                total_elapsed(overall_start).as_millis() as u64,
                                Some(unit.unit_id),
                                CheckpointStatus::Interrupted,
                                false,
                                Some("ExecutionFailure"),
                                None,
                                now,
                            )
                        };
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: OperationState::Failed,
                            failure_kind: ExecutionFailureKind::Failed,
                            group_failure_kind: Some(group_fail),
                            message: detail,
                            partial_output: truncate_partial_output(&response.text),
                            plan: dry_plan,
                            group_summaries: completed_summaries.into_values().collect(),
                            ledger: None,
                            synthesis_plan: None,
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExecutionFailure,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };

                // Attach grounded specificity anchors strictly from changed AST symbols
                // (hunk_associations — never unchanged symbols) and concrete backtick tokens.
                let ast_anchors = extract_changed_symbol_anchors(&unit_ast, 6);
                summary.implementation_anchors =
                    merge_specificity_anchors(&ast_anchors, &summary.changes, 6);

                // Aggregate unique file & hunk coverage across units/partitions (never double-count
                // a single hunk split across `ContiguousLineRange` partitions).
                for sf in &unit_pkg.selected_files {
                    let p_str = sf.file_path.display_lossy();
                    let is_part = sf.hunks.iter().any(|h| h.is_partial)
                        || (sf.total_hunks_in_file > 0 && sf.hunks.len() < sf.total_hunks_in_file);
                    if let Some(sp) = &unit.sub_file_partition {
                        let orig_part = sp.hunk_indices.first().copied().unwrap_or(0);
                        let entry_key = (p_str.clone(), orig_part);
                        if sp.line_range.is_some() {
                            if is_part {
                                tracker.unique_partial_hunks.insert(entry_key.clone());
                                tracker.unique_full_hunks.remove(&entry_key);
                            } else if !tracker.unique_partial_hunks.contains(&entry_key) {
                                tracker.unique_full_hunks.insert(entry_key.clone());
                            }
                            tracker.unique_omitted_hunks.remove(&entry_key);
                        } else {
                            for (local_i, h) in sf.hunks.iter().enumerate() {
                                let orig_hi =
                                    sp.hunk_indices.get(local_i).copied().unwrap_or(local_i);
                                let hk = (p_str.clone(), orig_hi);
                                tracker.unique_omitted_hunks.remove(&hk);
                                if h.is_partial {
                                    tracker.unique_partial_hunks.insert(hk.clone());
                                    tracker.unique_full_hunks.remove(&hk);
                                } else if !tracker.unique_partial_hunks.contains(&hk) {
                                    tracker.unique_full_hunks.insert(hk);
                                }
                            }
                        }
                    } else {
                        for h in &sf.hunks {
                            let hk = (p_str.clone(), h.hunk_index);
                            tracker.unique_omitted_hunks.remove(&hk);
                            if h.is_partial {
                                tracker.unique_partial_hunks.insert(hk.clone());
                                tracker.unique_full_hunks.remove(&hk);
                            } else if !tracker.unique_partial_hunks.contains(&hk) {
                                tracker.unique_full_hunks.insert(hk);
                            }
                        }
                    }
                    let prev = tracker
                        .unit_file_state
                        .get(&p_str)
                        .copied()
                        .unwrap_or(false);
                    tracker
                        .unit_file_state
                        .insert(p_str.clone(), prev || is_part);
                    if crate::context::renderer::path_evidence_selection_tier(&p_str) == 0 {
                        let prev_p = tracker
                            .unit_primary_state
                            .get(&p_str)
                            .copied()
                            .unwrap_or(false);
                        tracker.unit_primary_state.insert(p_str, prev_p || is_part);
                    }
                }
                for dec in &unit_pkg.evidence_decisions {
                    if dec.outcome == crate::context::DecisionOutcome::Omitted
                        && dec.unit_kind == crate::context::EvidenceUnitKind::DiffHunk
                        && let (Some(fp_path), Some(local_hi)) = (&dec.file_path, dec.hunk_index)
                    {
                        let p_str = fp_path.display_lossy();
                        let orig_hi = unit
                            .sub_file_partition
                            .as_ref()
                            .and_then(|sp| sp.hunk_indices.get(local_hi).copied())
                            .unwrap_or(local_hi);
                        let hk = (p_str.clone(), orig_hi);
                        if !tracker.unique_full_hunks.contains(&hk)
                            && !tracker.unique_partial_hunks.contains(&hk)
                        {
                            tracker.unique_omitted_hunks.insert(hk);
                        }
                        if let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi)) {
                            let (lo, hi_end) = unit
                                .sub_file_partition
                                .as_ref()
                                .and_then(|sp| sp.line_range)
                                .unwrap_or((0, usize::MAX));
                            for &li in cl {
                                if li >= lo && li < hi_end {
                                    let clk = (p_str.clone(), orig_hi, li);
                                    if !tracker.unique_full_changed_lines.contains(&clk)
                                        && !tracker.unique_partial_changed_lines.contains(&clk)
                                    {
                                        tracker.unique_omitted_changed_lines.insert(clk);
                                    }
                                }
                            }
                        }
                    }
                }
                // Record exact changed-line representation for included diff slices.
                for sf in &unit_pkg.selected_files {
                    let p_str = sf.file_path.display_lossy();
                    if let Some(sp) = &unit.sub_file_partition {
                        if let Some((s, e)) = sp.line_range {
                            let is_part = sf.hunks.iter().any(|h| h.is_partial);
                            if let Some(&orig_hi) = sp.hunk_indices.first()
                                && let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi))
                            {
                                for &li in cl {
                                    if li >= s && li < e {
                                        let clk = (p_str.clone(), orig_hi, li);
                                        tracker.unique_omitted_changed_lines.remove(&clk);
                                        if is_part {
                                            tracker
                                                .unique_partial_changed_lines
                                                .insert(clk.clone());
                                            tracker.unique_full_changed_lines.remove(&clk);
                                        } else if !tracker
                                            .unique_partial_changed_lines
                                            .contains(&clk)
                                        {
                                            tracker.unique_full_changed_lines.insert(clk);
                                        }
                                    }
                                }
                            }
                        } else {
                            for (local_i, h) in sf.hunks.iter().enumerate() {
                                let orig_hi =
                                    sp.hunk_indices.get(local_i).copied().unwrap_or(local_i);
                                if let Some(cl) = changed_line_map.get(&(p_str.clone(), orig_hi)) {
                                    for &li in cl {
                                        let clk = (p_str.clone(), orig_hi, li);
                                        tracker.unique_omitted_changed_lines.remove(&clk);
                                        if h.is_partial {
                                            tracker
                                                .unique_partial_changed_lines
                                                .insert(clk.clone());
                                            tracker.unique_full_changed_lines.remove(&clk);
                                        } else if !tracker
                                            .unique_partial_changed_lines
                                            .contains(&clk)
                                        {
                                            tracker.unique_full_changed_lines.insert(clk);
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        for h in &sf.hunks {
                            if let Some(cl) = changed_line_map.get(&(p_str.clone(), h.hunk_index)) {
                                for &li in cl {
                                    let clk = (p_str.clone(), h.hunk_index, li);
                                    tracker.unique_omitted_changed_lines.remove(&clk);
                                    if h.is_partial {
                                        tracker.unique_partial_changed_lines.insert(clk.clone());
                                        tracker.unique_full_changed_lines.remove(&clk);
                                    } else if !tracker.unique_partial_changed_lines.contains(&clk) {
                                        tracker.unique_full_changed_lines.insert(clk);
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(u) = response.usage.clone() {
                    completed_usage.insert(unit.unit_id, u);
                }
                completed_summaries.insert(unit.unit_id, summary);
                newly_executed_units += 1;
                tracker.failed_unit_ids.remove(&unit.unit_id);
                tracker.interrupted_unit_ids.remove(&unit.unit_id);
                tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                let _ = persist_checkpoint(
                    self.checkpoints.as_ref(),
                    &mut cp_record,
                    &completed_summaries,
                    &completed_usage,
                    &coverage,
                    total_in_tokens,
                    total_out_tokens,
                    requests_executed,
                    total_elapsed(overall_start).as_millis() as u64,
                    unit_plan
                        .units
                        .iter()
                        .find(|u| !completed_summaries.contains_key(&u.unit_id))
                        .map(|u| u.unit_id),
                    CheckpointStatus::Paused,
                    false,
                    None,
                    None,
                    now,
                );
            }
            tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
        }

        // Phase 6: Strict pre-synthesis gate — never synthesize from incomplete work.
        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
        let units_reconciled = coverage.total_units
            == coverage.summarized_units
                + coverage.failed_units
                + coverage.interrupted_units
                + coverage.pending_units;
        let ready_for_synthesis = completed_summaries.len() == required_unit_count
            && coverage.failed_units == 0
            && coverage.interrupted_units == 0
            && coverage.pending_units == 0
            && coverage.completed_batches == coverage.batch_count
            && coverage.failed_partitions == 0
            && coverage.analyzed_partitions == coverage.planned_partitions
            && units_reconciled;
        if !ready_for_synthesis {
            coverage.notes.push(
                "synthesis blocked because required batches, units, or partitions are incomplete"
                    .to_string(),
            );
            return early_result(EarlyReturn {
            req,
            snap_fp: &snap_fp,
            state: OperationState::Failed,
            failure_kind: ExecutionFailureKind::Failed,
            group_failure_kind: None,
            message:
                    "cannot synthesize commit message with incomplete batch, unit, or partition coverage"
                        .to_string(),
            partial_output: None,
            plan: dry_plan,
            group_summaries: completed_summaries.into_values().collect(),
            ledger: None,
            synthesis_plan: None,
            coverage,
            requests_executed,
            total_in_tokens,
            total_out_tokens,
            stage_timings,
            warnings,
            checkpoint_retained: true,
            profile_recovery: None,
            interruption_classification: Some(InterruptionClassification::ExecutionFailure),
            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
            reused_units: reused_units_from_checkpoint,
            newly_executed_units,
            pressure: Some(cur_pressure),
        });
        }

        // Final snapshot consistency check before synthesis (fail closed on fingerprint errors).
        match self.git.compute_fingerprint(&snapshot.repo_root) {
            Ok(fp_now) if fp_now.as_str() == snap_fp => {}
            Ok(_) => {
                let retained = {
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        total_elapsed(overall_start).as_millis() as u64,
                        None,
                        CheckpointStatus::Invalidated,
                        false,
                        Some("ExternalInterruption"),
                        None,
                        now,
                    )
                };
                return early_result(EarlyReturn {
                    req,
                    snap_fp: &snap_fp,
                    state: OperationState::Invalidated,
                    failure_kind: ExecutionFailureKind::Invalidated,
                    group_failure_kind: None,
                    message: "staged snapshot changed before final synthesis".to_string(),
                    partial_output: None,
                    plan: dry_plan,
                    group_summaries: completed_summaries.into_values().collect(),
                    ledger: None,
                    synthesis_plan: None,
                    coverage,
                    requests_executed,
                    total_in_tokens,
                    total_out_tokens,
                    stage_timings,
                    warnings,
                    checkpoint_retained: retained,
                    profile_recovery: None,
                    interruption_classification: Some(
                        InterruptionClassification::ExternalInterruption,
                    ),
                    remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                    remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                    reused_units: reused_units_from_checkpoint,
                    newly_executed_units,
                    pressure: Some(cur_pressure),
                });
            }
            Err(err) => {
                let retained = {
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        total_elapsed(overall_start).as_millis() as u64,
                        None,
                        CheckpointStatus::Interrupted,
                        false,
                        Some("ExecutionFailure"),
                        None,
                        now,
                    )
                };
                return early_result(EarlyReturn {
                    req,
                    snap_fp: &snap_fp,
                    state: OperationState::Invalidated,
                    failure_kind: ExecutionFailureKind::SnapshotError,
                    group_failure_kind: None,
                    message: format!(
                        "failed to verify snapshot fingerprint before synthesis: {err}"
                    ),
                    partial_output: None,
                    plan: dry_plan,
                    group_summaries: completed_summaries.into_values().collect(),
                    ledger: None,
                    synthesis_plan: None,
                    coverage,
                    requests_executed,
                    total_in_tokens,
                    total_out_tokens,
                    stage_timings,
                    warnings,
                    checkpoint_retained: retained,
                    profile_recovery: None,
                    interruption_classification: Some(
                        InterruptionClassification::ExternalInterruption,
                    ),
                    remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                    remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                    reused_units: reused_units_from_checkpoint,
                    newly_executed_units,
                    pressure: Some(cur_pressure),
                });
            }
        }

        // 4. Deterministically aggregate multi-partition sub-file summaries into one
        //    coherent file-level summary before constructing the coverage ledger & plan
        //    (avoids redundant synthesis bullets & prompt bloat without extra LLM calls).
        let raw_completed_unit_count = completed_summaries.len();
        let raw_summarized_files = count_summarized_files(&unit_plan, &completed_summaries);
        let (ordered_summaries, aggregated_file_summaries) =
            aggregate_file_partition_summaries(&unit_plan, &completed_summaries);
        let ledger = SynthesisCoverageLedger::from_summaries(&ordered_summaries);
        let synthesis_plan =
            match SynthesisPlan::from_ledger(&ledger, &unit_plan.cross_unit_relationships) {
                Ok(p) => p,
                Err(err) => {
                    let retained = {
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            None,
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        )
                    };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::Failed,
                        group_failure_kind: Some(GroupFailureKind::MalformedJson),
                        message: format!("synthesis plan invariant failed: {err}"),
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: ordered_summaries,
                        ledger: Some(ledger),
                        synthesis_plan: None,
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExecutionFailure,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }
            };
        let mut synth_catalog = EvidenceCatalog::default();
        for entry in &snapshot.manifest.entries {
            synth_catalog.insert_entry(
                format!("file:{}", canonical_path_id(&entry.path)),
                EvidenceCategory::ManifestSummary,
            );
        }
        for s in &ordered_summaries {
            synth_catalog.insert_entry(
                format!("summary:group#{}", s.group_id),
                EvidenceCategory::HierarchicalSummary,
            );
        }
        for (idx, _rel) in unit_plan
            .cross_unit_relationships
            .iter()
            .take(24)
            .enumerate()
        {
            synth_catalog.insert_entry(
                format!("cross_rel:{idx}"),
                EvidenceCategory::HeuristicGrouping,
            );
        }

        let estimator = ApproxCharsPerTokenEstimator::default();
        const MIN_SYNTH_OUTPUT_TOKENS: u64 = 128;
        let synth_chunk_size = select_synthesis_chunk_size(
            &req.model_id,
            None,
            prelim.reserved_output_tokens,
            cur_pressure,
        );
        let use_multistage_synth = synthesis_plan.slots.len() > synth_chunk_size;
        let mut completed_synth_slots: BTreeMap<usize, String> =
            loaded.completed_synthesis_slots.clone();
        let mut completed_synth_by_slot_id: BTreeMap<String, String> =
            loaded.completed_synthesis_by_slot_id.clone();
        for slot in &synthesis_plan.slots {
            let sid = slot.effective_slot_id();
            if let Some(b) = completed_synth_by_slot_id.get(&sid) {
                completed_synth_slots
                    .entry(slot.slot_index)
                    .or_insert_with(|| b.clone());
            }
        }
        let mut completed_stage_b_header: Option<String> = loaded.completed_stage_b_header.clone();
        let mut completed_corrected_slots: BTreeMap<String, String> =
            loaded.completed_corrected_slots.clone();
        let mut attempted_correction_slot_ids: BTreeSet<String> =
            loaded.attempted_correction_slot_ids.clone();
        // Expand cumulative request cap for required bounded Stage-A synthesis requests.
        // Bounded corrections ONLY run within remaining headroom — never silently overriding
        // an explicit tight single-batch `max_requests_per_operation` cap.
        let extra_synth_reqs = if use_multistage_synth {
            synthesis_plan.slots.len().div_ceil(synth_chunk_size)
        } else {
            0
        };
        let extra_corr_reqs =
            if eff_limits.workload_mode.requires_explicit_approval() || batch_plan.len() > 1 {
                synthesis_plan.slots.len().div_ceil(synth_chunk_size)
            } else {
                0
            };
        let eff_request_cap = if enforce_cumulative_caps {
            eff_request_cap
                .saturating_add(extra_synth_reqs)
                .saturating_add(extra_corr_reqs)
        } else {
            usize::MAX
        };

        if use_multistage_synth {
            // Stage A: bounded slot-ID-keyed chunks (model-aware: 4 for <=4B, up to 8 for larger).
            for (g_idx, chunk) in synthesis_plan.slots.chunks(synth_chunk_size).enumerate() {
                let expected_ids: Vec<String> = chunk
                    .iter()
                    .map(crate::hierarchical::model::SynthesisSlot::effective_slot_id)
                    .collect();
                if chunk.iter().zip(expected_ids.iter()).all(|(s, sid)| {
                    completed_synth_by_slot_id.contains_key(sid)
                        || completed_synth_slots.contains_key(&s.slot_index)
                }) {
                    continue;
                }
                let (g_sys, g_user) = build_group_synthesis_prompt(chunk);
                let est_g_in = estimator.estimate_text(&g_sys) + estimator.estimate_text(&g_user);
                let g_out_cap = if enforce_cumulative_caps {
                    prelim
                        .reserved_output_tokens
                        .min(op_output_cap.saturating_sub(total_out_tokens))
                } else {
                    prelim.reserved_output_tokens
                };
                let g_policy_ceiling = prelim
                    .max_estimated_input_tokens
                    .saturating_add(g_out_cap)
                    .saturating_add(prelim.safety_margin_tokens)
                    .clamp(2_048, 16_384);
                let g_needed_ctx = est_g_in
                    .saturating_add(g_out_cap)
                    .saturating_add(prelim.safety_margin_tokens);
                let g_elapsed = total_elapsed(overall_start);
                if (enforce_cumulative_caps
                    && (total_in_tokens.saturating_add(est_g_in) > op_input_cap
                        || requests_executed >= eff_request_cap
                        || g_elapsed >= eff_op_deadline))
                    || g_out_cap < MIN_SYNTH_OUTPUT_TOKENS
                    || g_needed_ctx > g_policy_ceiling
                {
                    let reason = format!(
                        "bounded group synthesis #{g_idx} halted safely (used_in={total_in_tokens}/{op_input_cap}, used_out={total_out_tokens}/{op_output_cap}, reqs={requests_executed}/{eff_request_cap}, elapsed={}s/{}s)",
                        g_elapsed.as_secs(),
                        eff_limits.max_operation_deadline.as_secs()
                    );
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    let retained = persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        g_elapsed.as_millis() as u64,
                        Some(unit_plan.units.len()),
                        CheckpointStatus::Paused,
                        true,
                        Some("PermanentPolicyLimit"),
                        Some(&reason),
                        now,
                    );
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::PolicyRejected,
                        group_failure_kind: None,
                        message: reason,
                        partial_output: None,
                        plan: dry_plan,
                        group_summaries: ordered_summaries,
                        ledger: Some(ledger),
                        synthesis_plan: Some(synthesis_plan),
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::PermanentPolicyLimit,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }
                let g_deadline = if enforce_cumulative_caps {
                    eff_op_deadline
                        .saturating_sub(g_elapsed)
                        .min(eff_limits.max_request_deadline)
                } else {
                    eff_limits.max_request_deadline
                };
                let g_ctx = g_needed_ctx
                    .div_ceil(1024)
                    .saturating_mul(1024)
                    .clamp(2_048, g_policy_ceiling);
                let g_req = ProviderRequest::new(
                    &req.model_id,
                    vec![
                        ProviderMessage::system(g_sys),
                        ProviderMessage::user(g_user),
                    ],
                )
                .with_max_output_tokens(g_out_cap)
                .with_context_window_tokens(g_ctx)
                .with_response_schema(build_group_synthesis_schema(&expected_ids))
                .with_thinking_mode(thinking_mode)
                .with_temperature(req.options.temperature.unwrap_or(0.1));

                let gt0 = Instant::now();
                requests_executed += 1;
                let total_synth_chunks = synthesis_plan.slots.len().div_ceil(synth_chunk_size);
                emit_hier_phase(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    OperationState::Executing,
                    format!(
                        "7/8 Synthesizing bullets (chunk {}/{total_synth_chunks})",
                        g_idx + 1
                    ),
                );
                emit_hier_stage_running(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    unit_plan.units.len() + g_idx,
                    format!("SynthGroup#{g_idx}"),
                    "synthesizing bullets",
                );
                let g_resp = match stream_chat_with_deadline(
                    &self.provider,
                    &g_req,
                    &op_cancel,
                    g_deadline,
                    &format!("group synthesis #{g_idx}"),
                    StreamEventCtx {
                        tx: self.event_tx.as_ref(),
                        operation_id: &req.operation_id,
                        stage_id: unit_plan.units.len() + g_idx,
                    },
                )
                .await
                {
                    Ok(r) => r,
                    Err(err) => {
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        let retained = persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit_plan.units.len()),
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        );
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: OperationState::Failed,
                            failure_kind: ExecutionFailureKind::Failed,
                            group_failure_kind: Some(GroupFailureKind::ProviderFailure),
                            message: format!("group synthesis #{g_idx} failed: {}", err.message),
                            partial_output: truncate_partial_output(&err.partial_text),
                            plan: dry_plan,
                            group_summaries: ordered_summaries,
                            ledger: Some(ledger),
                            synthesis_plan: Some(synthesis_plan),
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExecutionFailure,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };
                let g_in = g_resp.usage.as_ref().and_then(|u| u.input_tokens);
                let g_out = g_resp.usage.as_ref().and_then(|u| u.output_tokens);
                total_in_tokens = total_in_tokens.saturating_add(g_in.unwrap_or(est_g_in));
                total_out_tokens = total_out_tokens.saturating_add(g_out.unwrap_or(0));
                emit_hier_usage(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    unit_plan.units.len() + g_idx,
                    total_in_tokens,
                    total_out_tokens,
                );
                stage_timings.push(StageTimingRecord {
                    stage_label: format!("synth_group#{g_idx}"),
                    unit_id: None,
                    batch_id: None,
                    input_tokens: g_in,
                    output_tokens: g_out,
                    elapsed_ms: gt0.elapsed().as_millis() as u64,
                });
                let by_id = match parse_group_synthesis_results(&g_resp.text, &expected_ids) {
                    Ok(m) => m,
                    Err((gkind, msg)) => {
                        let gfail = if g_out.is_some_and(|t| t >= g_out_cap)
                            && looks_truncated_json(&g_resp.text)
                        {
                            GroupFailureKind::OutputTokenExhaustion
                        } else {
                            gkind
                        };
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        let retained = persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit_plan.units.len()),
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            Some(&msg),
                            now,
                        );
                        return early_result(EarlyReturn {
                            req,
                            snap_fp: &snap_fp,
                            state: OperationState::Failed,
                            failure_kind: ExecutionFailureKind::Failed,
                            group_failure_kind: Some(gfail),
                            message: format!("group synthesis #{g_idx} validation failed: {msg}"),
                            partial_output: truncate_partial_output(&g_resp.text),
                            plan: dry_plan,
                            group_summaries: ordered_summaries,
                            ledger: Some(ledger),
                            synthesis_plan: Some(synthesis_plan),
                            coverage,
                            requests_executed,
                            total_in_tokens,
                            total_out_tokens,
                            stage_timings,
                            warnings,
                            checkpoint_retained: retained,
                            profile_recovery: None,
                            interruption_classification: Some(
                                InterruptionClassification::ExecutionFailure,
                            ),
                            remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                            remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                            reused_units: reused_units_from_checkpoint,
                            newly_executed_units,
                            pressure: Some(cur_pressure),
                        });
                    }
                };
                for (slot, sid) in chunk.iter().zip(expected_ids.iter()) {
                    if let Some(btext) = by_id.get(sid) {
                        completed_synth_by_slot_id.insert(sid.clone(), btext.clone());
                        completed_synth_slots.insert(slot.slot_index, btext.clone());
                    }
                }
                if let Some(cp) = cp_record.as_mut() {
                    cp.execution_metadata.completed_synthesis_slots = completed_synth_slots.clone();
                    cp.execution_metadata.completed_synthesis_by_slot_id =
                        completed_synth_by_slot_id.clone();
                }
                tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                let _ = persist_checkpoint(
                    self.checkpoints.as_ref(),
                    &mut cp_record,
                    &completed_summaries,
                    &completed_usage,
                    &coverage,
                    total_in_tokens,
                    total_out_tokens,
                    requests_executed,
                    total_elapsed(overall_start).as_millis() as u64,
                    Some(unit_plan.units.len()),
                    CheckpointStatus::Paused,
                    true,
                    Some("SynthesisInProgress"),
                    None,
                    now,
                );
            }
        }

        let (synth_sys, synth_user) = if use_multistage_synth {
            build_final_header_synthesis_prompt(
                &snapshot,
                &synthesis_plan,
                &completed_synth_slots,
                &req.convention_rules,
                req.options.developer_context.as_deref(),
            )
        } else {
            build_synthesis_prompt_for_plan(
                &snapshot,
                &synthesis_plan,
                &unit_plan.cross_unit_relationships,
                &req.convention_rules,
                req.options.developer_context.as_deref(),
            )
        };
        let est_synth_in =
            estimator.estimate_text(&synth_sys) + estimator.estimate_text(&synth_user);
        let synth_output_cap = if enforce_cumulative_caps {
            prelim
                .reserved_output_tokens
                .min(op_output_cap.saturating_sub(total_out_tokens))
        } else {
            prelim.reserved_output_tokens
        };
        let synth_policy_ceiling = prelim
            .max_estimated_input_tokens
            .saturating_add(synth_output_cap)
            .saturating_add(prelim.safety_margin_tokens)
            .clamp(2_048, 16_384);
        let synth_needed_ctx = est_synth_in
            .saturating_add(synth_output_cap)
            .saturating_add(prelim.safety_margin_tokens);
        let synth_need_in = total_in_tokens.saturating_add(est_synth_in);
        let synth_need_out = total_out_tokens.saturating_add(MIN_SYNTH_OUTPUT_TOKENS);
        let synth_elapsed = total_elapsed(overall_start);
        if enforce_cumulative_caps && synth_elapsed >= eff_op_deadline {
            tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
            let reason = format!(
                "operation deadline exceeded before final synthesis ({}s elapsed >= {}s limit)",
                synth_elapsed.as_secs(),
                eff_limits.max_operation_deadline.as_secs()
            );
            let retained = persist_checkpoint(
                self.checkpoints.as_ref(),
                &mut cp_record,
                &completed_summaries,
                &completed_usage,
                &coverage,
                total_in_tokens,
                total_out_tokens,
                requests_executed,
                synth_elapsed.as_millis() as u64,
                Some(unit_plan.units.len()),
                CheckpointStatus::Paused,
                true,
                Some("ExternalInterruption"),
                Some(&reason),
                now,
            );
            return early_result(EarlyReturn {
                req,
                snap_fp: &snap_fp,
                state: OperationState::Failed,
                failure_kind: ExecutionFailureKind::TimedOut,
                group_failure_kind: None,
                message: reason,
                partial_output: None,
                plan: dry_plan,
                group_summaries: ordered_summaries,
                ledger: Some(ledger),
                synthesis_plan: Some(synthesis_plan),
                coverage,
                requests_executed,
                total_in_tokens,
                total_out_tokens,
                stage_timings,
                warnings,
                checkpoint_retained: retained,
                profile_recovery: None,
                interruption_classification: Some(InterruptionClassification::ExternalInterruption),
                remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                reused_units: reused_units_from_checkpoint,
                newly_executed_units,
                pressure: Some(cur_pressure),
            });
        }
        let synth_req_deadline = if enforce_cumulative_caps {
            eff_op_deadline
                .saturating_sub(synth_elapsed)
                .min(eff_limits.max_request_deadline)
        } else {
            eff_limits.max_request_deadline
        };
        if (enforce_cumulative_caps
            && (synth_need_in > op_input_cap || requests_executed >= eff_request_cap))
            || synth_output_cap < MIN_SYNTH_OUTPUT_TOKENS
            || synth_needed_ctx > synth_policy_ceiling
        {
            let is_temp_pressure = synth_needed_ctx <= synth_policy_ceiling
                && requests_executed < eff_request_cap
                && (op_input_cap < orig_in_cap || op_output_cap < orig_out_cap)
                && synth_need_in <= orig_in_cap
                && synth_need_out <= orig_out_cap;
            let (state, int_class, kind_lbl, reason) = if synth_needed_ctx > synth_policy_ceiling {
                (
                    OperationState::Failed,
                    InterruptionClassification::PermanentPolicyLimit,
                    "PermanentPolicyLimit",
                    format!(
                        "synthesis requires {synth_needed_ctx} context tokens (prompt={est_synth_in} + output={synth_output_cap} + margin={}), exceeding policy ceiling {synth_policy_ceiling}",
                        prelim.safety_margin_tokens
                    ),
                )
            } else if is_temp_pressure {
                (
                    OperationState::Paused,
                    InterruptionClassification::TemporaryResourcePressure,
                    "TemporaryResourcePressure",
                    format!(
                        "temporary resource pressure ({cur_pressure:?}) paused before final synthesis: effective input cap {op_input_cap} < original ceiling {orig_in_cap} (used={total_in_tokens}, synth={est_synth_in})"
                    ),
                )
            } else {
                (
                    OperationState::Failed,
                    InterruptionClassification::PermanentPolicyLimit,
                    "PermanentPolicyLimit",
                    "operation-wide request/token budget exhausted before final synthesis"
                        .to_string(),
                )
            };
            tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
            let retained = persist_checkpoint(
                self.checkpoints.as_ref(),
                &mut cp_record,
                &completed_summaries,
                &completed_usage,
                &coverage,
                total_in_tokens,
                total_out_tokens,
                requests_executed,
                total_elapsed(overall_start).as_millis() as u64,
                Some(unit_plan.units.len()),
                CheckpointStatus::Paused,
                is_temp_pressure,
                Some(kind_lbl),
                Some(&reason),
                now,
            );
            return early_result(EarlyReturn {
                req,
                snap_fp: &snap_fp,
                state,
                failure_kind: ExecutionFailureKind::PolicyRejected,
                group_failure_kind: None,
                message: reason,
                partial_output: None,
                plan: dry_plan,
                group_summaries: ordered_summaries,
                ledger: Some(ledger),
                synthesis_plan: Some(synthesis_plan),
                coverage,
                requests_executed,
                total_in_tokens,
                total_out_tokens,
                stage_timings,
                warnings,
                checkpoint_retained: retained,
                profile_recovery: None,
                interruption_classification: Some(int_class),
                remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                reused_units: reused_units_from_checkpoint,
                newly_executed_units,
                pressure: Some(cur_pressure),
            });
        }
        let synth_schema = if use_multistage_synth {
            build_final_header_synthesis_schema(&req.convention_rules)
        } else {
            build_synthesis_schema_for_plan(&synthesis_plan, &req.convention_rules)
        };
        let synth_ctx = synth_needed_ctx
            .div_ceil(1024)
            .saturating_mul(1024)
            .clamp(2_048, synth_policy_ceiling);

        let (synth_text, s_out, synth_usage, synth_metrics) = if let Some(cached_hdr) =
            completed_stage_b_header.clone()
        {
            (cached_hdr, None, None, None)
        } else {
            let synth_req = ProviderRequest::new(
                &req.model_id,
                vec![
                    ProviderMessage::system(synth_sys),
                    ProviderMessage::user(synth_user),
                ],
            )
            .with_max_output_tokens(synth_output_cap)
            .with_context_window_tokens(synth_ctx)
            .with_response_schema(synth_schema.clone())
            .with_thinking_mode(thinking_mode)
            .with_temperature(req.options.temperature.unwrap_or(0.1));

            let synth_t0 = Instant::now();
            requests_executed += 1;
            emit_hier_phase(
                self.event_tx.as_ref(),
                &req.operation_id,
                OperationState::Executing,
                if use_multistage_synth {
                    "7/8 Synthesizing commit header"
                } else {
                    "7/8 Synthesizing commit message"
                },
            );
            emit_hier_stage_running(
                self.event_tx.as_ref(),
                &req.operation_id,
                unit_plan.units.len(),
                "Synthesizer",
                "final synthesis",
            );
            let synth_resp = match stream_chat_with_deadline(
                &self.provider,
                &synth_req,
                &op_cancel,
                synth_req_deadline,
                "final synthesis",
                StreamEventCtx {
                    tx: self.event_tx.as_ref(),
                    operation_id: &req.operation_id,
                    stage_id: unit_plan.units.len(),
                },
            )
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    let retained = {
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            None,
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            None,
                            now,
                        )
                    };
                    let gfail =
                        if err.kind == crate::provider::ProviderErrorKind::PrematureStreamEnd {
                            GroupFailureKind::PrematureStreamEnd
                        } else {
                            GroupFailureKind::ProviderFailure
                        };
                    return early_result(EarlyReturn {
                        req,
                        snap_fp: &snap_fp,
                        state: OperationState::Failed,
                        failure_kind: ExecutionFailureKind::Failed,
                        group_failure_kind: Some(gfail),
                        message: format!("synthesis failed: {}", err.message),
                        partial_output: truncate_partial_output(&err.partial_text),
                        plan: dry_plan,
                        group_summaries: ordered_summaries,
                        ledger: Some(ledger),
                        synthesis_plan: Some(synthesis_plan),
                        coverage,
                        requests_executed,
                        total_in_tokens,
                        total_out_tokens,
                        stage_timings,
                        warnings,
                        checkpoint_retained: retained,
                        profile_recovery: None,
                        interruption_classification: Some(
                            InterruptionClassification::ExecutionFailure,
                        ),
                        remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                        remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                        reused_units: reused_units_from_checkpoint,
                        newly_executed_units,
                        pressure: Some(cur_pressure),
                    });
                }
            };
            let synth_ms = synth_t0.elapsed().as_millis() as u64;
            let s_in = synth_resp.usage.as_ref().and_then(|u| u.input_tokens);
            let s_out = synth_resp.usage.as_ref().and_then(|u| u.output_tokens);
            total_in_tokens = total_in_tokens.saturating_add(s_in.unwrap_or(est_synth_in));
            total_out_tokens = total_out_tokens.saturating_add(s_out.unwrap_or(0));
            emit_hier_usage(
                self.event_tx.as_ref(),
                &req.operation_id,
                unit_plan.units.len(),
                total_in_tokens,
                total_out_tokens,
            );
            stage_timings.push(StageTimingRecord {
                stage_label: "synthesis".to_string(),
                unit_id: None,
                batch_id: None,
                input_tokens: s_in,
                output_tokens: s_out,
                elapsed_ms: synth_ms,
            });
            (synth_resp.text, s_out, synth_resp.usage, synth_resp.metrics)
        };

        // Parse & deterministically assemble SynthesisOutput from slot-ID-verified bullets.
        let parse_res = if use_multistage_synth {
            assemble_multistage_synthesis_output(
                &synth_text,
                &synthesis_plan,
                &completed_synth_slots,
                &synth_catalog,
                &req.convention_rules,
            )
        } else {
            parse_and_validate_synthesis_for_plan(
                &synth_text,
                &synthesis_plan,
                &synth_catalog,
                &req.convention_rules,
            )
        };
        let mut synth_out = match parse_res {
            Ok(p) => {
                if use_multistage_synth && completed_stage_b_header.is_none() {
                    completed_stage_b_header = Some(synth_text.clone());
                    if let Some(cp) = cp_record.as_mut() {
                        cp.execution_metadata.completed_stage_b_header =
                            completed_stage_b_header.clone();
                    }
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    let _ = persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        total_elapsed(overall_start).as_millis() as u64,
                        Some(unit_plan.units.len()),
                        CheckpointStatus::Paused,
                        true,
                        Some("StageBCompleted"),
                        None,
                        now,
                    );
                }
                p
            }
            Err((raw_kind, err)) => {
                let gfail = if s_out.is_some_and(|t| t >= synth_output_cap)
                    && (raw_kind == GroupFailureKind::MalformedJson
                        || looks_truncated_json(&synth_text))
                {
                    GroupFailureKind::OutputTokenExhaustion
                } else {
                    raw_kind
                };
                let retained = {
                    tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                    persist_checkpoint(
                        self.checkpoints.as_ref(),
                        &mut cp_record,
                        &completed_summaries,
                        &completed_usage,
                        &coverage,
                        total_in_tokens,
                        total_out_tokens,
                        requests_executed,
                        total_elapsed(overall_start).as_millis() as u64,
                        None,
                        CheckpointStatus::Interrupted,
                        false,
                        Some("ExecutionFailure"),
                        None,
                        now,
                    )
                };
                return early_result(EarlyReturn {
                    req,
                    snap_fp: &snap_fp,
                    state: OperationState::Failed,
                    failure_kind: ExecutionFailureKind::Failed,
                    group_failure_kind: Some(gfail),
                    message: format!("synthesis validation failed: {err}"),
                    partial_output: truncate_partial_output(&synth_text),
                    plan: dry_plan,
                    group_summaries: ordered_summaries,
                    ledger: Some(ledger),
                    synthesis_plan: Some(synthesis_plan),
                    coverage,
                    requests_executed,
                    total_in_tokens,
                    total_out_tokens,
                    stage_timings,
                    warnings,
                    checkpoint_retained: retained,
                    profile_recovery: None,
                    interruption_classification: Some(InterruptionClassification::ExecutionFailure),
                    remaining_in: Some(op_input_cap.saturating_sub(total_in_tokens)),
                    remaining_out: Some(op_output_cap.saturating_sub(total_out_tokens)),
                    reused_units: reused_units_from_checkpoint,
                    newly_executed_units,
                    pressure: Some(cur_pressure),
                });
            }
        };
        // Re-apply any previously validated corrections restored from checkpoint.
        if !completed_corrected_slots.is_empty() {
            for slot in &synthesis_plan.slots {
                let sid = slot.effective_slot_id();
                if let Some(fixed) = completed_corrected_slots.get(&sid)
                    && let Some(b) = synth_out.implementation_bullets.get_mut(slot.slot_index)
                {
                    b.text = fixed.clone();
                }
            }
            let title_only = synth_out
                .subject
                .split_once(':')
                .map(|(_, r)| r.trim().to_string())
                .unwrap_or_else(|| synth_out.subject.clone());
            synth_out.quality_warnings = compute_synthesis_quality_warnings(
                &synth_out.subject,
                &title_only,
                &synth_out.overview,
                &synthesis_plan,
                &synth_out.implementation_bullets,
                &req.convention_rules,
            );
        }

        let validation_pkg = build_manifest_validation_package(&snapshot, &parsed_diff, &analysis);
        let resolved_scope = crate::generation::scope::resolve_scope_with_feedback(
            &validation_pkg.manifest_summary.entries,
            &req.convention_rules,
            req.options
                .revision
                .as_ref()
                .and_then(|r| r.user_feedback.as_deref()),
        );
        let resolved_scope_len = resolved_scope
            .scope
            .as_deref()
            .map(|s| s.chars().count() + 2) // "(scope)"
            .unwrap_or(0);

        // Bounded, chunked, slot-ID-keyed corrections when cross-slot contamination is detected.
        // Every chunk is strictly bounded by `synth_chunk_size`, validated independently per slot,
        // accounted in cumulative budgets, and checkpointed so resume skips completed chunks.
        let mut correction_attempted = !attempted_correction_slot_ids.is_empty();
        let mut correction_applied = !completed_corrected_slots.is_empty();
        let initial_mismatches =
            detect_cross_slot_mismatches(&synthesis_plan, &synth_out.implementation_bullets);
        if !initial_mismatches.is_empty() {
            let pending_mismatches: Vec<crate::hierarchical::model::CrossSlotMismatch> =
                initial_mismatches
                    .into_iter()
                    .filter(|m| {
                        synthesis_plan.slots.get(m.slot_index).is_some_and(|s| {
                            !attempted_correction_slot_ids.contains(&s.effective_slot_id())
                        })
                    })
                    .collect();
            for (c_idx, chunk) in pending_mismatches.chunks(synth_chunk_size).enumerate() {
                let chunk_ids: Vec<String> = chunk
                    .iter()
                    .filter_map(|m| synthesis_plan.slots.get(m.slot_index))
                    .map(crate::hierarchical::model::SynthesisSlot::effective_slot_id)
                    .collect();
                if chunk_ids.is_empty() {
                    continue;
                }
                let (fix_sys, fix_user) =
                    build_slot_id_correction_prompt(&synthesis_plan, chunk, &synth_out);
                let est_fix_in =
                    estimator.estimate_text(&fix_sys) + estimator.estimate_text(&fix_user);
                let fix_out_cap = if enforce_cumulative_caps {
                    prelim
                        .reserved_output_tokens
                        .min(op_output_cap.saturating_sub(total_out_tokens))
                } else {
                    prelim.reserved_output_tokens
                };
                let fix_needed_ctx = est_fix_in
                    .saturating_add(fix_out_cap)
                    .saturating_add(prelim.safety_margin_tokens);
                let snap_ok = self
                    .git
                    .compute_fingerprint(&snapshot.repo_root)
                    .is_ok_and(|f| f.as_str() == snap_fp);
                let budget_ok = snap_ok
                    && !op_cancel.is_cancelled()
                    && (!enforce_cumulative_caps
                        || (total_elapsed(overall_start) < eff_op_deadline
                            && requests_executed < eff_request_cap
                            && total_in_tokens.saturating_add(est_fix_in) <= op_input_cap))
                    && fix_needed_ctx <= synth_policy_ceiling
                    && fix_out_cap >= 64;
                if !budget_ok {
                    push_unique_warning(
                        &mut warnings,
                        &mut seen_warnings,
                        format!(
                            "cross-slot anchor mismatch detected, but operation budget/state prevented correction retry (chunk #{c_idx}); preserving original bullets"
                        ),
                    );
                    break;
                }
                correction_attempted = true;
                let fix_schema = build_slot_id_correction_schema(&chunk_ids);
                let fix_ctx = fix_needed_ctx
                    .div_ceil(1024)
                    .saturating_mul(1024)
                    .clamp(2_048, synth_policy_ceiling);
                let fix_req = ProviderRequest::new(
                    &req.model_id,
                    vec![
                        ProviderMessage::system(fix_sys),
                        ProviderMessage::user(fix_user),
                    ],
                )
                .with_max_output_tokens(fix_out_cap)
                .with_context_window_tokens(fix_ctx)
                .with_response_schema(fix_schema)
                .with_thinking_mode(thinking_mode)
                .with_temperature(0.1);
                let fix_t0 = Instant::now();
                requests_executed += 1;
                emit_hier_phase(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    OperationState::Executing,
                    format!("7/8 Refining synthesis (correction chunk #{})", c_idx + 1),
                );
                emit_hier_stage_running(
                    self.event_tx.as_ref(),
                    &req.operation_id,
                    unit_plan.units.len() + c_idx,
                    format!("SynthCorr#{c_idx}"),
                    "synthesis correction",
                );
                match stream_chat_with_deadline(
                    &self.provider,
                    &fix_req,
                    &op_cancel,
                    eff_limits.max_request_deadline,
                    &format!("synthesis correction #{c_idx}"),
                    StreamEventCtx {
                        tx: self.event_tx.as_ref(),
                        operation_id: &req.operation_id,
                        stage_id: unit_plan.units.len() + c_idx,
                    },
                )
                .await
                {
                    Ok(fix_resp) => {
                        let fix_ms = fix_t0.elapsed().as_millis() as u64;
                        let f_in = fix_resp.usage.as_ref().and_then(|u| u.input_tokens);
                        let f_out = fix_resp.usage.as_ref().and_then(|u| u.output_tokens);
                        total_in_tokens =
                            total_in_tokens.saturating_add(f_in.unwrap_or(est_fix_in));
                        total_out_tokens = total_out_tokens.saturating_add(f_out.unwrap_or(0));
                        emit_hier_usage(
                            self.event_tx.as_ref(),
                            &req.operation_id,
                            unit_plan.units.len() + c_idx,
                            total_in_tokens,
                            total_out_tokens,
                        );
                        stage_timings.push(StageTimingRecord {
                            stage_label: format!("synth_corr#{c_idx}"),
                            unit_id: None,
                            batch_id: None,
                            input_tokens: f_in,
                            output_tokens: f_out,
                            elapsed_ms: fix_ms,
                        });
                        match parse_slot_id_correction_results(&fix_resp.text, &chunk_ids) {
                            Ok(fixes_by_id) => {
                                // Validate each corrected slot independently; keep originals on failure.
                                for m in chunk {
                                    let Some(slot) = synthesis_plan.slots.get(m.slot_index) else {
                                        continue;
                                    };
                                    let sid = slot.effective_slot_id();
                                    if let Some(new_txt) = fixes_by_id.get(&sid) {
                                        let mut cand_bullets =
                                            synth_out.implementation_bullets.clone();
                                        let before_mm = detect_cross_slot_mismatches(
                                            &synthesis_plan,
                                            &cand_bullets,
                                        )
                                        .len();
                                        if let Some(b) = cand_bullets.get_mut(slot.slot_index) {
                                            b.text = new_txt.clone();
                                        }
                                        let after_mm = detect_cross_slot_mismatches(
                                            &synthesis_plan,
                                            &cand_bullets,
                                        )
                                        .len();
                                        let mut cand_out = synth_out.clone();
                                        cand_out.implementation_bullets = cand_bullets;
                                        let title_only = cand_out
                                            .subject
                                            .split_once(':')
                                            .map(|(_, r)| r.trim().to_string())
                                            .unwrap_or_else(|| cand_out.subject.clone());
                                        cand_out.quality_warnings =
                                            compute_synthesis_quality_warnings(
                                                &cand_out.subject,
                                                &title_only,
                                                &cand_out.overview,
                                                &synthesis_plan,
                                                &cand_out.implementation_bullets,
                                                &req.convention_rules,
                                            );
                                        if after_mm < before_mm
                                            && is_strict_non_regression(
                                                &synth_out,
                                                &cand_out,
                                                &validation_pkg,
                                                &synth_catalog,
                                                resolved_scope.scope.as_deref(),
                                                &req.convention_rules,
                                                req.options.message_style,
                                            )
                                        {
                                            synth_out = cand_out;
                                            completed_corrected_slots
                                                .insert(sid.clone(), new_txt.clone());
                                            correction_applied = true;
                                        }
                                    }
                                    attempted_correction_slot_ids.insert(sid);
                                }
                            }
                            Err(err) => {
                                push_unique_warning(
                                    &mut warnings,
                                    &mut seen_warnings,
                                    format!(
                                        "bounded synthesis correction #{c_idx} invalid ({err}); keeping original bullets"
                                    ),
                                );
                                for sid in &chunk_ids {
                                    attempted_correction_slot_ids.insert(sid.clone());
                                }
                            }
                        }
                        if let Some(cp) = cp_record.as_mut() {
                            cp.execution_metadata.completed_corrected_slots =
                                completed_corrected_slots.clone();
                            cp.execution_metadata.attempted_correction_slot_ids =
                                attempted_correction_slot_ids.clone();
                        }
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        let _ = persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit_plan.units.len()),
                            CheckpointStatus::Paused,
                            true,
                            Some("CorrectionInProgress"),
                            None,
                            now,
                        );
                    }
                    Err(err) => {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen_warnings,
                            format!(
                                "bounded synthesis correction #{c_idx} failed ({}); keeping original bullets (checkpoint retained for resume)",
                                err.message
                            ),
                        );
                        // Do NOT mark attempted on transient provider failure so resume can retry.
                        if let Some(cp) = cp_record.as_mut() {
                            cp.execution_metadata.completed_corrected_slots =
                                completed_corrected_slots.clone();
                            cp.execution_metadata.attempted_correction_slot_ids =
                                attempted_correction_slot_ids.clone();
                        }
                        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
                        let _ = persist_checkpoint(
                            self.checkpoints.as_ref(),
                            &mut cp_record,
                            &completed_summaries,
                            &completed_usage,
                            &coverage,
                            total_in_tokens,
                            total_out_tokens,
                            requests_executed,
                            total_elapsed(overall_start).as_millis() as u64,
                            Some(unit_plan.units.len()),
                            CheckpointStatus::Interrupted,
                            false,
                            Some("ExecutionFailure"),
                            Some(&err.message),
                            now,
                        );
                        break;
                    }
                }
            }
        } else {
            // Prefer targeted subject-only correction when subject defects appear
            // (preserving the body byte-for-byte in ~20 output tokens instead of rewriting all slots).
            let subject_defects = synthesis_subject_defects(&synth_out.quality_warnings);
            if !subject_defects.is_empty()
                && req.convention_rules.convention
                    == crate::generation::CommitConvention::ConventionalCommits
            {
                let (subj_sys, subj_user, cc_type, cc_bang) =
                    build_subject_correction_prompt_with_scope_len(
                        &synthesis_plan,
                        &synth_out,
                        &subject_defects,
                        &req.convention_rules,
                        resolved_scope_len,
                    );
                let est_subj_in =
                    estimator.estimate_text(&subj_sys) + estimator.estimate_text(&subj_user);
                let subj_out_cap = if enforce_cumulative_caps {
                    96u64
                        .min(prelim.reserved_output_tokens)
                        .min(op_output_cap.saturating_sub(total_out_tokens))
                } else {
                    96u64.min(prelim.reserved_output_tokens)
                };
                let subj_needed_ctx = est_subj_in
                    .saturating_add(subj_out_cap)
                    .saturating_add(prelim.safety_margin_tokens);
                let snap_ok = self
                    .git
                    .compute_fingerprint(&snapshot.repo_root)
                    .is_ok_and(|f| f.as_str() == snap_fp);
                let budget_ok = snap_ok
                    && !op_cancel.is_cancelled()
                    && (!enforce_cumulative_caps
                        || (total_elapsed(overall_start) < eff_op_deadline
                            && requests_executed < eff_limits.max_requests_per_operation
                            && total_in_tokens.saturating_add(est_subj_in) <= op_input_cap))
                    && subj_needed_ctx <= synth_policy_ceiling
                    && subj_out_cap >= 32;
                if budget_ok {
                    correction_attempted = true;
                    let subj_schema = build_subject_correction_schema();
                    let subj_ctx = subj_needed_ctx
                        .div_ceil(1024)
                        .saturating_mul(1024)
                        .clamp(2_048, synth_policy_ceiling);
                    let subj_req = ProviderRequest::new(
                        &req.model_id,
                        vec![
                            ProviderMessage::system(subj_sys),
                            ProviderMessage::user(subj_user),
                        ],
                    )
                    .with_max_output_tokens(subj_out_cap)
                    .with_context_window_tokens(subj_ctx)
                    .with_response_schema(subj_schema)
                    .with_thinking_mode(thinking_mode)
                    .with_temperature(0.1);
                    let subj_t0 = Instant::now();
                    requests_executed += 1;
                    emit_hier_phase(
                        self.event_tx.as_ref(),
                        &req.operation_id,
                        OperationState::Executing,
                        "7/8 Correcting commit subject",
                    );
                    emit_hier_stage_running(
                        self.event_tx.as_ref(),
                        &req.operation_id,
                        unit_plan.units.len(),
                        "SubjectCorrection",
                        "subject correction",
                    );
                    match stream_chat_with_deadline(
                        &self.provider,
                        &subj_req,
                        &op_cancel,
                        eff_limits.max_request_deadline,
                        "subject correction",
                        StreamEventCtx {
                            tx: self.event_tx.as_ref(),
                            operation_id: &req.operation_id,
                            stage_id: unit_plan.units.len(),
                        },
                    )
                    .await
                    {
                        Ok(subj_resp) => {
                            let subj_ms = subj_t0.elapsed().as_millis() as u64;
                            let s_in = subj_resp.usage.as_ref().and_then(|u| u.input_tokens);
                            let s_out = subj_resp.usage.as_ref().and_then(|u| u.output_tokens);
                            total_in_tokens =
                                total_in_tokens.saturating_add(s_in.unwrap_or(est_subj_in));
                            total_out_tokens = total_out_tokens.saturating_add(s_out.unwrap_or(0));
                            emit_hier_usage(
                                self.event_tx.as_ref(),
                                &req.operation_id,
                                unit_plan.units.len(),
                                total_in_tokens,
                                total_out_tokens,
                            );
                            stage_timings.push(StageTimingRecord {
                                stage_label: "subject_correction".to_string(),
                                unit_id: None,
                                batch_id: None,
                                input_tokens: s_in,
                                output_tokens: s_out,
                                elapsed_ms: subj_ms,
                            });
                            match validate_subject_correction(
                                &subj_resp.text,
                                &synth_out.subject,
                                &cc_type,
                                cc_bang,
                                &synth_out.overview,
                                &synthesis_plan,
                                &synth_out.implementation_bullets,
                                &req.convention_rules,
                                &synth_out.quality_warnings,
                            ) {
                                Ok((new_subject, new_warnings)) => {
                                    let mut candidate_out = synth_out.clone();
                                    candidate_out.subject = new_subject;
                                    candidate_out.quality_warnings = new_warnings;
                                    if is_strict_non_regression(
                                        &synth_out,
                                        &candidate_out,
                                        &validation_pkg,
                                        &synth_catalog,
                                        resolved_scope.scope.as_deref(),
                                        &req.convention_rules,
                                        req.options.message_style,
                                    ) {
                                        synth_out = candidate_out;
                                        correction_applied = true;
                                    } else {
                                        push_unique_warning(
                                            &mut warnings,
                                            &mut seen_warnings,
                                            "targeted subject correction rejected (introduced validation issue or blocking warning); keeping original candidate".to_string(),
                                        );
                                    }
                                }
                                Err(reason) => {
                                    push_unique_warning(
                                        &mut warnings,
                                        &mut seen_warnings,
                                        format!(
                                            "targeted subject correction rejected ({reason}); keeping original candidate"
                                        ),
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            push_unique_warning(
                                &mut warnings,
                                &mut seen_warnings,
                                format!(
                                    "targeted subject correction failed ({}); keeping original candidate",
                                    err.message
                                ),
                            );
                        }
                    }
                } else {
                    push_unique_warning(
                        &mut warnings,
                        &mut seen_warnings,
                        "subject defects detected, but operation budget/state prevented correction retry".to_string(),
                    );
                }
            } else {
                // Bounded 1-shot final-synthesis revision ONLY when deterministic non-subject
                // defects appear (never re-running any unit-analysis requests).
                let initial_defects = synthesis_revision_defects(&synth_out.quality_warnings);
                if !initial_defects.is_empty() {
                    let (rev_sys, rev_user) = build_synthesis_revision_prompt(
                        &snapshot,
                        &synthesis_plan,
                        &synth_out,
                        &initial_defects,
                        &req.convention_rules,
                    );
                    let est_rev_in =
                        estimator.estimate_text(&rev_sys) + estimator.estimate_text(&rev_user);
                    let rev_out_cap = if enforce_cumulative_caps {
                        prelim
                            .reserved_output_tokens
                            .min(op_output_cap.saturating_sub(total_out_tokens))
                    } else {
                        prelim.reserved_output_tokens
                    };
                    let rev_needed_ctx = est_rev_in
                        .saturating_add(rev_out_cap)
                        .saturating_add(prelim.safety_margin_tokens);
                    let snap_ok = self
                        .git
                        .compute_fingerprint(&snapshot.repo_root)
                        .is_ok_and(|f| f.as_str() == snap_fp);
                    let budget_ok = snap_ok
                        && !op_cancel.is_cancelled()
                        && (!enforce_cumulative_caps
                            || (total_elapsed(overall_start) < eff_op_deadline
                                && requests_executed < eff_limits.max_requests_per_operation
                                && total_in_tokens.saturating_add(est_rev_in) <= op_input_cap))
                        && rev_needed_ctx <= synth_policy_ceiling
                        && rev_out_cap >= MIN_SYNTH_OUTPUT_TOKENS;
                    if budget_ok {
                        correction_attempted = true;
                        let rev_ctx = rev_needed_ctx
                            .div_ceil(1024)
                            .saturating_mul(1024)
                            .clamp(2_048, synth_policy_ceiling);
                        let rev_req = ProviderRequest::new(
                            &req.model_id,
                            vec![
                                ProviderMessage::system(rev_sys),
                                ProviderMessage::user(rev_user),
                            ],
                        )
                        .with_max_output_tokens(rev_out_cap)
                        .with_context_window_tokens(rev_ctx)
                        .with_response_schema(synth_schema.clone())
                        .with_thinking_mode(thinking_mode)
                        .with_temperature(0.1);
                        let rev_t0 = Instant::now();
                        requests_executed += 1;
                        emit_hier_phase(
                            self.event_tx.as_ref(),
                            &req.operation_id,
                            OperationState::Executing,
                            "7/8 Revising commit message",
                        );
                        emit_hier_stage_running(
                            self.event_tx.as_ref(),
                            &req.operation_id,
                            unit_plan.units.len(),
                            "SynthesisRevision",
                            "synthesis revision",
                        );
                        match stream_chat_with_deadline(
                            &self.provider,
                            &rev_req,
                            &op_cancel,
                            eff_limits.max_request_deadline,
                            "synthesis revision",
                            StreamEventCtx {
                                tx: self.event_tx.as_ref(),
                                operation_id: &req.operation_id,
                                stage_id: unit_plan.units.len(),
                            },
                        )
                        .await
                        {
                            Ok(rev_resp) => {
                                let rev_ms = rev_t0.elapsed().as_millis() as u64;
                                let r_in = rev_resp.usage.as_ref().and_then(|u| u.input_tokens);
                                let r_out = rev_resp.usage.as_ref().and_then(|u| u.output_tokens);
                                total_in_tokens =
                                    total_in_tokens.saturating_add(r_in.unwrap_or(est_rev_in));
                                total_out_tokens =
                                    total_out_tokens.saturating_add(r_out.unwrap_or(0));
                                emit_hier_usage(
                                    self.event_tx.as_ref(),
                                    &req.operation_id,
                                    unit_plan.units.len(),
                                    total_in_tokens,
                                    total_out_tokens,
                                );
                                stage_timings.push(StageTimingRecord {
                                    stage_label: "synthesis_revision".to_string(),
                                    unit_id: None,
                                    batch_id: None,
                                    input_tokens: r_in,
                                    output_tokens: r_out,
                                    elapsed_ms: rev_ms,
                                });
                                if let Ok(revised) = parse_and_validate_synthesis_for_plan(
                                    &rev_resp.text,
                                    &synthesis_plan,
                                    &synth_catalog,
                                    &req.convention_rules,
                                ) {
                                    let new_mismatches = detect_cross_slot_mismatches(
                                        &synthesis_plan,
                                        &revised.implementation_bullets,
                                    );
                                    let new_defects =
                                        synthesis_revision_defects(&revised.quality_warnings);
                                    // Strict non-regression: never accept a rewrite that introduces
                                    // Invalid status (e.g. duplicate_type_prefix), cross-slot mismatch,
                                    // or any new blocking warning.
                                    if new_mismatches.is_empty()
                                        && new_defects.len() < initial_defects.len()
                                        && is_strict_non_regression(
                                            &synth_out,
                                            &revised,
                                            &validation_pkg,
                                            &synth_catalog,
                                            resolved_scope.scope.as_deref(),
                                            &req.convention_rules,
                                            req.options.message_style,
                                        )
                                    {
                                        synth_out = revised;
                                        correction_applied = true;
                                    } else {
                                        push_unique_warning(
                                            &mut warnings,
                                            &mut seen_warnings,
                                            "bounded synthesis revision did not safely improve quality (or introduced a validation regression); keeping original candidate".to_string(),
                                        );
                                    }
                                } else {
                                    push_unique_warning(
                                        &mut warnings,
                                        &mut seen_warnings,
                                        "bounded synthesis revision returned invalid JSON; keeping original candidate".to_string(),
                                    );
                                }
                            }
                            Err(err) => {
                                push_unique_warning(
                                    &mut warnings,
                                    &mut seen_warnings,
                                    format!(
                                        "bounded synthesis revision failed ({}); keeping original candidate",
                                        err.message
                                    ),
                                );
                            }
                        }
                    } else {
                        push_unique_warning(
                            &mut warnings,
                            &mut seen_warnings,
                            "synthesis quality defects detected, but operation budget/state prevented revision retry".to_string(),
                        );
                    }
                }
            }
        }

        let mut body = match req.options.message_style {
            crate::generation::MessageStyle::Concise => CommitMessageBody {
                paragraphs: vec![synth_out.overview.clone()],
            },
            crate::generation::MessageStyle::Detailed => CommitMessageBody {
                paragraphs: vec![
                    synth_out.overview.clone(),
                    synth_out
                        .implementation_bullets
                        .iter()
                        .map(|b| format!("- {}", b.text))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ],
            },
        };
        if let Some(max_b) = req.convention_rules.max_body_line_chars {
            body.wrap_lines(max_b);
        }
        // Enforce deterministic application-owned scope on final synthesized subject.
        let scoped_subject = crate::generation::scope::apply_deterministic_scope(
            &synth_out.subject,
            resolved_scope.scope.as_deref(),
            &req.convention_rules,
        );
        let message = CommitMessage {
            subject: scoped_subject,
            body: Some(body),
            footers: synth_out.footers.clone(),
        };

        let (evidence_refs, mut validation) = validate_candidate_with_style(
            &message,
            &synth_out.evidence_ids,
            &synth_catalog,
            &req.convention_rules,
            &validation_pkg,
            req.options.message_style,
        );
        for qw in &synth_out.quality_warnings {
            let code = map_synthesis_warning_code(qw);
            if !validation
                .warnings
                .iter()
                .any(|w| w.message == *qw || (w.code == code && code != "synthesis_quality_note"))
            {
                validation.warnings.push(ValidationWarning {
                    code,
                    field: if code.starts_with("subject") {
                        "subject"
                    } else {
                        "body"
                    },
                    message: qw.clone(),
                });
            }
        }
        if !validation.warnings.is_empty()
            && validation.status == crate::generation::ValidationStatus::Valid
        {
            validation.status = crate::generation::ValidationStatus::ValidWithWarnings;
        }

        let provenance = if correction_applied {
            crate::generation::CandidateProvenance::LlmRevised
        } else {
            crate::generation::CandidateProvenance::LlmGenerated
        };
        let quality_approved = validation.is_quality_approved();
        let candidate = CommitMessageCandidate {
            candidate_id: format!("{}-synth-0", req.operation_id),
            message,
            evidence_references: evidence_refs,
            review_required: validation.review_required,
            validation,
            provider_model_id: req.model_id.clone(),
            stage_id: ordered_summaries.len(),
            usage: synth_usage,
            metrics: synth_metrics,
            is_duplicate_of: None,
            parent_candidate_id: None,
            revision_feedback: None,
            provenance,
            quality_approved,
            user_edited_text: None,
        };

        // Clean up checkpoint on complete success.
        if let Some(store) = &self.checkpoints {
            let _ = store.delete(&req.operation_id);
        }

        let _ = (raw_completed_unit_count, raw_summarized_files);
        tracker.synthesis_completed = true;
        tracker.sync(&mut coverage, &unit_plan, &batch_plan, &completed_summaries);
        coverage.aggregated_file_summaries = aggregated_file_summaries;
        coverage.included_in_synthesis = snapshot.manifest.entries.len();

        let total_unit_full_files = tracker
            .unit_file_state
            .values()
            .filter(|&&is_p| !is_p)
            .count();
        let total_unit_partial_files = tracker
            .unit_file_state
            .values()
            .filter(|&&is_p| is_p)
            .count();
        let total_unit_included_hunks =
            tracker.unique_full_hunks.len() + tracker.unique_partial_hunks.len();
        let total_unit_omitted_hunks = tracker.unique_omitted_hunks.len();

        let mut primary_files_total = 0usize;
        let mut primary_files_full = 0usize;
        let mut primary_files_partial = 0usize;
        let mut primary_files_omitted = 0usize;
        let mut omitted_primary_files = Vec::new();
        for e in &snapshot.manifest.entries {
            let p_str = e.path.display_lossy();
            if crate::context::renderer::path_evidence_selection_tier(&p_str) != 0 {
                continue;
            }
            primary_files_total += 1;
            match tracker.unit_primary_state.get(&p_str).copied() {
                Some(false) => primary_files_full += 1,
                Some(true) => primary_files_partial += 1,
                None => {
                    primary_files_omitted += 1;
                    if omitted_primary_files.len() < 8 {
                        omitted_primary_files.push(p_str);
                    }
                }
            }
        }
        let omission_reasons = if total_unit_omitted_hunks > 0 || primary_files_omitted > 0 {
            vec!["UnitBudgetLimit".to_string()]
        } else {
            Vec::new()
        };

        let final_gen = GenerationResult {
            operation_id: req.operation_id.clone(),
            snapshot_fingerprint: snap_fp.clone(),
            final_state: OperationState::Completed,
            candidates: vec![candidate],
            failures: Vec::new(),
            diagnostics: GenerationDiagnostics {
                operation_id: req.operation_id.clone(),
                snapshot_fingerprint: snap_fp.clone(),
                estimation_method: format!(
                    "approx_chars_ceil_div_{}",
                    crate::context::DEFAULT_CHARS_PER_TOKEN
                ),
                estimated_input_tokens: est_synth_in,
                valid_evidence_id_count: synth_catalog.len(),
                candidates_requested: 1,
                candidates_generated: 1,
                candidates_failed: 0,
                duplicate_candidates: 0,
                notes: vec![format!(
                    "hierarchical synthesis from {} validated group summaries",
                    ordered_summaries.len()
                )],
                context_coverage: Some(Box::new(crate::generation::ContextCoverageSummary {
                    total_files: snapshot.manifest.entries.len(),
                    full_files: total_unit_full_files,
                    partial_files: total_unit_partial_files,
                    omitted_files: snapshot
                        .manifest
                        .entries
                        .len()
                        .saturating_sub(total_unit_full_files + total_unit_partial_files),
                    included_hunks: total_unit_included_hunks,
                    omitted_hunks: total_unit_omitted_hunks,
                    strategy: "HierarchicalSequential".to_string(),
                    source_files_present: snapshot
                        .manifest
                        .entries
                        .iter()
                        .any(|e| crate::context::file_content_rank(&e.path) == 0),
                    omission_reasons,
                    unit_count: Some(coverage.total_units),
                    request_count: Some(requests_executed),
                    primary_files_total,
                    primary_files_full,
                    primary_files_partial,
                    primary_files_omitted,
                    omitted_primary_files,
                    planned_partitions: coverage.planned_partitions,
                    analyzed_partitions: coverage.analyzed_partitions,
                    failed_partitions: coverage.failed_partitions,
                    aggregated_file_summaries: coverage.aggregated_file_summaries,
                    batch_count: coverage.batch_count,
                    completed_batches: coverage.completed_batches,
                    failed_batches: coverage.failed_batches,
                })),
                profile_recovery: None,
            },
            human_review_required: true,
            checkpoint_retained: false,
        };

        let incomplete = !coverage.is_complete;
        HierarchicalExecutionResult {
            operation_id: req.operation_id.clone(),
            snapshot_fingerprint: snap_fp,
            final_state: OperationState::Completed,
            failure_kind: None,
            group_failure_kind: None,
            failure_message: None,
            failed_stage_partial_output: None,
            plan: dry_plan,
            group_summaries: ordered_summaries,
            synthesis_coverage_ledger: Some(ledger),
            synthesis_plan: Some(synthesis_plan),
            synthesis_output: Some(synth_out),
            coverage_report: coverage,
            final_generation: Some(final_gen),
            requests_executed,
            total_input_tokens: total_in_tokens,
            total_output_tokens: total_out_tokens,
            stage_timings,
            warnings,
            checkpoint_retained: false,
            incomplete_coverage: incomplete,
            synthesis_correction_attempted: correction_attempted,
            synthesis_correction_applied: correction_applied,
            profile_recovery: None,
            interruption_classification: None,
            remaining_input_token_budget: rem_opt(op_input_cap, total_in_tokens),
            remaining_output_token_budget: rem_opt(op_output_cap, total_out_tokens),
            reused_units_from_checkpoint,
            newly_executed_units,
            current_pressure_level: Some(cur_pressure),
            workload_approval_preview: None,
        }
    }
}

struct EarlyReturn<'a> {
    req: &'a HierarchicalAnalysisRequest,
    snap_fp: &'a str,
    state: OperationState,
    failure_kind: ExecutionFailureKind,
    group_failure_kind: Option<GroupFailureKind>,
    message: String,
    partial_output: Option<String>,
    plan: crate::hierarchical::model::HierarchicalAnalysisPlan,
    group_summaries: Vec<crate::hierarchical::model::ChangeGroupSummary>,
    ledger: Option<SynthesisCoverageLedger>,
    synthesis_plan: Option<SynthesisPlan>,
    coverage: AnalysisCoverageReport,
    requests_executed: usize,
    total_in_tokens: u64,
    total_out_tokens: u64,
    stage_timings: Vec<StageTimingRecord>,
    warnings: Vec<String>,
    checkpoint_retained: bool,
    profile_recovery: Option<crate::generation::ProfileRecoveryInfo>,
    interruption_classification: Option<InterruptionClassification>,
    remaining_in: Option<u64>,
    remaining_out: Option<u64>,
    reused_units: usize,
    newly_executed_units: usize,
    pressure: Option<ResourcePressureLevel>,
}

fn early_result(e: EarlyReturn<'_>) -> HierarchicalExecutionResult {
    HierarchicalExecutionResult {
        operation_id: e.req.operation_id.clone(),
        snapshot_fingerprint: e.snap_fp.to_string(),
        final_state: e.state,
        failure_kind: Some(e.failure_kind),
        group_failure_kind: e.group_failure_kind,
        failure_message: Some(e.message),
        failed_stage_partial_output: e.partial_output,
        plan: e.plan,
        group_summaries: e.group_summaries,
        synthesis_coverage_ledger: e.ledger,
        synthesis_plan: e.synthesis_plan,
        synthesis_output: None,
        coverage_report: e.coverage,
        final_generation: None,
        requests_executed: e.requests_executed,
        total_input_tokens: e.total_in_tokens,
        total_output_tokens: e.total_out_tokens,
        stage_timings: e.stage_timings,
        warnings: e.warnings,
        checkpoint_retained: e.checkpoint_retained,
        incomplete_coverage: true,
        synthesis_correction_attempted: false,
        synthesis_correction_applied: false,
        profile_recovery: e.profile_recovery,
        interruption_classification: e.interruption_classification,
        remaining_input_token_budget: e.remaining_in,
        remaining_output_token_budget: e.remaining_out,
        reused_units_from_checkpoint: e.reused_units,
        newly_executed_units: e.newly_executed_units,
        current_pressure_level: e.pressure,
        workload_approval_preview: None,
    }
}
