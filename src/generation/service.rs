//! Sequential, evidence-grounded candidate generation orchestrated via M5.4 supervisor.
//!
//! Never executes `git add`, `git reset`, `git commit`, or `git push`.
//! Never silently switches models, retries failed generations, or runs in parallel.

use crate::environment::SystemProbe;
use crate::generation::model::{
    CommitMessageCandidate, GenerationDiagnostics, GenerationFailure, GenerationRequest,
    GenerationResult,
};
use crate::generation::parser::parse_candidate_response;
use crate::generation::prompt::{EvidenceCatalog, PrimaryGeneratorRequestFactory};
use crate::generation::validator::validate_candidate_with_style;
use crate::git::GitBackend;
use crate::provider::AiProvider;
use crate::supervisor::{
    ExecutionControls, ExecutionFailureKind, ExecutionSupervisor, OperationEvent, OperationState,
    SupervisorError,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::SystemTime;
use tokio::sync::mpsc;

/// Hard upper bound on sequentially generated candidates per operation.
pub const MAX_CANDIDATE_COUNT: usize = 5;

/// Generate one (default) or an explicitly requested bounded number of sequential
/// commit-message candidates through the M5.4 [`ExecutionSupervisor`].
pub async fn generate_candidates<G, P, S>(
    supervisor: &ExecutionSupervisor<G, P, S>,
    repo_path: &Path,
    request: &GenerationRequest,
    controls: &ExecutionControls,
    events: Option<&mpsc::Sender<OperationEvent>>,
    now: SystemTime,
) -> GenerationResult
where
    G: GitBackend,
    P: AiProvider,
    S: SystemProbe,
{
    let requested = request.options.candidate_count;
    let empty_diag = |fp: String, notes: Vec<String>| GenerationDiagnostics {
        operation_id: request.operation_id.clone(),
        snapshot_fingerprint: fp,
        estimation_method: "none".to_string(),
        estimated_input_tokens: 0,
        valid_evidence_id_count: 0,
        candidates_requested: requested,
        candidates_generated: 0,
        candidates_failed: 1,
        duplicate_candidates: 0,
        notes,
        context_coverage: None,
        profile_recovery: None,
    };

    if requested == 0 || requested > MAX_CANDIDATE_COUNT {
        return GenerationResult {
            operation_id: request.operation_id.clone(),
            snapshot_fingerprint: String::new(),
            final_state: OperationState::Failed,
            candidates: Vec::new(),
            failures: vec![GenerationFailure {
                candidate_id: None,
                kind: ExecutionFailureKind::Failed,
                message: format!(
                    "candidate_count ({requested}) must be between 1 and {MAX_CANDIDATE_COUNT}"
                ),
                raw_partial_output: None,
                usage: None,
                metrics: None,
            }],
            diagnostics: empty_diag(String::new(), vec!["invalid candidate_count".to_string()]),
            human_review_required: true,
            checkpoint_retained: false,
        };
    }

    let factory = PrimaryGeneratorRequestFactory::new(
        request.convention_rules.clone(),
        request.options.clone(),
    );

    let mut candidates: Vec<CommitMessageCandidate> = Vec::new();
    let mut failures: Vec<GenerationFailure> = Vec::new();
    let mut seen_texts: BTreeMap<String, String> = BTreeMap::new();
    if let Some(rev) = &request.options.revision {
        let prev_norm = rev.previous_message.trim().to_string();
        if !prev_norm.is_empty() {
            seen_texts.insert(prev_norm, rev.previous_candidate_id.clone());
        }
    }
    let parent_candidate_id = request
        .options
        .revision
        .as_ref()
        .map(|r| r.previous_candidate_id.clone());
    let revision_feedback = request
        .options
        .revision
        .as_ref()
        .and_then(|r| r.user_feedback.clone());
    let mut duplicate_count = 0usize;
    let mut base_snapshot_fp = String::new();
    let mut est_method = "unknown".to_string();
    let mut est_tokens = 0u64;
    let mut valid_ev_count = 0usize;
    let mut context_coverage_summary: Option<Box<crate::generation::ContextCoverageSummary>> = None;
    let mut last_state = OperationState::Created;
    let mut any_checkpoint_retained = false;
    let mut notes = Vec::new();

    for idx in 0..requested {
        let candidate_id = format!("{}-cand-{idx}", request.operation_id);
        let op_id = if requested == 1 {
            request.operation_id.clone()
        } else {
            format!("{}-c{idx}", request.operation_id)
        };

        let mut prepared = match supervisor
            .prepare(&op_id, repo_path, controls, events, now)
            .await
        {
            Ok(p) => p,
            Err(err) => {
                let (state, kind) = if matches!(
                    err,
                    SupervisorError::Provider {
                        kind: crate::provider::ProviderErrorKind::Cancelled,
                        ..
                    }
                ) {
                    (OperationState::Cancelled, ExecutionFailureKind::Cancelled)
                } else {
                    (OperationState::Failed, ExecutionFailureKind::Failed)
                };
                last_state = state;
                failures.push(GenerationFailure {
                    candidate_id: Some(candidate_id),
                    kind,
                    message: err.to_string(),
                    raw_partial_output: None,
                    usage: None,
                    metrics: None,
                });
                break;
            }
        };

        let current_fp = prepared.snapshot.fingerprint.to_string();
        if idx == 0 {
            base_snapshot_fp = current_fp.clone();
            est_method = prepared.context_package.cost.estimation_method.clone();
            est_tokens = prepared.context_package.cost.estimated_input_tokens;
        } else if current_fp != base_snapshot_fp {
            last_state = OperationState::Invalidated;
            notes.push(
                "snapshot changed between sequential candidates; aborting remaining candidates"
                    .to_string(),
            );
            failures.push(GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: ExecutionFailureKind::Invalidated,
                message: "staged snapshot changed between candidate generations".to_string(),
                raw_partial_output: None,
                usage: None,
                metrics: None,
            });
            break;
        }

        // Refuse to generate from an empty staged diff.
        if prepared.context_package.manifest_summary.total_files == 0 {
            last_state = OperationState::Failed;
            failures.push(GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: ExecutionFailureKind::Failed,
                message: "no staged changes present to generate a commit message".to_string(),
                raw_partial_output: None,
                usage: None,
                metrics: None,
            });
            break;
        }

        let catalog = EvidenceCatalog::from_context_package(&prepared.context_package);
        valid_ev_count = catalog.len();
        if idx == 0 {
            context_coverage_summary = Some(Box::new(
                crate::generation::ContextCoverageSummary::from_context_package(
                    &prepared.context_package,
                    "SinglePass",
                ),
            ));
        }

        let exec_res = supervisor
            .execute(&mut prepared, &factory, controls, events, now)
            .await;
        last_state = exec_res.final_state;
        any_checkpoint_retained |= exec_res.checkpoint_retained;
        notes.extend(exec_res.diagnostics);

        if exec_res.final_state != OperationState::Completed {
            failures.push(GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: exec_res
                    .failure_kind
                    .unwrap_or(ExecutionFailureKind::Failed),
                message: exec_res.message.unwrap_or_else(|| {
                    format!("execution ended in state {:?}", exec_res.final_state)
                }),
                raw_partial_output: exec_res.partial_output.as_ref().map(|p| p.text.clone()),
                usage: exec_res
                    .partial_output
                    .as_ref()
                    .and_then(|p| p.usage.clone()),
                metrics: exec_res
                    .partial_output
                    .as_ref()
                    .and_then(|p| p.metrics.clone()),
            });
            // Stop sequentially on cancel, invalidation, or failure (no silent retry/model switch).
            break;
        }

        let Some(final_stage) = exec_res.completed_stages.last() else {
            last_state = OperationState::Failed;
            failures.push(GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: ExecutionFailureKind::Failed,
                message: "execution completed without any stage output".to_string(),
                raw_partial_output: None,
                usage: None,
                metrics: None,
            });
            break;
        };

        if final_stage.text.trim().is_empty()
            && let Some(thinking) = &final_stage.thinking
            && !thinking.trim().is_empty()
        {
            last_state = OperationState::Failed;
            failures.push(GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: ExecutionFailureKind::Failed,
                message: format!(
                    "model exhausted output budget in thinking mode with empty message content (thinking_chars={})",
                    thinking.len()
                ),
                raw_partial_output: None,
                usage: final_stage.usage.clone(),
                metrics: final_stage.metrics.clone(),
            });
            break;
        }

        let parse_attempt = parse_candidate_response(&final_stage.text);
        let mut winning_model_id = final_stage.model_id.clone();
        let mut winning_stage_id = final_stage.stage_id;
        let mut winning_usage = final_stage.usage.clone();
        let mut winning_metrics = final_stage.metrics.clone();
        let mut winning_raw_text = final_stage.text.clone();
        let final_parse = match parse_attempt {
            Err(
                trunc_err @ crate::generation::parser::ResponseParseError::TruncatedJson { .. },
            ) if request.options.revision.is_none()
                && !controls.operation_token().is_cancelled() =>
            {
                let init_in = final_stage
                    .usage
                    .as_ref()
                    .and_then(|u| u.input_tokens)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "none".to_string());
                let init_out = final_stage
                    .usage
                    .as_ref()
                    .and_then(|u| u.output_tokens)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "none".to_string());
                notes.push(format!(
                    "initial_attempt: provider_completed=true parse_succeeded=false input_tokens={init_in} output_tokens={init_out} error={trunc_err}"
                ));
                // Bounded single compact retry using exact same policy ceilings, model, and staged evidence.
                let mut retry_opts = request.options.clone();
                retry_opts.revision = Some(crate::generation::model::RevisionContext::new(
                    format!("{candidate_id}-truncated"),
                    "",
                    Some(
                        "Previous response was truncated before JSON finished. Return a shorter, valid JSON object with 1 concise overview sentence (<= 16 words) and at most 2 short bullets (<= 10 words each)."
                            .to_string(),
                    ),
                ));
                let retry_factory = PrimaryGeneratorRequestFactory::new(
                    request.convention_rules.clone(),
                    retry_opts,
                );
                let retry_op_id = format!("{op_id}-retry");
                notes.push(format!(
                    "single bounded compact retry triggered after truncation: {trunc_err}"
                ));
                if let Ok(mut retry_prep) = supervisor
                    .prepare(&retry_op_id, repo_path, controls, events, now)
                    .await
                    && retry_prep.snapshot.fingerprint.to_string() == current_fp
                {
                    let retry_exec = supervisor
                        .execute(&mut retry_prep, &retry_factory, controls, events, now)
                        .await;
                    if retry_exec.final_state == OperationState::Completed
                        && let Some(r_stage) = retry_exec.completed_stages.last()
                    {
                        let r_in = r_stage
                            .usage
                            .as_ref()
                            .and_then(|u| u.input_tokens)
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "none".to_string());
                        let r_out = r_stage
                            .usage
                            .as_ref()
                            .and_then(|u| u.output_tokens)
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "none".to_string());
                        match parse_candidate_response(&r_stage.text) {
                            Ok(parsed) => {
                                notes.push(format!(
                                    "compact_retry_attempt: provider_completed=true parse_succeeded=true input_tokens={r_in} output_tokens={r_out}"
                                ));
                                winning_model_id = r_stage.model_id.clone();
                                winning_stage_id = r_stage.stage_id;
                                winning_usage = r_stage.usage.clone();
                                winning_metrics = r_stage.metrics.clone();
                                winning_raw_text = r_stage.text.clone();
                                Ok(parsed)
                            }
                            Err(retry_err) => {
                                notes.push(format!(
                                    "compact_retry_attempt: provider_completed=true parse_succeeded=false input_tokens={r_in} output_tokens={r_out} error={retry_err}"
                                ));
                                winning_usage = r_stage.usage.clone();
                                winning_metrics = r_stage.metrics.clone();
                                winning_raw_text = r_stage.text.clone();
                                Err(retry_err)
                            }
                        }
                    } else {
                        let r_msg = retry_exec
                            .message
                            .unwrap_or_else(|| format!("{:?}", retry_exec.final_state));
                        notes.push(format!(
                            "compact_retry_attempt: provider_completed=false parse_succeeded=false error={r_msg}"
                        ));
                        Err(trunc_err)
                    }
                } else {
                    notes.push(
                        "compact_retry_attempt: skipped_or_snapshot_changed parse_succeeded=false"
                            .to_string(),
                    );
                    Err(trunc_err)
                }
            }
            other => other,
        };

        match final_parse {
            Ok(mut parsed) => {
                // Enforce deterministic application-owned scope (model can never override scope).
                let resolved_scope = crate::generation::scope::resolve_scope_with_feedback(
                    &prepared.context_package.manifest_summary.entries,
                    &request.convention_rules,
                    revision_feedback.as_deref(),
                );
                parsed.message.subject = crate::generation::scope::apply_deterministic_scope(
                    &parsed.message.subject,
                    resolved_scope.scope.as_deref(),
                    &request.convention_rules,
                );
                notes.push(format!(
                    "resolved_scope={}: {}",
                    resolved_scope.scope.as_deref().unwrap_or("none"),
                    resolved_scope.reason
                ));
                if let Some(max_b) = request.convention_rules.max_body_line_chars
                    && let Some(body) = parsed.message.body.as_mut()
                {
                    body.wrap_lines(max_b);
                }
                let (mut evidence_references, mut validation) = validate_candidate_with_style(
                    &parsed.message,
                    &parsed.evidence_ids,
                    &catalog,
                    &request.convention_rules,
                    &prepared.context_package,
                    request.options.message_style,
                );
                let mut winning_provenance = if request.options.revision.is_some() {
                    crate::generation::CandidateProvenance::LlmRevised
                } else {
                    crate::generation::CandidateProvenance::LlmGenerated
                };
                let mut winning_parent_id = parent_candidate_id.clone();
                let mut winning_feedback = revision_feedback.clone();

                // Single bounded internal LLM quality revision when an initial generated candidate
                // fails structural or revision-recommended quality checks. Only a strictly better
                // candidate (per `candidate_quality_rank`, never rewarding verbosity) replaces the
                // original; intermediate drafts are never exposed in the primary candidate list.
                if request.options.revision.is_none()
                    && !validation.is_quality_approved()
                    && !controls.operation_token().is_cancelled()
                {
                    let mut finding_parts: Vec<String> = validation
                        .issues
                        .iter()
                        .map(|i| format!("[{}] {}", i.code, i.message))
                        .collect();
                    finding_parts.extend(
                        validation
                            .quality_gate_blocking_warnings()
                            .iter()
                            .map(|w| format!("[{}] {}", w.code, w.message)),
                    );
                    if !finding_parts.is_empty() {
                        let auto_feedback = format!(
                            "Fix these validation findings without adding filler or inventing facts: {}",
                            finding_parts.join("; ")
                        );
                        let mut q_opts = request.options.clone();
                        q_opts.revision = Some(crate::generation::model::RevisionContext::new(
                            candidate_id.clone(),
                            parsed.message.format_plain(),
                            Some(auto_feedback.clone()),
                        ));
                        let q_factory = PrimaryGeneratorRequestFactory::new(
                            request.convention_rules.clone(),
                            q_opts,
                        );
                        let q_op_id = format!("{op_id}-qrev");
                        if let Ok(mut q_prep) = supervisor
                            .prepare(&q_op_id, repo_path, controls, events, now)
                            .await
                            && q_prep.snapshot.fingerprint.to_string() == current_fp
                        {
                            let q_exec = supervisor
                                .execute(&mut q_prep, &q_factory, controls, events, now)
                                .await;
                            if q_exec.final_state == OperationState::Completed
                                && let Some(q_stage) = q_exec.completed_stages.last()
                                && let Ok(mut q_parsed) = parse_candidate_response(&q_stage.text)
                            {
                                q_parsed.message.subject =
                                    crate::generation::scope::apply_deterministic_scope(
                                        &q_parsed.message.subject,
                                        resolved_scope.scope.as_deref(),
                                        &request.convention_rules,
                                    );
                                if let Some(max_b) = request.convention_rules.max_body_line_chars
                                    && let Some(body) = q_parsed.message.body.as_mut()
                                {
                                    body.wrap_lines(max_b);
                                }
                                let (q_refs, q_val) = validate_candidate_with_style(
                                    &q_parsed.message,
                                    &q_parsed.evidence_ids,
                                    &catalog,
                                    &request.convention_rules,
                                    &prepared.context_package,
                                    request.options.message_style,
                                );
                                if crate::generation::candidate_quality_rank(&q_val)
                                    < crate::generation::candidate_quality_rank(&validation)
                                {
                                    notes.push(format!(
                                        "internal_quality_revision: attempted=true improved=true prev_status={:?} new_status={:?}",
                                        validation.status, q_val.status
                                    ));
                                    parsed = q_parsed;
                                    evidence_references = q_refs;
                                    validation = q_val;
                                    winning_model_id = q_stage.model_id.clone();
                                    winning_stage_id = q_stage.stage_id;
                                    winning_usage = q_stage.usage.clone();
                                    winning_metrics = q_stage.metrics.clone();
                                    winning_provenance =
                                        crate::generation::CandidateProvenance::LlmRevised;
                                    winning_parent_id = Some(candidate_id.clone());
                                    winning_feedback = Some(auto_feedback);
                                } else {
                                    notes.push(
                                        "internal_quality_revision: attempted=true improved=false (preserved original)"
                                            .to_string(),
                                    );
                                }
                            } else {
                                notes.push(
                                    "internal_quality_revision: attempted=true failed=true (preserved original)"
                                        .to_string(),
                                );
                            }
                        } else {
                            notes.push(
                                "internal_quality_revision: skipped_or_snapshot_changed (preserved original)"
                                    .to_string(),
                            );
                        }
                    }
                }

                let normalized_plain = parsed.message.format_plain().trim().to_string();
                let is_duplicate_of = seen_texts.get(&normalized_plain).cloned();
                if is_duplicate_of.is_some() {
                    duplicate_count += 1;
                } else {
                    seen_texts.insert(normalized_plain, candidate_id.clone());
                }

                let quality_approved = validation.is_quality_approved();
                candidates.push(CommitMessageCandidate {
                    candidate_id,
                    message: parsed.message,
                    evidence_references,
                    review_required: validation.review_required,
                    validation,
                    provider_model_id: winning_model_id,
                    stage_id: winning_stage_id,
                    usage: winning_usage,
                    metrics: winning_metrics,
                    is_duplicate_of,
                    parent_candidate_id: winning_parent_id,
                    revision_feedback: winning_feedback,
                    provenance: winning_provenance,
                    quality_approved,
                    user_edited_text: None,
                });
            }
            Err(parse_err) => {
                failures.push(GenerationFailure {
                    candidate_id: Some(candidate_id),
                    kind: ExecutionFailureKind::Failed,
                    message: parse_err.to_string(),
                    raw_partial_output: Some(winning_raw_text),
                    usage: winning_usage,
                    metrics: winning_metrics,
                });
                if candidates.is_empty() && idx + 1 == requested {
                    last_state = OperationState::Failed;
                }
            }
        }
    }

    let diagnostics = GenerationDiagnostics {
        operation_id: request.operation_id.clone(),
        snapshot_fingerprint: base_snapshot_fp.clone(),
        estimation_method: est_method,
        estimated_input_tokens: est_tokens,
        valid_evidence_id_count: valid_ev_count,
        candidates_requested: requested,
        candidates_generated: candidates.len(),
        candidates_failed: failures.len(),
        duplicate_candidates: duplicate_count,
        notes,
        context_coverage: context_coverage_summary,
        profile_recovery: None,
    };

    GenerationResult {
        operation_id: request.operation_id.clone(),
        snapshot_fingerprint: base_snapshot_fp,
        final_state: last_state,
        candidates,
        failures,
        diagnostics,
        human_review_required: true,
        checkpoint_retained: any_checkpoint_retained,
    }
}

/// Resume a saved checkpoint through the existing M5.4 [`ExecutionSupervisor`] and
/// parse/validate the resulting candidate strictly against the verified staged snapshot.
///
/// Never silently substitutes models, weakens policy, or reuses stale evidence.
pub async fn resume_candidate_generation<G, P, S>(
    supervisor: &ExecutionSupervisor<G, P, S>,
    repo_path: &Path,
    operation_id: &str,
    request: &GenerationRequest,
    controls: &ExecutionControls,
    events: Option<&mpsc::Sender<OperationEvent>>,
    now: SystemTime,
) -> GenerationResult
where
    G: GitBackend,
    P: AiProvider,
    S: SystemProbe,
{
    let fail_result = |state: OperationState,
                       kind: ExecutionFailureKind,
                       msg: String,
                       fp: String,
                       retained: bool| GenerationResult {
        operation_id: operation_id.to_string(),
        snapshot_fingerprint: fp.clone(),
        final_state: state,
        candidates: Vec::new(),
        failures: vec![GenerationFailure {
            candidate_id: Some(format!("{operation_id}-cand-0")),
            kind,
            message: msg,
            raw_partial_output: None,
            usage: None,
            metrics: None,
        }],
        diagnostics: GenerationDiagnostics {
            operation_id: operation_id.to_string(),
            snapshot_fingerprint: fp,
            estimation_method: "none".to_string(),
            estimated_input_tokens: 0,
            valid_evidence_id_count: 0,
            candidates_requested: 1,
            candidates_generated: 0,
            candidates_failed: 1,
            duplicate_candidates: 0,
            notes: vec!["resumed via checkpoint supervisor".to_string()],
            context_coverage: None,
            profile_recovery: None,
        },
        human_review_required: true,
        checkpoint_retained: retained,
    };

    let expected_fp = supervisor
        .checkpoint_store()
        .and_then(|s| s.load(operation_id).ok())
        .map(|rec| rec.snapshot_fingerprint)
        .unwrap_or_default();

    let factory = PrimaryGeneratorRequestFactory::new(
        request.convention_rules.clone(),
        request.options.clone(),
    );

    let exec_res = match supervisor
        .resume_from_checkpoint(operation_id, repo_path, &factory, controls, events, now)
        .await
    {
        Ok(res) => res,
        Err(err) => {
            let (state, kind, retained) = match &err {
                SupervisorError::RepositoryMismatch => (
                    OperationState::Invalidated,
                    ExecutionFailureKind::Invalidated,
                    true,
                ),
                SupervisorError::SnapshotMismatch { .. } => (
                    OperationState::Invalidated,
                    ExecutionFailureKind::Invalidated,
                    true,
                ),
                SupervisorError::CheckpointInvalidated(_) => (
                    OperationState::Invalidated,
                    ExecutionFailureKind::Invalidated,
                    true,
                ),
                SupervisorError::UnsupportedSchemaVersion { .. }
                | SupervisorError::CheckpointChecksumMismatch { .. }
                | SupervisorError::Checkpoint(_)
                | SupervisorError::CheckpointExpired(_) => (
                    OperationState::Failed,
                    ExecutionFailureKind::CheckpointError,
                    true,
                ),
                _ => (OperationState::Failed, ExecutionFailureKind::Failed, true),
            };
            return fail_result(state, kind, err.to_string(), expected_fp, retained);
        }
    };

    if exec_res.final_state != OperationState::Completed {
        return GenerationResult {
            operation_id: exec_res.operation_id,
            snapshot_fingerprint: expected_fp.clone(),
            final_state: exec_res.final_state,
            candidates: Vec::new(),
            failures: vec![GenerationFailure {
                candidate_id: Some(format!("{operation_id}-cand-0")),
                kind: exec_res
                    .failure_kind
                    .unwrap_or(ExecutionFailureKind::Failed),
                message: exec_res.message.unwrap_or_else(|| {
                    format!(
                        "resumed execution ended in state {:?}",
                        exec_res.final_state
                    )
                }),
                raw_partial_output: exec_res.partial_output.as_ref().map(|p| p.text.clone()),
                usage: exec_res
                    .partial_output
                    .as_ref()
                    .and_then(|p| p.usage.clone()),
                metrics: exec_res
                    .partial_output
                    .as_ref()
                    .and_then(|p| p.metrics.clone()),
            }],
            diagnostics: GenerationDiagnostics {
                operation_id: operation_id.to_string(),
                snapshot_fingerprint: expected_fp,
                estimation_method: "none".to_string(),
                estimated_input_tokens: 0,
                valid_evidence_id_count: 0,
                candidates_requested: 1,
                candidates_generated: 0,
                candidates_failed: 1,
                duplicate_candidates: 0,
                notes: exec_res.diagnostics,
                context_coverage: None,
                profile_recovery: None,
            },
            human_review_required: true,
            checkpoint_retained: exec_res.checkpoint_retained,
        };
    }

    let Some(final_stage) = exec_res.completed_stages.last() else {
        return fail_result(
            OperationState::Failed,
            ExecutionFailureKind::Failed,
            "resumed execution completed without any stage output".to_string(),
            expected_fp,
            exec_res.checkpoint_retained,
        );
    };

    // Reconstruct the evidence catalogue strictly matching the checkpoint's snapshot fingerprint.
    let context_package = match supervisor
        .compile_context_for_snapshot(repo_path, &expected_fp, controls, now)
        .await
    {
        Ok(pkg) => pkg,
        Err(err) => {
            return fail_result(
                OperationState::Invalidated,
                ExecutionFailureKind::Invalidated,
                format!("snapshot changed before candidate validation: {err}"),
                expected_fp,
                exec_res.checkpoint_retained,
            );
        }
    };
    let catalog = EvidenceCatalog::from_context_package(&context_package);
    let candidate_id = format!("{operation_id}-cand-0");

    match parse_candidate_response(&final_stage.text) {
        Ok(mut parsed) => {
            let rev_fb = request
                .options
                .revision
                .as_ref()
                .and_then(|r| r.user_feedback.as_deref());
            let resolved_scope = crate::generation::scope::resolve_scope_with_feedback(
                &context_package.manifest_summary.entries,
                &request.convention_rules,
                rev_fb,
            );
            parsed.message.subject = crate::generation::scope::apply_deterministic_scope(
                &parsed.message.subject,
                resolved_scope.scope.as_deref(),
                &request.convention_rules,
            );
            if let Some(max_b) = request.convention_rules.max_body_line_chars
                && let Some(body) = parsed.message.body.as_mut()
            {
                body.wrap_lines(max_b);
            }
            let (evidence_references, validation) = validate_candidate_with_style(
                &parsed.message,
                &parsed.evidence_ids,
                &catalog,
                &request.convention_rules,
                &context_package,
                request.options.message_style,
            );
            let provenance = if request.options.revision.is_some() {
                crate::generation::CandidateProvenance::LlmRevised
            } else {
                crate::generation::CandidateProvenance::LlmGenerated
            };
            let quality_approved = validation.is_quality_approved();
            let candidate = CommitMessageCandidate {
                candidate_id,
                message: parsed.message,
                evidence_references,
                review_required: validation.review_required,
                validation,
                provider_model_id: final_stage.model_id.clone(),
                stage_id: final_stage.stage_id,
                usage: final_stage.usage.clone(),
                metrics: final_stage.metrics.clone(),
                is_duplicate_of: None,
                parent_candidate_id: request
                    .options
                    .revision
                    .as_ref()
                    .map(|r| r.previous_candidate_id.clone()),
                revision_feedback: request
                    .options
                    .revision
                    .as_ref()
                    .and_then(|r| r.user_feedback.clone()),
                provenance,
                quality_approved,
                user_edited_text: None,
            };
            GenerationResult {
                operation_id: exec_res.operation_id,
                snapshot_fingerprint: expected_fp.clone(),
                final_state: OperationState::Completed,
                candidates: vec![candidate],
                failures: Vec::new(),
                diagnostics: GenerationDiagnostics {
                    operation_id: operation_id.to_string(),
                    snapshot_fingerprint: expected_fp,
                    estimation_method: context_package.cost.estimation_method.clone(),
                    estimated_input_tokens: context_package.cost.estimated_input_tokens,
                    valid_evidence_id_count: catalog.len(),
                    candidates_requested: 1,
                    candidates_generated: 1,
                    candidates_failed: 0,
                    duplicate_candidates: 0,
                    notes: exec_res.diagnostics,
                    context_coverage: Some(Box::new(
                        crate::generation::ContextCoverageSummary::from_context_package(
                            &context_package,
                            "SinglePass",
                        ),
                    )),
                    profile_recovery: None,
                },
                human_review_required: true,
                checkpoint_retained: exec_res.checkpoint_retained,
            }
        }
        Err(parse_err) => GenerationResult {
            operation_id: exec_res.operation_id,
            snapshot_fingerprint: expected_fp.clone(),
            final_state: OperationState::Failed,
            candidates: Vec::new(),
            failures: vec![GenerationFailure {
                candidate_id: Some(candidate_id),
                kind: ExecutionFailureKind::Failed,
                message: parse_err.to_string(),
                raw_partial_output: Some(final_stage.text.clone()),
                usage: final_stage.usage.clone(),
                metrics: final_stage.metrics.clone(),
            }],
            diagnostics: GenerationDiagnostics {
                operation_id: operation_id.to_string(),
                snapshot_fingerprint: expected_fp,
                estimation_method: context_package.cost.estimation_method.clone(),
                estimated_input_tokens: context_package.cost.estimated_input_tokens,
                valid_evidence_id_count: catalog.len(),
                candidates_requested: 1,
                candidates_generated: 0,
                candidates_failed: 1,
                duplicate_candidates: 0,
                notes: exec_res.diagnostics,
                context_coverage: Some(Box::new(
                    crate::generation::ContextCoverageSummary::from_context_package(
                        &context_package,
                        "SinglePass",
                    ),
                )),
                profile_recovery: None,
            },
            human_review_required: true,
            checkpoint_retained: exec_res.checkpoint_retained,
        },
    }
}
