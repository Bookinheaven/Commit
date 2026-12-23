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
    let mut duplicate_count = 0usize;
    let mut base_snapshot_fp = String::new();
    let mut est_method = "unknown".to_string();
    let mut est_tokens = 0u64;
    let mut valid_ev_count = 0usize;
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
                last_state = OperationState::Failed;
                failures.push(GenerationFailure {
                    candidate_id: Some(candidate_id),
                    kind: ExecutionFailureKind::Failed,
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

        match parse_candidate_response(&final_stage.text) {
            Ok(mut parsed) => {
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
                    &prepared.context_package,
                    request.options.message_style,
                );
                let normalized_plain = parsed.message.format_plain().trim().to_string();
                let is_duplicate_of = seen_texts.get(&normalized_plain).cloned();
                if is_duplicate_of.is_some() {
                    duplicate_count += 1;
                } else {
                    seen_texts.insert(normalized_plain, candidate_id.clone());
                }

                candidates.push(CommitMessageCandidate {
                    candidate_id,
                    message: parsed.message,
                    evidence_references,
                    review_required: validation.review_required,
                    validation,
                    provider_model_id: final_stage.model_id.clone(),
                    stage_id: final_stage.stage_id,
                    usage: final_stage.usage.clone(),
                    metrics: final_stage.metrics.clone(),
                    is_duplicate_of,
                });
            }
            Err(parse_err) => {
                failures.push(GenerationFailure {
                    candidate_id: Some(candidate_id),
                    kind: ExecutionFailureKind::Failed,
                    message: parse_err.to_string(),
                    raw_partial_output: Some(final_stage.text.clone()),
                    usage: final_stage.usage.clone(),
                    metrics: final_stage.metrics.clone(),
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
        snapshot_fingerprint: fp,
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
            snapshot_fingerprint: String::new(),
            estimation_method: "none".to_string(),
            estimated_input_tokens: 0,
            valid_evidence_id_count: 0,
            candidates_requested: 1,
            candidates_generated: 0,
            candidates_failed: 1,
            duplicate_candidates: 0,
            notes: vec!["resumed via checkpoint supervisor".to_string()],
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
            snapshot_fingerprint: expected_fp,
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
                snapshot_fingerprint: String::new(),
                estimation_method: "none".to_string(),
                estimated_input_tokens: 0,
                valid_evidence_id_count: 0,
                candidates_requested: 1,
                candidates_generated: 0,
                candidates_failed: 1,
                duplicate_candidates: 0,
                notes: exec_res.diagnostics,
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
                    estimation_method: context_package.cost.estimation_method,
                    estimated_input_tokens: context_package.cost.estimated_input_tokens,
                    valid_evidence_id_count: catalog.len(),
                    candidates_requested: 1,
                    candidates_generated: 1,
                    candidates_failed: 0,
                    duplicate_candidates: 0,
                    notes: exec_res.diagnostics,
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
                estimation_method: context_package.cost.estimation_method,
                estimated_input_tokens: context_package.cost.estimated_input_tokens,
                valid_evidence_id_count: catalog.len(),
                candidates_requested: 1,
                candidates_generated: 0,
                candidates_failed: 1,
                duplicate_candidates: 0,
                notes: exec_res.diagnostics,
            },
            human_review_required: true,
            checkpoint_retained: exec_res.checkpoint_retained,
        },
    }
}
