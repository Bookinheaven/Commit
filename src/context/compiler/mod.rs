//! Deterministic, budget-aware context compiler facade.
//!
//! Coordinates staged evidence selection across four cohesive submodules:
//! - [`manifest`] — compact per-file manifest summaries and manifest budget compaction.
//! - [`candidates`] — changed symbols, imports, relationships, and heuristic groups.
//! - [`hunk_selection`] — hunk meaningfulness scoring, ranking, and partial-hunk construction.
//! - [`budget_trim`] — cost accounting, omission decisions, size estimates, and iterative trimming.
//!
//! Preserves exact evidence IDs and deterministic selection order.

mod budget_trim;
mod candidates;
mod hunk_selection;
mod manifest;

use budget_trim::{
    approx_tokens_for_bytes_len, empty_cost, estimate_file_header_bytes, estimate_hunk_bytes,
    estimate_hunk_tokens, finalized_cost, push_decision, recompute_stats_and_manifest_flags,
    trim_lowest_priority_item,
};
use candidates::{
    HunkCandidate, ImportCandidate, NonHunkCandidate, RelationshipCandidate, build_selected_groups,
    collect_changed_symbols, collect_imports, collect_relationships, interleave_symbols_by_file,
    is_public_api_signature, reason_ord, side_ord,
};
use hunk_selection::{
    build_complete_selected_hunk, build_partial_hunk, hunk_meaningfulness_score,
    rank_hunk_candidates_for_coverage,
};
use manifest::{apply_manifest_summary_budget, build_manifest_summary};

use crate::analysis::{
    EvidenceCategory, FileStructuralAnalysis, Language, ParserStatus, RelationshipReason,
    StructuralAnalysis,
};
use crate::context::budget::{PreliminaryBudget, TokenEstimator};
use crate::context::model::{
    ContextDiagnostic, ContextPackage, ContextStats, DecisionOutcome, DiagnosticSeverity,
    EvidenceDecision, EvidencePriority, EvidenceUnitKind, ExclusionReason, SelectedFileContext,
    SelectedRelationship, SnapshotIdentity,
};
use crate::context::renderer::{file_content_rank, render_context_package};
use crate::diff::{ParsedFileDiff, ParsedStagedDiff};
use crate::git::{FileStatus, RepoPath, RepositorySnapshot, StagedObjectType};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// Errors returned when context compilation cannot safely proceed.
#[derive(Debug, Error)]
pub enum ContextCompileError {
    #[error(
        "snapshot fingerprint mismatch: snapshot={snapshot}, parsed_diff={parsed_diff}, analysis={analysis}"
    )]
    SnapshotMismatch {
        snapshot: String,
        parsed_diff: String,
        analysis: String,
    },

    #[error("insufficient preliminary context budget: {reason}")]
    InsufficientBudget {
        reason: String,
        available_input_tokens: u64,
        max_serialized_bytes: usize,
        omitted_units: usize,
    },
}

/// Compile a structured, deterministic [`ContextPackage`] under `budget`.
pub fn compile_context(
    snapshot: &RepositorySnapshot,
    parsed_diff: &ParsedStagedDiff,
    analysis: &StructuralAnalysis,
    budget: &PreliminaryBudget,
    estimator: &dyn TokenEstimator,
) -> Result<ContextPackage, ContextCompileError> {
    // 1. Enforce snapshot fingerprint consistency across all inputs.
    if snapshot.fingerprint != parsed_diff.snapshot_fingerprint
        || snapshot.fingerprint != analysis.snapshot_fingerprint
    {
        return Err(ContextCompileError::SnapshotMismatch {
            snapshot: snapshot.fingerprint.to_string(),
            parsed_diff: parsed_diff.snapshot_fingerprint.to_string(),
            analysis: analysis.snapshot_fingerprint.to_string(),
        });
    }

    // 2. Reject zero or negative available budgets immediately (never fabricate capacity).
    let raw_available = budget.raw_available_input_tokens();
    let available_tokens = budget.available_input_tokens();
    if raw_available <= 0 || budget.max_serialized_bytes == 0 {
        return Err(ContextCompileError::InsufficientBudget {
            reason: format!(
                "reservations leave no usable budget (raw_available_tokens={raw_available}, max_serialized_bytes={})",
                budget.max_serialized_bytes
            ),
            available_input_tokens: available_tokens,
            max_serialized_bytes: budget.max_serialized_bytes,
            omitted_units: parsed_diff.total_hunks,
        });
    }

    let fp = snapshot.fingerprint.clone();
    let mut diagnostics: Vec<ContextDiagnostic> = Vec::new();
    let mut decisions: Vec<EvidenceDecision> = Vec::new();
    let mut stats = ContextStats::default();

    // 3. Index upstream data deterministically by canonical RepoPath (raw bytes).
    let file_diffs: BTreeMap<&RepoPath, &ParsedFileDiff> = parsed_diff
        .files
        .iter()
        .map(|f| (&f.change.path, f))
        .collect();
    let file_analyses: BTreeMap<&RepoPath, &FileStructuralAnalysis> =
        analysis.files.iter().map(|a| (&a.file_path, a)).collect();

    // Ensure every manifest entry is represented even if missing from parsed_diff.
    let mut all_paths: BTreeSet<&RepoPath> = BTreeSet::new();
    for entry in &snapshot.manifest.entries {
        all_paths.insert(&entry.path);
    }
    for path in file_diffs.keys() {
        all_paths.insert(*path);
    }
    for path in file_analyses.keys() {
        all_paths.insert(*path);
    }

    let mut manifest_summary = build_manifest_summary(
        snapshot,
        &all_paths,
        &file_diffs,
        &file_analyses,
        &mut diagnostics,
    );
    stats.total_manifest_files = manifest_summary.total_files;

    // Bound manifest structural digests so they never starve direct diff evidence
    // (especially under Elevated/High/Critical pressure or 50+ file commits).
    // Minimal file inventory (status, path, type, language, line stats) is ALWAYS kept.
    apply_manifest_summary_budget(
        &mut manifest_summary,
        available_tokens,
        budget.max_serialized_bytes,
    );

    // 4. Handle genuinely empty staged diffs explicitly.
    if all_paths.is_empty() {
        diagnostics.push(ContextDiagnostic {
            severity: DiagnosticSeverity::Info,
            code: "empty_staged_diff",
            file_path: None,
            message: "no staged changes present in snapshot".to_string(),
        });

        let mut pkg = ContextPackage {
            snapshot_identity: SnapshotIdentity {
                repo_root: snapshot.repo_root.clone(),
                head_state: snapshot.head_state.clone(),
                fingerprint: fp,
            },
            manifest_summary,
            selected_files: Vec::new(),
            selected_groups: Vec::new(),
            evidence_decisions: Vec::new(),
            budget: *budget,
            cost: empty_cost(budget, estimator),
            stats,
            diagnostics,
        };
        let rendered = render_context_package(&pkg, estimator);
        if rendered.byte_len > budget.max_serialized_bytes
            || rendered.estimated_tokens > available_tokens
        {
            return Err(ContextCompileError::InsufficientBudget {
                reason: format!(
                    "empty snapshot envelope exceeds budget (bytes={}/{}, est_tokens={}/{})",
                    rendered.byte_len,
                    budget.max_serialized_bytes,
                    rendered.estimated_tokens,
                    available_tokens
                ),
                available_input_tokens: available_tokens,
                max_serialized_bytes: budget.max_serialized_bytes,
                omitted_units: 0,
            });
        }
        pkg.cost = finalized_cost(&rendered, budget);
        return Ok(pkg);
    }

    // 5. Collect and deduplicate all candidate evidence units deterministically.
    // Mirror renderer's compaction rule: when >= 6 regular files are deleted, keep deleted
    // regular files as ManifestSummary only so they never crowd out source changes or
    // appear as unrendered DirectDiff IDs in EvidenceCatalog / coverage stats.
    let deleted_regular_count = snapshot
        .manifest
        .entries
        .iter()
        .filter(|e| {
            e.status == FileStatus::Deleted && e.object_type == StagedObjectType::RegularFile
        })
        .count();
    let skip_deleted_bodies = deleted_regular_count >= 6;

    let mut file_contexts: BTreeMap<RepoPath, SelectedFileContext> = BTreeMap::new();
    let mut direct_non_hunk_candidates: Vec<NonHunkCandidate> = Vec::new();
    let mut hunk_candidates: Vec<HunkCandidate> = Vec::new();

    for path in &all_paths {
        if let Some(fd) = file_diffs.get(path) {
            if skip_deleted_bodies
                && fd.change.status == FileStatus::Deleted
                && fd.change.object_type == StagedObjectType::RegularFile
            {
                diagnostics.push(ContextDiagnostic {
                    severity: DiagnosticSeverity::Info,
                    code: "deleted_body_compacted_to_manifest",
                    file_path: Some((*path).clone()),
                    message: "deleted regular file compacted to ManifestSummary (>= 6 deletions); raw '-' body omitted to preserve budget for active changes".to_string(),
                });
                continue;
            }
            let fa = file_analyses.get(path).copied();
            let lang = fa.map(|a| a.language).unwrap_or(Language::Unsupported);
            let parser_status = fa
                .map(|a| a.parser_status)
                .unwrap_or(ParserStatus::UnsupportedLanguage);

            if fd.change.object_type == StagedObjectType::BinaryFile {
                diagnostics.push(ContextDiagnostic {
                    severity: DiagnosticSeverity::Info,
                    code: "binary_file_metadata_only",
                    file_path: Some((*path).clone()),
                    message: "binary file preserved as metadata only; bytes are not treated as source text".to_string(),
                });
            } else if lang == Language::Unsupported
                && fd.change.object_type == StagedObjectType::RegularFile
            {
                diagnostics.push(ContextDiagnostic {
                    severity: DiagnosticSeverity::Info,
                    code: "unsupported_language_diff_only",
                    file_path: Some((*path).clone()),
                    message:
                        "unsupported language; direct diff hunks retained without AST enrichment"
                            .to_string(),
                });
            }

            if let Some(a) = fa {
                for d in &a.diagnostics {
                    diagnostics.push(ContextDiagnostic {
                        severity: DiagnosticSeverity::Warning,
                        code: "ast_parse_diagnostic",
                        file_path: Some(d.file_path.clone()),
                        message: d.message.clone(),
                    });
                }
            }

            let ctx = SelectedFileContext {
                file_path: (*path).clone(),
                old_path: fd.change.old_path.clone(),
                status: fd.change.status,
                object_type: fd.change.object_type,
                language: lang,
                parser_status,
                evidence_kind: fd.provenance.evidence_kind,
                old_blob_oid: fd.change.old_oid.clone(),
                new_blob_oid: fd.change.new_oid.clone(),
                additions: fd.change.additions,
                deletions: fd.change.deletions,
                total_hunks_in_file: fd.hunks.len(),
                hunks: Vec::new(),
                symbols: Vec::new(),
                imports: Vec::new(),
                has_non_utf8_path: std::str::from_utf8(path.as_bytes()).is_err(),
                selection_reason: String::new(),
            };
            file_contexts.insert((*path).clone(), ctx);

            if fd.hunks.is_empty() {
                let est_bytes = estimate_file_header_bytes(
                    fd.change.status,
                    path,
                    fd.change.old_path.as_ref(),
                    fd.provenance.evidence_kind,
                    lang,
                    0,
                );
                let est_tokens = approx_tokens_for_bytes_len(est_bytes, estimator);
                direct_non_hunk_candidates.push(NonHunkCandidate {
                    file_path: (*path).clone(),
                    evidence_kind: fd.provenance.evidence_kind,
                    est_bytes,
                    est_tokens,
                });
            } else {
                // Promote the file's most informative hunk (preferring substantive non-comment
                // additions and removals over single deletions or comment-only hunks) so a
                // file's primary hunk carries real implementation changes.
                let is_doc = file_content_rank(path) == 1;
                let primary_hunk_idx = fd
                    .hunks
                    .iter()
                    .enumerate()
                    .max_by(|(ia, ha), (ib, hb)| {
                        hunk_meaningfulness_score(ha, is_doc)
                            .cmp(&hunk_meaningfulness_score(hb, is_doc))
                            .then_with(|| ib.cmp(ia))
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                for (hunk_idx, hunk) in fd.hunks.iter().enumerate() {
                    let priority = if hunk_idx == primary_hunk_idx {
                        EvidencePriority::DirectStagedPrimary
                    } else {
                        EvidencePriority::DirectStagedAdditional
                    };
                    let est_bytes = estimate_hunk_bytes(hunk_idx, hunk);
                    let est_tokens = estimate_hunk_tokens(hunk_idx, hunk, estimator);
                    hunk_candidates.push(HunkCandidate {
                        file_path: (*path).clone(),
                        hunk_index: hunk_idx,
                        priority,
                        hunk,
                        est_bytes,
                        est_tokens,
                    });
                }
            }
        }
    }

    stats.total_hunks = hunk_candidates.len();

    // Rank direct hunks for coverage & diversity (never dominated by lexicographic path order):
    // - Primary hunks before additional hunks.
    // - Within each content tier (0=source/config/migrations, 1=docs, 2=lockfiles),
    //   interleave round-robin across directories ordered by explainable impact signals
    //   (deletions/renames, config/migration, public API change, test/impl pair,
    //   changed symbol count, change magnitude, path tie-breaker).
    let paired_test_files: BTreeSet<RepoPath> = analysis
        .all_relationships
        .iter()
        .filter(|r| r.reason == RelationshipReason::TestImplementationPair)
        .flat_map(|r| [r.file_a.clone(), r.file_b.clone()])
        .collect();
    let changed_sym_counts: BTreeMap<RepoPath, (usize, bool)> = {
        let mut map: BTreeMap<RepoPath, (usize, bool)> = BTreeMap::new();
        for f in &analysis.files {
            let mut seen = BTreeSet::new();
            let mut is_pub = false;
            for assoc in &f.hunk_associations {
                seen.insert((
                    side_ord(assoc.side),
                    assoc.symbol_name.as_str(),
                    assoc.symbol_range.start_line,
                ));
                if let Some(sym) = f.symbols.iter().find(|s| {
                    s.side == assoc.side
                        && s.name == assoc.symbol_name
                        && s.range.start_line == assoc.symbol_range.start_line
                }) && is_public_api_signature(&sym.signature)
                {
                    is_pub = true;
                }
            }
            map.insert(f.file_path.clone(), (seen.len(), is_pub));
        }
        map
    };

    rank_hunk_candidates_for_coverage(
        &mut hunk_candidates,
        &file_diffs,
        &paired_test_files,
        &changed_sym_counts,
    );
    direct_non_hunk_candidates.sort_by(|a, b| a.file_path.cmp(&b.file_path));

    // Deduplicate changed symbols (only those associated with hunks).
    let (mut symbol_candidates, dup_symbols) =
        collect_changed_symbols(&fp, &file_analyses, &mut decisions, estimator);
    stats.total_changed_symbols = symbol_candidates.len();
    stats.duplicate_units_eliminated += dup_symbols;

    // Deduplicate import declarations.
    let (import_candidates, dup_imports) =
        collect_imports(&fp, &file_analyses, &mut decisions, estimator);
    stats.total_imports = import_candidates.len();
    stats.duplicate_units_eliminated += dup_imports;

    // Deduplicate heuristic cross-file relationships.
    let (rel_candidates, dup_rels) =
        collect_relationships(&fp, analysis, &mut decisions, estimator);
    stats.total_relationships = rel_candidates.len();
    stats.duplicate_units_eliminated += dup_rels;
    stats.total_groups = analysis.groups.len();

    // 6. Initialize package with base envelope and verify base budget fits.
    let mut package = ContextPackage {
        snapshot_identity: SnapshotIdentity {
            repo_root: snapshot.repo_root.clone(),
            head_state: snapshot.head_state.clone(),
            fingerprint: fp.clone(),
        },
        manifest_summary,
        selected_files: Vec::new(),
        selected_groups: Vec::new(),
        evidence_decisions: Vec::new(),
        budget: *budget,
        cost: empty_cost(budget, estimator),
        stats: stats.clone(),
        diagnostics,
    };

    let base_rendered = render_context_package(&package, estimator);
    // Reserve modest headroom for the coverage summary numbers changing from 0 to multi-digit.
    let summary_headroom_bytes = 64usize;
    let summary_headroom_tokens = 16u64;

    if base_rendered.byte_len > budget.max_serialized_bytes
        || base_rendered.estimated_tokens > available_tokens
    {
        return Err(ContextCompileError::InsufficientBudget {
            reason: format!(
                "base snapshot manifest envelope exceeds budget (bytes={}/{}, est_tokens={}/{})",
                base_rendered.byte_len,
                budget.max_serialized_bytes,
                base_rendered.estimated_tokens,
                available_tokens
            ),
            available_input_tokens: available_tokens,
            max_serialized_bytes: budget.max_serialized_bytes,
            omitted_units: hunk_candidates.len()
                + symbol_candidates.len()
                + import_candidates.len()
                + rel_candidates.len(),
        });
    }

    let mut used_bytes = base_rendered.byte_len;
    let mut used_tokens = base_rendered.estimated_tokens;
    let mut selected_file_set: BTreeSet<RepoPath> = BTreeSet::new();
    let mut selected_unit_count = 0usize;
    let mut selected_hunk_keys: BTreeSet<(RepoPath, usize)> = BTreeSet::new();
    let mut non_hunk_direct_selected = 0usize;

    // 7. Priority 1a & 1b: Select direct staged evidence (non-hunk metadata + diff hunks).
    let mut file_header_charged: BTreeSet<RepoPath> = BTreeSet::new();

    for cand in &direct_non_hunk_candidates {
        if let Some(max_files) = budget.max_selected_files
            && !selected_file_set.contains(&cand.file_path)
            && selected_file_set.len() >= max_files
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::FileDirectMetadata,
                EvidenceCategory::DirectDiff,
                EvidencePriority::DirectStagedPrimary,
                Some(cand.file_path.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxSelectedFilesLimit),
                cand.est_tokens,
                cand.est_bytes,
                "omitted due to max_selected_files limit".to_string(),
            );
            continue;
        }
        if let Some(max_units) = budget.max_evidence_units
            && selected_unit_count >= max_units
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::FileDirectMetadata,
                EvidenceCategory::DirectDiff,
                EvidencePriority::DirectStagedPrimary,
                Some(cand.file_path.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxEvidenceUnitsLimit),
                cand.est_tokens,
                cand.est_bytes,
                "omitted due to max_evidence_units limit".to_string(),
            );
            continue;
        }

        let fits_bytes = used_bytes.saturating_add(cand.est_bytes) <= budget.max_serialized_bytes;
        let fits_tokens = used_tokens.saturating_add(cand.est_tokens) <= available_tokens;
        if fits_bytes && fits_tokens {
            used_bytes += cand.est_bytes;
            used_tokens += cand.est_tokens;
            selected_file_set.insert(cand.file_path.clone());
            file_header_charged.insert(cand.file_path.clone());
            selected_unit_count += 1;
            non_hunk_direct_selected += 1;
            if let Some(ctx) = file_contexts.get_mut(&cand.file_path) {
                ctx.selection_reason =
                    format!("direct staged non-hunk evidence ({:?})", cand.evidence_kind);
            }
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::FileDirectMetadata,
                EvidenceCategory::DirectDiff,
                EvidencePriority::DirectStagedPrimary,
                Some(cand.file_path.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Included,
                None,
                cand.est_tokens,
                cand.est_bytes,
                "direct staged file metadata included".to_string(),
            );
        } else {
            let reason = if !fits_bytes {
                ExclusionReason::BudgetByteLimit
            } else {
                ExclusionReason::BudgetTokenLimit
            };
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::FileDirectMetadata,
                EvidenceCategory::DirectDiff,
                EvidencePriority::DirectStagedPrimary,
                Some(cand.file_path.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(reason),
                cand.est_tokens,
                cand.est_bytes,
                "omitted due to preliminary budget limit".to_string(),
            );
        }
    }

    // Reserve a bounded share of remaining evidence capacity for compact AST symbols,
    // imports, and heuristic relationships so oversized diff hunks cannot starve all
    // structural evidence down to zero. DirectDiff still receives 75% of the budget in Pass 1,
    // and Pass 3 reclaims any leftover capacity for omitted hunks.
    let remaining_after_base_bytes = budget.max_serialized_bytes.saturating_sub(used_bytes);
    let remaining_after_base_tokens = available_tokens.saturating_sub(used_tokens);
    let has_structural_candidates = !symbol_candidates.is_empty()
        || !import_candidates.is_empty()
        || !rel_candidates.is_empty();
    let structural_reserve_bytes = if has_structural_candidates {
        (remaining_after_base_bytes / 4).min(remaining_after_base_bytes)
    } else {
        0
    };
    let structural_reserve_tokens = if has_structural_candidates {
        (remaining_after_base_tokens / 4).min(remaining_after_base_tokens)
    } else {
        0
    };
    let diff_pass1_byte_ceiling = budget
        .max_serialized_bytes
        .saturating_sub(structural_reserve_bytes);
    let diff_pass1_token_ceiling = available_tokens.saturating_sub(structural_reserve_tokens);

    let primary_file_count = hunk_candidates
        .iter()
        .filter(|c| c.priority == EvidencePriority::DirectStagedPrimary)
        .map(|c| &c.file_path)
        .collect::<BTreeSet<_>>()
        .len();
    let target_files = budget
        .max_selected_files
        .unwrap_or(primary_file_count)
        .min(primary_file_count)
        .max(1);
    let diff_alloc_bytes = diff_pass1_byte_ceiling.saturating_sub(used_bytes);
    let diff_alloc_tokens = diff_pass1_token_ceiling.saturating_sub(used_tokens);
    let has_primary_prod = hunk_candidates.iter().any(|c| {
        crate::context::renderer::path_evidence_selection_tier(&c.file_path.display_lossy()) == 0
    });
    let per_file_cap_bytes = (diff_alloc_bytes / target_files).max(512);
    let per_file_cap_tokens = (diff_alloc_tokens / target_files as u64).max(128);
    // Keep supporting tests/docs/lockfiles compact when tier-0 production source/config
    // files compete for budget so supporting edits cannot crowd out primary implementation.
    let non_source_cap_bytes = if has_primary_prod {
        (per_file_cap_bytes / 2).max(384)
    } else {
        per_file_cap_bytes
    };
    let non_source_cap_tokens = if has_primary_prod {
        (per_file_cap_tokens / 2).max(96)
    } else {
        per_file_cap_tokens
    };
    let mut per_file_used_bytes: BTreeMap<RepoPath, usize> = BTreeMap::new();
    let mut per_file_used_tokens: BTreeMap<RepoPath, u64> = BTreeMap::new();
    let mut deferred_hunks: Vec<usize> = Vec::new();

    for (cand_idx, cand) in hunk_candidates.iter().enumerate() {
        let is_new_file = !selected_file_set.contains(&cand.file_path);
        if is_new_file
            && let Some(max_files) = budget.max_selected_files
            && selected_file_set.len() >= max_files
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxSelectedFilesLimit),
                cand.est_tokens,
                cand.est_bytes,
                "hunk omitted due to max_selected_files limit".to_string(),
            );
            continue;
        }
        if let Some(max_units) = budget.max_evidence_units
            && selected_unit_count >= max_units
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxEvidenceUnitsLimit),
                cand.est_tokens,
                cand.est_bytes,
                "hunk omitted due to max_evidence_units limit".to_string(),
            );
            continue;
        }

        let header_extra_bytes = if !file_header_charged.contains(&cand.file_path) {
            file_contexts
                .get(&cand.file_path)
                .map(|c| {
                    estimate_file_header_bytes(
                        c.status,
                        &c.file_path,
                        c.old_path.as_ref(),
                        c.evidence_kind,
                        c.language,
                        c.total_hunks_in_file,
                    )
                })
                .unwrap_or(0)
        } else {
            0
        };
        let header_extra_tokens = approx_tokens_for_bytes_len(header_extra_bytes, estimator);
        let needed_bytes = cand.est_bytes.saturating_add(header_extra_bytes);
        let needed_tokens = cand.est_tokens.saturating_add(header_extra_tokens);

        let file_used_b = per_file_used_bytes
            .get(&cand.file_path)
            .copied()
            .unwrap_or(0);
        let file_used_t = per_file_used_tokens
            .get(&cand.file_path)
            .copied()
            .unwrap_or(0);
        let is_non_source =
            crate::context::renderer::path_evidence_selection_tier(&cand.file_path.display_lossy())
                > 0;
        let this_file_cap_bytes = if is_non_source {
            non_source_cap_bytes
        } else {
            per_file_cap_bytes
        };
        let this_file_cap_tokens = if is_non_source {
            non_source_cap_tokens
        } else {
            per_file_cap_tokens
        };
        let file_rem_b =
            this_file_cap_bytes.saturating_sub(file_used_b.saturating_add(header_extra_bytes));
        let file_rem_t =
            this_file_cap_tokens.saturating_sub(file_used_t.saturating_add(header_extra_tokens));

        let global_rem_bytes =
            diff_pass1_byte_ceiling.saturating_sub(used_bytes.saturating_add(header_extra_bytes));
        let global_rem_tokens = diff_pass1_token_ceiling
            .saturating_sub(used_tokens.saturating_add(header_extra_tokens));

        let eff_rem_bytes = global_rem_bytes.min(file_rem_b);
        let eff_rem_tokens = global_rem_tokens.min(file_rem_t);

        let fits_complete = used_bytes.saturating_add(needed_bytes) <= diff_pass1_byte_ceiling
            && used_tokens.saturating_add(needed_tokens) <= diff_pass1_token_ceiling
            && file_used_b.saturating_add(needed_bytes) <= this_file_cap_bytes
            && file_used_t.saturating_add(needed_tokens) <= this_file_cap_tokens;

        if fits_complete {
            let selected = build_complete_selected_hunk(&fp, cand.hunk);
            used_bytes += needed_bytes;
            used_tokens += needed_tokens;
            *per_file_used_bytes
                .entry(cand.file_path.clone())
                .or_default() += needed_bytes;
            *per_file_used_tokens
                .entry(cand.file_path.clone())
                .or_default() += needed_tokens;
            file_header_charged.insert(cand.file_path.clone());
            selected_file_set.insert(cand.file_path.clone());
            selected_hunk_keys.insert((cand.file_path.clone(), cand.hunk_index));
            selected_unit_count += 1;
            if let Some(ctx) = file_contexts.get_mut(&cand.file_path) {
                if ctx.selection_reason.is_empty() {
                    ctx.selection_reason = "direct staged diff hunks (fair-share pass)".to_string();
                }
                ctx.hunks.push(selected);
            }
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Included,
                None,
                cand.est_tokens,
                cand.est_bytes,
                if cand.priority == EvidencePriority::DirectStagedPrimary {
                    "complete primary hunk for staged file".to_string()
                } else {
                    "complete additional hunk for staged file".to_string()
                },
            );
        } else if is_new_file
            && let Some((partial, p_bytes, p_tokens)) =
                build_partial_hunk(&fp, cand.hunk, eff_rem_bytes, eff_rem_tokens, estimator)
        {
            let omitted_count = partial.original_line_count - partial.included_line_count;
            used_bytes += header_extra_bytes + p_bytes;
            used_tokens += header_extra_tokens + p_tokens;
            *per_file_used_bytes
                .entry(cand.file_path.clone())
                .or_default() += header_extra_bytes + p_bytes;
            *per_file_used_tokens
                .entry(cand.file_path.clone())
                .or_default() += header_extra_tokens + p_tokens;
            file_header_charged.insert(cand.file_path.clone());
            selected_file_set.insert(cand.file_path.clone());
            selected_hunk_keys.insert((cand.file_path.clone(), cand.hunk_index));
            selected_unit_count += 1;
            package.diagnostics.push(ContextDiagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "partial_hunk",
                file_path: Some(cand.file_path.clone()),
                message: format!(
                    "hunk #{} partially selected ({}/{} lines; {} omitted) under per-file allocation",
                    cand.hunk_index,
                    partial.included_line_count,
                    partial.original_line_count,
                    omitted_count
                ),
            });
            if let Some(ctx) = file_contexts.get_mut(&cand.file_path) {
                if ctx.selection_reason.is_empty() {
                    ctx.selection_reason =
                        "direct staged diff (bounded partial hunk fit)".to_string();
                }
                ctx.hunks.push(partial);
            }
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::IncludedPartial,
                None,
                p_tokens,
                p_bytes,
                format!(
                    "partial hunk selected under per-file allocation ({omitted_count} lines omitted)"
                ),
            );
        } else {
            deferred_hunks.push(cand_idx);
        }
    }

    // 8. Priority 2: Changed syntactic symbols (selected-hunk symbols ranked higher).
    for cand in &mut symbol_candidates {
        let touches_selected_hunk = cand
            .symbol
            .matched_hunk_indices
            .iter()
            .any(|&h| selected_hunk_keys.contains(&(cand.symbol.file_path.clone(), h)));
        cand.priority = if touches_selected_hunk {
            EvidencePriority::ChangedSymbolSelectedHunk
        } else {
            EvidencePriority::ChangedSymbolOther
        };
    }
    symbol_candidates.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| {
                is_public_api_signature(&b.symbol.signature)
                    .cmp(&is_public_api_signature(&a.symbol.signature))
            })
            .then_with(|| a.symbol.file_path.cmp(&b.symbol.file_path))
            .then_with(|| side_ord(a.symbol.side).cmp(&side_ord(b.symbol.side)))
            .then_with(|| a.symbol.range.start_line.cmp(&b.symbol.range.start_line))
            .then_with(|| a.symbol.name.cmp(&b.symbol.name))
    });
    // Interleave changed symbols round-robin per file so one large module cannot consume
    // the entire AST symbol reservation.
    interleave_symbols_by_file(&mut symbol_candidates);

    // Reserve a modest slice of the structural budget for high-confidence cross-file
    // relationships (ImportDependency / TestImplementationPair) so symbols do not
    // consume 100% of the structural allowance before relationships are considered.
    let has_rel_candidates = rel_candidates.iter().any(|r| {
        matches!(
            r.priority,
            EvidencePriority::ImportRelationship | EvidencePriority::TestRelationship
        )
    });
    let rel_reserve_bytes = if has_rel_candidates {
        budget
            .max_serialized_bytes
            .saturating_sub(used_bytes)
            .min(1_200)
    } else {
        0
    };
    let rel_reserve_tokens = if has_rel_candidates {
        available_tokens.saturating_sub(used_tokens).min(300)
    } else {
        0
    };
    let sym_byte_ceiling = budget
        .max_serialized_bytes
        .saturating_sub(rel_reserve_bytes);
    let sym_token_ceiling = available_tokens.saturating_sub(rel_reserve_tokens);

    let mut symbols_section_charged = false;
    for cand in &symbol_candidates {
        if let Some(max_units) = budget.max_evidence_units
            && selected_unit_count >= max_units
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::ChangedSymbol,
                EvidenceCategory::SyntacticAst,
                cand.priority,
                Some(cand.symbol.file_path.clone()),
                None,
                cand.symbol.matched_hunk_indices.first().copied(),
                Some(cand.symbol.name.clone()),
                None,
                Some(cand.symbol.side),
                Some(cand.symbol.blob_oid.clone()),
                Some(cand.symbol.range),
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxEvidenceUnitsLimit),
                cand.est_tokens,
                cand.est_bytes,
                "changed symbol omitted due to max_evidence_units limit".to_string(),
            );
            continue;
        }
        let section_extra_b = if !symbols_section_charged { 80 } else { 0 };
        let section_extra_t = if !symbols_section_charged { 20 } else { 0 };
        let need_b = cand.est_bytes + section_extra_b;
        let need_t = cand.est_tokens + section_extra_t;

        if used_bytes
            .saturating_add(need_b)
            .saturating_add(summary_headroom_bytes)
            <= sym_byte_ceiling
            && used_tokens
                .saturating_add(need_t)
                .saturating_add(summary_headroom_tokens)
                <= sym_token_ceiling
        {
            // Only attach/charge symbols for files that are (or can be) included in `selected_files`.
            let can_include_file = selected_file_set.contains(&cand.symbol.file_path)
                || budget
                    .max_selected_files
                    .is_none_or(|max| selected_file_set.len() < max);
            if !can_include_file {
                push_decision(
                    &mut decisions,
                    &fp,
                    EvidenceUnitKind::ChangedSymbol,
                    EvidenceCategory::SyntacticAst,
                    cand.priority,
                    Some(cand.symbol.file_path.clone()),
                    None,
                    cand.symbol.matched_hunk_indices.first().copied(),
                    Some(cand.symbol.name.clone()),
                    None,
                    Some(cand.symbol.side),
                    Some(cand.symbol.blob_oid.clone()),
                    Some(cand.symbol.range),
                    DecisionOutcome::Omitted,
                    Some(ExclusionReason::MaxSelectedFilesLimit),
                    cand.est_tokens,
                    cand.est_bytes,
                    "changed symbol omitted due to max_selected_files limit".to_string(),
                );
            } else if let Some(ctx) = file_contexts.get_mut(&cand.symbol.file_path) {
                selected_file_set.insert(cand.symbol.file_path.clone());
                if ctx.selection_reason.is_empty() {
                    ctx.selection_reason = "changed AST symbol summary".to_string();
                }
                used_bytes += need_b;
                used_tokens += need_t;
                symbols_section_charged = true;
                selected_unit_count += 1;
                ctx.symbols.push(cand.symbol.clone());
                push_decision(
                    &mut decisions,
                    &fp,
                    EvidenceUnitKind::ChangedSymbol,
                    EvidenceCategory::SyntacticAst,
                    cand.priority,
                    Some(cand.symbol.file_path.clone()),
                    None,
                    cand.symbol.matched_hunk_indices.first().copied(),
                    Some(cand.symbol.name.clone()),
                    None,
                    Some(cand.symbol.side),
                    Some(cand.symbol.blob_oid.clone()),
                    Some(cand.symbol.range),
                    DecisionOutcome::Included,
                    None,
                    cand.est_tokens,
                    cand.est_bytes,
                    "changed AST symbol signature included".to_string(),
                );
            }
        } else {
            let reason = if used_bytes.saturating_add(need_b) > budget.max_serialized_bytes {
                ExclusionReason::BudgetByteLimit
            } else {
                ExclusionReason::BudgetTokenLimit
            };
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::ChangedSymbol,
                EvidenceCategory::SyntacticAst,
                cand.priority,
                Some(cand.symbol.file_path.clone()),
                None,
                cand.symbol.matched_hunk_indices.first().copied(),
                Some(cand.symbol.name.clone()),
                None,
                Some(cand.symbol.side),
                Some(cand.symbol.blob_oid.clone()),
                Some(cand.symbol.range),
                DecisionOutcome::Omitted,
                Some(reason),
                cand.est_tokens,
                cand.est_bytes,
                "changed AST symbol omitted due to budget limit".to_string(),
            );
        }
    }

    // 9. Merge Priorities 3–6 (imports, import relationships, test links, supporting & contextual links).
    enum SupplementalCandidate<'a> {
        Import(&'a ImportCandidate),
        Relationship(&'a RelationshipCandidate),
    }

    let mut supplemental: Vec<(EvidencePriority, SupplementalCandidate<'_>)> = Vec::new();
    for imp in &import_candidates {
        supplemental.push((
            EvidencePriority::ImportDeclaration,
            SupplementalCandidate::Import(imp),
        ));
    }
    let mut sorted_rels: Vec<&RelationshipCandidate> = rel_candidates.iter().collect();
    sorted_rels.sort_by(|a, b| {
        let a_both_sel =
            selected_file_set.contains(&a.rel.file_a) && selected_file_set.contains(&a.rel.file_b);
        let b_both_sel =
            selected_file_set.contains(&b.rel.file_a) && selected_file_set.contains(&b.rel.file_b);
        b_both_sel
            .cmp(&a_both_sel)
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.rel.file_a.cmp(&b.rel.file_a))
            .then_with(|| a.rel.file_b.cmp(&b.rel.file_b))
    });
    for rel in sorted_rels {
        supplemental.push((rel.priority, SupplementalCandidate::Relationship(rel)));
    }
    supplemental.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| match (&a.1, &b.1) {
            (SupplementalCandidate::Import(x), SupplementalCandidate::Import(y)) => x
                .import
                .file_path
                .cmp(&y.import.file_path)
                .then_with(|| side_ord(x.import.side).cmp(&side_ord(y.import.side)))
                .then_with(|| x.import.range.start_line.cmp(&y.import.range.start_line))
                .then_with(|| x.import.module_path.cmp(&y.import.module_path)),
            (SupplementalCandidate::Relationship(x), SupplementalCandidate::Relationship(y)) => x
                .rel
                .file_a
                .cmp(&y.rel.file_a)
                .then_with(|| x.rel.file_b.cmp(&y.rel.file_b))
                .then_with(|| reason_ord(x.rel.reason).cmp(&reason_ord(y.rel.reason))),
            (SupplementalCandidate::Relationship(_), SupplementalCandidate::Import(_)) => {
                std::cmp::Ordering::Less
            }
            (SupplementalCandidate::Import(_), SupplementalCandidate::Relationship(_)) => {
                std::cmp::Ordering::Greater
            }
        })
    });

    let mut imports_section_charged = false;
    let mut groups_section_charged = false;
    let mut selected_relationships: Vec<SelectedRelationship> = Vec::new();

    for (priority, item) in supplemental {
        match item {
            SupplementalCandidate::Import(cand) => {
                if let Some(max_units) = budget.max_evidence_units
                    && selected_unit_count >= max_units
                {
                    push_decision(
                        &mut decisions,
                        &fp,
                        EvidenceUnitKind::ImportDeclaration,
                        EvidenceCategory::SyntacticAst,
                        priority,
                        Some(cand.import.file_path.clone()),
                        None,
                        None,
                        None,
                        None,
                        Some(cand.import.side),
                        Some(cand.import.blob_oid.clone()),
                        Some(cand.import.range),
                        DecisionOutcome::Omitted,
                        Some(ExclusionReason::MaxEvidenceUnitsLimit),
                        cand.est_tokens,
                        cand.est_bytes,
                        "import declaration omitted due to max_evidence_units limit".to_string(),
                    );
                    continue;
                }
                let sec_b = if !imports_section_charged { 72 } else { 0 };
                let sec_t = if !imports_section_charged { 18 } else { 0 };
                let need_b = cand.est_bytes + sec_b;
                let need_t = cand.est_tokens + sec_t;
                if used_bytes
                    .saturating_add(need_b)
                    .saturating_add(summary_headroom_bytes)
                    <= budget.max_serialized_bytes
                    && used_tokens
                        .saturating_add(need_t)
                        .saturating_add(summary_headroom_tokens)
                        <= available_tokens
                {
                    let can_include_file = selected_file_set.contains(&cand.import.file_path)
                        || budget
                            .max_selected_files
                            .is_none_or(|max| selected_file_set.len() < max);
                    if !can_include_file {
                        push_decision(
                            &mut decisions,
                            &fp,
                            EvidenceUnitKind::ImportDeclaration,
                            EvidenceCategory::SyntacticAst,
                            priority,
                            Some(cand.import.file_path.clone()),
                            None,
                            None,
                            None,
                            None,
                            Some(cand.import.side),
                            Some(cand.import.blob_oid.clone()),
                            Some(cand.import.range),
                            DecisionOutcome::Omitted,
                            Some(ExclusionReason::MaxSelectedFilesLimit),
                            cand.est_tokens,
                            cand.est_bytes,
                            "import declaration omitted due to max_selected_files limit"
                                .to_string(),
                        );
                    } else if let Some(ctx) = file_contexts.get_mut(&cand.import.file_path) {
                        selected_file_set.insert(cand.import.file_path.clone());
                        if ctx.selection_reason.is_empty() {
                            ctx.selection_reason = "syntactic import context".to_string();
                        }
                        used_bytes += need_b;
                        used_tokens += need_t;
                        imports_section_charged = true;
                        selected_unit_count += 1;
                        ctx.imports.push(cand.import.clone());
                        push_decision(
                            &mut decisions,
                            &fp,
                            EvidenceUnitKind::ImportDeclaration,
                            EvidenceCategory::SyntacticAst,
                            priority,
                            Some(cand.import.file_path.clone()),
                            None,
                            None,
                            None,
                            None,
                            Some(cand.import.side),
                            Some(cand.import.blob_oid.clone()),
                            Some(cand.import.range),
                            DecisionOutcome::Included,
                            None,
                            cand.est_tokens,
                            cand.est_bytes,
                            "syntactic import declaration included".to_string(),
                        );
                    }
                } else {
                    let reason = if used_bytes.saturating_add(need_b) > budget.max_serialized_bytes
                    {
                        ExclusionReason::BudgetByteLimit
                    } else {
                        ExclusionReason::BudgetTokenLimit
                    };
                    push_decision(
                        &mut decisions,
                        &fp,
                        EvidenceUnitKind::ImportDeclaration,
                        EvidenceCategory::SyntacticAst,
                        priority,
                        Some(cand.import.file_path.clone()),
                        None,
                        None,
                        None,
                        None,
                        Some(cand.import.side),
                        Some(cand.import.blob_oid.clone()),
                        Some(cand.import.range),
                        DecisionOutcome::Omitted,
                        Some(reason),
                        cand.est_tokens,
                        cand.est_bytes,
                        "import declaration omitted due to budget limit".to_string(),
                    );
                }
            }
            SupplementalCandidate::Relationship(cand) => {
                if let Some(max_units) = budget.max_evidence_units
                    && selected_unit_count >= max_units
                {
                    push_decision(
                        &mut decisions,
                        &fp,
                        EvidenceUnitKind::FileRelationship,
                        EvidenceCategory::HeuristicGrouping,
                        priority,
                        Some(cand.rel.file_a.clone()),
                        Some(cand.rel.file_b.clone()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        DecisionOutcome::Omitted,
                        Some(ExclusionReason::MaxEvidenceUnitsLimit),
                        cand.est_tokens,
                        cand.est_bytes,
                        "heuristic relationship omitted due to max_evidence_units limit"
                            .to_string(),
                    );
                    continue;
                }
                let sec_b = if !groups_section_charged { 96 } else { 0 };
                let sec_t = if !groups_section_charged { 24 } else { 0 };
                let need_b = cand.est_bytes + sec_b;
                let need_t = cand.est_tokens + sec_t;
                if used_bytes
                    .saturating_add(need_b)
                    .saturating_add(summary_headroom_bytes)
                    <= budget.max_serialized_bytes
                    && used_tokens
                        .saturating_add(need_t)
                        .saturating_add(summary_headroom_tokens)
                        <= available_tokens
                {
                    used_bytes += need_b;
                    used_tokens += need_t;
                    groups_section_charged = true;
                    selected_unit_count += 1;
                    selected_relationships.push(cand.rel.clone());
                    push_decision(
                        &mut decisions,
                        &fp,
                        EvidenceUnitKind::FileRelationship,
                        EvidenceCategory::HeuristicGrouping,
                        priority,
                        Some(cand.rel.file_a.clone()),
                        Some(cand.rel.file_b.clone()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        DecisionOutcome::Included,
                        None,
                        cand.est_tokens,
                        cand.est_bytes,
                        format!("heuristic {:?} relationship included", cand.rel.reason),
                    );
                } else {
                    let reason = if used_bytes.saturating_add(need_b) > budget.max_serialized_bytes
                    {
                        ExclusionReason::BudgetByteLimit
                    } else {
                        ExclusionReason::BudgetTokenLimit
                    };
                    push_decision(
                        &mut decisions,
                        &fp,
                        EvidenceUnitKind::FileRelationship,
                        EvidenceCategory::HeuristicGrouping,
                        priority,
                        Some(cand.rel.file_a.clone()),
                        Some(cand.rel.file_b.clone()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        DecisionOutcome::Omitted,
                        Some(reason),
                        cand.est_tokens,
                        cand.est_bytes,
                        format!(
                            "heuristic {:?} relationship omitted due to budget limit",
                            cand.rel.reason
                        ),
                    );
                }
            }
        }
    }

    // Pass 3: Reclaim any leftover capacity for deferred direct diff hunks (or record accurate omission).
    for cand_idx in deferred_hunks {
        let cand = &hunk_candidates[cand_idx];
        let is_new_file = !selected_file_set.contains(&cand.file_path);
        if is_new_file
            && let Some(max_files) = budget.max_selected_files
            && selected_file_set.len() >= max_files
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxSelectedFilesLimit),
                cand.est_tokens,
                cand.est_bytes,
                "hunk omitted due to max_selected_files limit".to_string(),
            );
            continue;
        }
        if let Some(max_units) = budget.max_evidence_units
            && selected_unit_count >= max_units
        {
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::MaxEvidenceUnitsLimit),
                cand.est_tokens,
                cand.est_bytes,
                "hunk omitted due to max_evidence_units limit".to_string(),
            );
            continue;
        }

        let header_extra_bytes = if !file_header_charged.contains(&cand.file_path) {
            file_contexts
                .get(&cand.file_path)
                .map(|c| {
                    estimate_file_header_bytes(
                        c.status,
                        &c.file_path,
                        c.old_path.as_ref(),
                        c.evidence_kind,
                        c.language,
                        c.total_hunks_in_file,
                    )
                })
                .unwrap_or(0)
        } else {
            0
        };
        let header_extra_tokens = approx_tokens_for_bytes_len(header_extra_bytes, estimator);
        let needed_bytes = cand.est_bytes.saturating_add(header_extra_bytes);
        let needed_tokens = cand.est_tokens.saturating_add(header_extra_tokens);

        let rem_bytes = budget.max_serialized_bytes.saturating_sub(
            used_bytes
                .saturating_add(header_extra_bytes)
                .saturating_add(summary_headroom_bytes),
        );
        let rem_tokens = available_tokens.saturating_sub(
            used_tokens
                .saturating_add(header_extra_tokens)
                .saturating_add(summary_headroom_tokens),
        );

        if used_bytes
            .saturating_add(needed_bytes)
            .saturating_add(summary_headroom_bytes)
            <= budget.max_serialized_bytes
            && used_tokens
                .saturating_add(needed_tokens)
                .saturating_add(summary_headroom_tokens)
                <= available_tokens
        {
            let selected = build_complete_selected_hunk(&fp, cand.hunk);
            used_bytes += needed_bytes;
            used_tokens += needed_tokens;
            file_header_charged.insert(cand.file_path.clone());
            selected_file_set.insert(cand.file_path.clone());
            selected_hunk_keys.insert((cand.file_path.clone(), cand.hunk_index));
            selected_unit_count += 1;
            if let Some(ctx) = file_contexts.get_mut(&cand.file_path) {
                if ctx.selection_reason.is_empty() {
                    ctx.selection_reason = "direct staged diff hunks (second pass)".to_string();
                }
                ctx.hunks.push(selected);
            }
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Included,
                None,
                cand.est_tokens,
                cand.est_bytes,
                "complete hunk reclaimed from remaining budget".to_string(),
            );
        } else if is_new_file
            && let Some((partial, p_bytes, p_tokens)) =
                build_partial_hunk(&fp, cand.hunk, rem_bytes, rem_tokens, estimator)
        {
            let omitted_count = partial.original_line_count - partial.included_line_count;
            used_bytes += header_extra_bytes + p_bytes;
            used_tokens += header_extra_tokens + p_tokens;
            file_header_charged.insert(cand.file_path.clone());
            selected_file_set.insert(cand.file_path.clone());
            selected_hunk_keys.insert((cand.file_path.clone(), cand.hunk_index));
            selected_unit_count += 1;
            package.diagnostics.push(ContextDiagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "partial_hunk",
                file_path: Some(cand.file_path.clone()),
                message: format!(
                    "hunk #{} partially selected ({}/{} lines; {} omitted) in second pass",
                    cand.hunk_index,
                    partial.included_line_count,
                    partial.original_line_count,
                    omitted_count
                ),
            });
            if let Some(ctx) = file_contexts.get_mut(&cand.file_path) {
                if ctx.selection_reason.is_empty() {
                    ctx.selection_reason = "direct staged diff (partial second pass)".to_string();
                }
                ctx.hunks.push(partial);
            }
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::IncludedPartial,
                None,
                p_tokens,
                p_bytes,
                format!("partial hunk reclaimed in second pass ({omitted_count} lines omitted)"),
            );
        } else {
            let reason = if used_bytes.saturating_add(needed_bytes) > budget.max_serialized_bytes {
                ExclusionReason::BudgetByteLimit
            } else {
                ExclusionReason::BudgetTokenLimit
            };
            push_decision(
                &mut decisions,
                &fp,
                EvidenceUnitKind::DiffHunk,
                EvidenceCategory::DirectDiff,
                cand.priority,
                Some(cand.file_path.clone()),
                None,
                Some(cand.hunk_index),
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(reason),
                cand.est_tokens,
                cand.est_bytes,
                "hunk omitted because neither full nor partial slice fits budget".to_string(),
            );
        }
    }

    // 10. Assemble selected_files and distinct selected_groups (preserving separation of unrelated groups).
    package.selected_files = file_contexts
        .into_values()
        .filter(|ctx| selected_file_set.contains(&ctx.file_path))
        .collect();
    package.selected_files.sort_by(|a, b| {
        (file_content_rank(&a.file_path), &a.file_path)
            .cmp(&(file_content_rank(&b.file_path), &b.file_path))
    });

    package.selected_groups =
        build_selected_groups(analysis, &selected_file_set, &selected_relationships);
    package.evidence_decisions = decisions;
    recompute_stats_and_manifest_flags(&mut package);

    // 11. Final exact render verification and deterministic trim loop.
    // Guarantees rendered bytes <= max_serialized_bytes and estimated tokens <= available_tokens.
    let mut rendered = render_context_package(&package, estimator);
    while rendered.byte_len > budget.max_serialized_bytes
        || rendered.estimated_tokens > available_tokens
    {
        let reason = if rendered.byte_len > budget.max_serialized_bytes {
            ExclusionReason::BudgetByteLimit
        } else {
            ExclusionReason::BudgetTokenLimit
        };
        if !trim_lowest_priority_item(&mut package, reason, estimator) {
            break;
        }
        recompute_stats_and_manifest_flags(&mut package);
        rendered = render_context_package(&package, estimator);
    }

    if rendered.byte_len > budget.max_serialized_bytes
        || rendered.estimated_tokens > available_tokens
    {
        return Err(ContextCompileError::InsufficientBudget {
            reason: format!(
                "rendered context exceeds budget even after trimming (bytes={}/{}, est_tokens={}/{})",
                rendered.byte_len,
                budget.max_serialized_bytes,
                rendered.estimated_tokens,
                available_tokens
            ),
            available_input_tokens: available_tokens,
            max_serialized_bytes: budget.max_serialized_bytes,
            omitted_units: package.stats.omitted_hunks
                + package.stats.omitted_symbols
                + package.stats.omitted_imports
                + package.stats.omitted_relationships,
        });
    }

    // 12. Reject non-empty diffs where no meaningful direct evidence survived budget limits
    // (except deletion-heavy commits compacted cleanly to ManifestSummary dir summaries).
    let has_textual_evidence_fit =
        package.stats.complete_hunks > 0 || package.stats.partial_hunks > 0;
    let has_non_hunk_direct_fit = package
        .selected_files
        .iter()
        .any(|f| f.total_hunks_in_file == 0);
    let had_hunks = package.stats.total_hunks > 0;
    let compacted_pure_deletions = skip_deleted_bodies && deleted_regular_count > 0;

    if !compacted_pure_deletions
        && ((had_hunks && !has_textual_evidence_fit && non_hunk_direct_selected == 0)
            || (!had_hunks && !has_non_hunk_direct_fit))
    {
        return Err(ContextCompileError::InsufficientBudget {
            reason: "no meaningful staged evidence fits within the preliminary budget".to_string(),
            available_input_tokens: available_tokens,
            max_serialized_bytes: budget.max_serialized_bytes,
            omitted_units: package.stats.omitted_hunks
                + package.stats.omitted_symbols
                + package.stats.omitted_imports
                + package.stats.omitted_relationships,
        });
    }

    package.cost = finalized_cost(&rendered, budget);
    Ok(package)
}
