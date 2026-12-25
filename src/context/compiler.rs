//! Deterministic, budget-aware context compiler.
//!
//! Consumes already-captured `RepositorySnapshot`, `ParsedStagedDiff`, and
//! `StructuralAnalysis` evidence strictly without accessing Git or the working tree.

use crate::analysis::{
    EvidenceCategory, FileRelationship, FileStructuralAnalysis, HunkSymbolAssociation,
    ImportDeclaration, Language, ParserStatus, RelationshipReason, SourceRange, SourceSide,
    StructuralAnalysis, SymbolKind,
};
use crate::context::budget::{ContextCost, PreliminaryBudget, TokenEstimator};
use crate::context::model::{
    ContextDiagnostic, ContextPackage, ContextStats, DecisionOutcome, DiagnosticSeverity,
    EvidenceDecision, EvidencePriority, EvidenceUnitKind, ExclusionReason, ManifestSummary,
    ManifestSummaryEntry, OmittedLineSlice, SelectedChangeGroup, SelectedDiffLine,
    SelectedFileContext, SelectedHunk, SelectedImport, SelectedRelationship, SelectedSymbol,
    SnapshotIdentity,
};
use crate::context::renderer::{format_repo_path, render_context_package};
use crate::diff::{
    DiffEvidenceKind, DiffHunk, DiffLineKind, LineRange, ParsedFileDiff, ParsedStagedDiff,
};
use crate::git::{FileStatus, ObjectId, RepoPath, RepositorySnapshot, StagedObjectType};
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
    let mut file_contexts: BTreeMap<RepoPath, SelectedFileContext> = BTreeMap::new();
    let mut direct_non_hunk_candidates: Vec<NonHunkCandidate> = Vec::new();
    let mut hunk_candidates: Vec<HunkCandidate> = Vec::new();

    for path in &all_paths {
        if let Some(fd) = file_diffs.get(path) {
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
                for (hunk_idx, hunk) in fd.hunks.iter().enumerate() {
                    let priority = if hunk_idx == 0 {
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
    let per_file_cap_bytes = (diff_alloc_bytes / target_files).max(512);
    let per_file_cap_tokens = (diff_alloc_tokens / target_files as u64).max(128);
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
        let file_rem_b =
            per_file_cap_bytes.saturating_sub(file_used_b.saturating_add(header_extra_bytes));
        let file_rem_t =
            per_file_cap_tokens.saturating_sub(file_used_t.saturating_add(header_extra_tokens));

        let global_rem_bytes =
            diff_pass1_byte_ceiling.saturating_sub(used_bytes.saturating_add(header_extra_bytes));
        let global_rem_tokens = diff_pass1_token_ceiling
            .saturating_sub(used_tokens.saturating_add(header_extra_tokens));

        let eff_rem_bytes = global_rem_bytes.min(file_rem_b);
        let eff_rem_tokens = global_rem_tokens.min(file_rem_t);

        let fits_complete = used_bytes.saturating_add(needed_bytes) <= diff_pass1_byte_ceiling
            && used_tokens.saturating_add(needed_tokens) <= diff_pass1_token_ceiling
            && file_used_b.saturating_add(needed_bytes) <= per_file_cap_bytes
            && file_used_t.saturating_add(needed_tokens) <= per_file_cap_tokens;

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
    package
        .selected_files
        .sort_by(|a, b| a.file_path.cmp(&b.file_path));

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

    // 12. Reject non-empty diffs where no meaningful direct evidence survived budget limits.
    let has_textual_evidence_fit =
        package.stats.complete_hunks > 0 || package.stats.partial_hunks > 0;
    let has_non_hunk_direct_fit = package
        .selected_files
        .iter()
        .any(|f| f.total_hunks_in_file == 0);
    let had_hunks = package.stats.total_hunks > 0;

    if (had_hunks && !has_textual_evidence_fit && non_hunk_direct_selected == 0)
        || (!had_hunks && !has_non_hunk_direct_fit)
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

fn empty_cost(budget: &PreliminaryBudget, estimator: &dyn TokenEstimator) -> ContextCost {
    ContextCost {
        estimated_input_tokens: 0,
        estimated_serialized_bytes: 0,
        estimation_method: estimator.method_name(),
        effective_input_token_budget: budget.available_input_tokens(),
        effective_byte_budget: budget.max_serialized_bytes,
        reserved_output_tokens: budget.reserved_output_tokens,
        safety_margin_tokens: budget.safety_margin_tokens,
        is_within_token_budget: true,
        is_within_byte_budget: true,
        actual_provider_input_tokens: None,
        actual_provider_output_tokens: None,
    }
}

fn finalized_cost(
    rendered: &crate::context::renderer::RenderedContext,
    budget: &PreliminaryBudget,
) -> ContextCost {
    let eff_tokens = budget.available_input_tokens();
    ContextCost {
        estimated_input_tokens: rendered.estimated_tokens,
        estimated_serialized_bytes: rendered.byte_len,
        estimation_method: rendered.estimation_method.clone(),
        effective_input_token_budget: eff_tokens,
        effective_byte_budget: budget.max_serialized_bytes,
        reserved_output_tokens: budget.reserved_output_tokens,
        safety_margin_tokens: budget.safety_margin_tokens,
        is_within_token_budget: rendered.estimated_tokens <= eff_tokens,
        is_within_byte_budget: rendered.byte_len <= budget.max_serialized_bytes,
        actual_provider_input_tokens: None,
        actual_provider_output_tokens: None,
    }
}

fn build_manifest_summary(
    snapshot: &RepositorySnapshot,
    all_paths: &BTreeSet<&RepoPath>,
    file_diffs: &BTreeMap<&RepoPath, &ParsedFileDiff>,
    file_analyses: &BTreeMap<&RepoPath, &FileStructuralAnalysis>,
    diagnostics: &mut Vec<ContextDiagnostic>,
) -> ManifestSummary {
    let manifest_map: BTreeMap<&RepoPath, &crate::git::FileChange> = snapshot
        .manifest
        .entries
        .iter()
        .map(|e| (&e.path, e))
        .collect();

    let mut entries = Vec::with_capacity(all_paths.len());
    let mut added_count = 0usize;
    let mut modified_count = 0usize;
    let mut deleted_count = 0usize;
    let mut renamed_count = 0usize;
    let mut copied_count = 0usize;
    let mut type_changed_count = 0usize;
    let mut binary_count = 0usize;
    let mut symlink_count = 0usize;
    let mut submodule_count = 0usize;
    let mut unsupported_language_count = 0usize;

    for path in all_paths {
        let m_entry = manifest_map.get(path).copied();
        let fd = file_diffs.get(path).copied();
        let fa = file_analyses.get(path).copied();

        if m_entry.is_none() {
            diagnostics.push(ContextDiagnostic {
                severity: DiagnosticSeverity::Warning,
                code: "manifest_entry_missing",
                file_path: Some((*path).clone()),
                message: "file present in diff/analysis was missing from snapshot manifest"
                    .to_string(),
            });
        }

        let status = fd
            .map(|f| f.change.status)
            .or_else(|| m_entry.map(|m| m.status))
            .or_else(|| fa.map(|a| a.status))
            .unwrap_or(FileStatus::Modified);
        let old_path = fd
            .and_then(|f| f.change.old_path.clone())
            .or_else(|| m_entry.and_then(|m| m.old_path.clone()))
            .or_else(|| fa.and_then(|a| a.old_path.clone()));
        let object_type = fd
            .map(|f| f.change.object_type)
            .or_else(|| m_entry.map(|m| m.object_type))
            .or_else(|| fa.map(|a| a.object_type))
            .unwrap_or(StagedObjectType::RegularFile);
        let language = fa.map(|a| a.language).unwrap_or(Language::Unsupported);
        let parser_status = fa
            .map(|a| a.parser_status)
            .unwrap_or(ParserStatus::UnsupportedLanguage);
        let evidence_kind = fd
            .map(|f| f.provenance.evidence_kind)
            .unwrap_or(DiffEvidenceKind::EmptyFileChange);
        let additions = fd
            .and_then(|f| f.change.additions)
            .or_else(|| m_entry.and_then(|m| m.additions));
        let deletions = fd
            .and_then(|f| f.change.deletions)
            .or_else(|| m_entry.and_then(|m| m.deletions));
        let hunk_count = fd.map(|f| f.hunks.len()).unwrap_or(0);

        match status {
            FileStatus::Added => added_count += 1,
            FileStatus::Modified => modified_count += 1,
            FileStatus::Deleted => deleted_count += 1,
            FileStatus::Renamed => renamed_count += 1,
            FileStatus::Copied => copied_count += 1,
            FileStatus::TypeChanged => type_changed_count += 1,
            FileStatus::Unmerged => {}
        }
        match object_type {
            StagedObjectType::BinaryFile => binary_count += 1,
            StagedObjectType::Symlink => symlink_count += 1,
            StagedObjectType::Submodule => submodule_count += 1,
            StagedObjectType::RegularFile => {}
        }
        if language == Language::Unsupported && object_type == StagedObjectType::RegularFile {
            unsupported_language_count += 1;
        }

        let (is_public_api_change, changed_symbol_count, top_changed_symbols, key_imports) =
            summarize_file_structural_evidence(fa);
        let change_note = match evidence_kind {
            DiffEvidenceKind::BinaryMetadata => "binary_metadata_only".to_string(),
            DiffEvidenceKind::ModeOnlyChange => "mode_only_change".to_string(),
            DiffEvidenceKind::SubmoduleGitlink => "submodule_gitlink".to_string(),
            DiffEvidenceKind::SymlinkChange => "symlink_change".to_string(),
            DiffEvidenceKind::EmptyFileChange => "empty_file_change".to_string(),
            DiffEvidenceKind::TextHunks => String::new(),
        };

        entries.push(ManifestSummaryEntry {
            path: (*path).clone(),
            old_path,
            status,
            object_type,
            language,
            parser_status,
            evidence_kind,
            additions,
            deletions,
            hunk_count,
            has_non_utf8_path: std::str::from_utf8(path.as_bytes()).is_err(),
            detailed_evidence_included: false,
            is_public_api_change,
            changed_symbol_count,
            top_changed_symbols,
            key_imports,
            change_note,
        });
    }

    ManifestSummary {
        total_files: entries.len(),
        total_additions: snapshot.manifest.total_additions,
        total_deletions: snapshot.manifest.total_deletions,
        entries,
        added_count,
        modified_count,
        deleted_count,
        renamed_count,
        copied_count,
        type_changed_count,
        binary_count,
        symlink_count,
        submodule_count,
        unsupported_language_count,
    }
}

struct NonHunkCandidate {
    file_path: RepoPath,
    evidence_kind: DiffEvidenceKind,
    est_bytes: usize,
    est_tokens: u64,
}

struct HunkCandidate<'a> {
    file_path: RepoPath,
    hunk_index: usize,
    priority: EvidencePriority,
    hunk: &'a DiffHunk,
    est_bytes: usize,
    est_tokens: u64,
}

struct SymbolCandidate {
    symbol: SelectedSymbol,
    priority: EvidencePriority,
    est_bytes: usize,
    est_tokens: u64,
}

struct ImportCandidate {
    import: SelectedImport,
    est_bytes: usize,
    est_tokens: u64,
}

struct RelationshipCandidate {
    rel: SelectedRelationship,
    priority: EvidencePriority,
    est_bytes: usize,
    est_tokens: u64,
}

type SymbolDedupKey = (RepoPath, u8, String, u8, Option<String>, String, u64, u64);

fn collect_changed_symbols(
    fp: &crate::git::SnapshotFingerprint,
    file_analyses: &BTreeMap<&RepoPath, &FileStructuralAnalysis>,
    decisions: &mut Vec<EvidenceDecision>,
    estimator: &dyn TokenEstimator,
) -> (Vec<SymbolCandidate>, usize) {
    // Map canonical symbol key -> (index in result, set of matched hunk indices)
    let mut index_map: BTreeMap<SymbolDedupKey, usize> = BTreeMap::new();
    let mut result: Vec<SymbolCandidate> = Vec::new();
    let mut dup_count = 0usize;

    for (path, analysis) in file_analyses {
        // Index signatures from full symbol list by (side, oid, name, kind, start_line, end_line).
        let sig_map: BTreeMap<(u8, &str, &str, u8, u64, u64), &str> = analysis
            .symbols
            .iter()
            .map(|s| {
                (
                    (
                        side_ord(s.side),
                        s.blob_oid.as_str(),
                        s.name.as_str(),
                        symbol_kind_ord(s.kind),
                        s.range.start_line,
                        s.range.end_line,
                    ),
                    s.signature.as_str(),
                )
            })
            .collect();

        // Sort hunk associations deterministically.
        let mut assocs: Vec<&HunkSymbolAssociation> = analysis.hunk_associations.iter().collect();
        assocs.sort_by(|a, b| {
            a.hunk_index
                .cmp(&b.hunk_index)
                .then_with(|| side_ord(a.side).cmp(&side_ord(b.side)))
                .then_with(|| a.symbol_range.start_line.cmp(&b.symbol_range.start_line))
                .then_with(|| a.symbol_name.cmp(&b.symbol_name))
        });

        for assoc in assocs {
            let key: SymbolDedupKey = (
                (*path).clone(),
                side_ord(assoc.side),
                assoc.blob_oid.to_string(),
                symbol_kind_ord(assoc.symbol_kind),
                assoc.parent.clone(),
                assoc.symbol_name.clone(),
                assoc.symbol_range.start_line,
                assoc.symbol_range.end_line,
            );

            if let Some(&existing_idx) = index_map.get(&key) {
                dup_count += 1;
                let existing = &mut result[existing_idx].symbol;
                if !existing.matched_hunk_indices.contains(&assoc.hunk_index) {
                    existing.matched_hunk_indices.push(assoc.hunk_index);
                    existing.matched_hunk_indices.sort_unstable();
                }
                push_decision(
                    decisions,
                    fp,
                    EvidenceUnitKind::ChangedSymbol,
                    EvidenceCategory::SyntacticAst,
                    EvidencePriority::ChangedSymbolOther,
                    Some((*path).clone()),
                    None,
                    Some(assoc.hunk_index),
                    Some(assoc.symbol_name.clone()),
                    None,
                    Some(assoc.side),
                    Some(assoc.blob_oid.clone()),
                    Some(assoc.symbol_range),
                    DecisionOutcome::Omitted,
                    Some(ExclusionReason::DuplicateEvidence),
                    0,
                    0,
                    "deduplicated into existing changed symbol entry".to_string(),
                );
                continue;
            }

            let signature = sig_map
                .get(&(
                    side_ord(assoc.side),
                    assoc.blob_oid.as_str(),
                    assoc.symbol_name.as_str(),
                    symbol_kind_ord(assoc.symbol_kind),
                    assoc.symbol_range.start_line,
                    assoc.symbol_range.end_line,
                ))
                .copied()
                .unwrap_or(assoc.symbol_name.as_str())
                .to_string();

            let sel = SelectedSymbol {
                snapshot_fingerprint: fp.clone(),
                file_path: (*path).clone(),
                side: assoc.side,
                blob_oid: assoc.blob_oid.clone(),
                kind: assoc.symbol_kind,
                name: assoc.symbol_name.clone(),
                signature,
                parent: assoc.parent.clone(),
                range: assoc.symbol_range,
                matched_hunk_indices: vec![assoc.hunk_index],
                evidence_category: EvidenceCategory::SyntacticAst,
            };
            let est_bytes = estimate_symbol_bytes(&sel);
            let est_tokens = approx_tokens_for_bytes_len(est_bytes, estimator);
            index_map.insert(key, result.len());
            result.push(SymbolCandidate {
                symbol: sel,
                priority: EvidencePriority::ChangedSymbolOther,
                est_bytes,
                est_tokens,
            });
        }
    }

    (result, dup_count)
}

type ImportDedupKey = (RepoPath, u8, String, String, Vec<String>, u64, u64);

fn collect_imports(
    fp: &crate::git::SnapshotFingerprint,
    file_analyses: &BTreeMap<&RepoPath, &FileStructuralAnalysis>,
    decisions: &mut Vec<EvidenceDecision>,
    estimator: &dyn TokenEstimator,
) -> (Vec<ImportCandidate>, usize) {
    let mut seen: BTreeSet<ImportDedupKey> = BTreeSet::new();
    let mut result = Vec::new();
    let mut dup_count = 0usize;

    for (path, analysis) in file_analyses {
        let mut imports: Vec<&ImportDeclaration> = analysis.imports.iter().collect();
        imports.sort_by(|a, b| {
            side_ord(a.side)
                .cmp(&side_ord(b.side))
                .then_with(|| a.range.start_line.cmp(&b.range.start_line))
                .then_with(|| a.module_path.cmp(&b.module_path))
        });

        for imp in imports {
            let mut sorted_names = imp.imported_names.clone();
            sorted_names.sort();
            let key: ImportDedupKey = (
                (*path).clone(),
                side_ord(imp.side),
                imp.blob_oid.to_string(),
                imp.module_path.clone(),
                sorted_names,
                imp.range.start_line,
                imp.range.end_line,
            );
            if !seen.insert(key) {
                dup_count += 1;
                push_decision(
                    decisions,
                    fp,
                    EvidenceUnitKind::ImportDeclaration,
                    EvidenceCategory::SyntacticAst,
                    EvidencePriority::ImportDeclaration,
                    Some((*path).clone()),
                    None,
                    None,
                    None,
                    None,
                    Some(imp.side),
                    Some(imp.blob_oid.clone()),
                    Some(imp.range),
                    DecisionOutcome::Omitted,
                    Some(ExclusionReason::DuplicateEvidence),
                    0,
                    0,
                    "duplicate import declaration eliminated".to_string(),
                );
                continue;
            }
            let sel = SelectedImport {
                snapshot_fingerprint: fp.clone(),
                file_path: (*path).clone(),
                side: imp.side,
                blob_oid: imp.blob_oid.clone(),
                module_path: imp.module_path.clone(),
                imported_names: imp.imported_names.clone(),
                raw_statement: imp.raw_statement.clone(),
                range: imp.range,
                evidence_category: EvidenceCategory::SyntacticAst,
            };
            let est_bytes = estimate_import_bytes(&sel);
            let est_tokens = approx_tokens_for_bytes_len(est_bytes, estimator);
            result.push(ImportCandidate {
                import: sel,
                est_bytes,
                est_tokens,
            });
        }
    }

    (result, dup_count)
}

type RelDedupKey = (RepoPath, RepoPath, u8, Vec<String>);

fn collect_relationships(
    fp: &crate::git::SnapshotFingerprint,
    analysis: &StructuralAnalysis,
    decisions: &mut Vec<EvidenceDecision>,
    estimator: &dyn TokenEstimator,
) -> (Vec<RelationshipCandidate>, usize) {
    let mut seen: BTreeSet<RelDedupKey> = BTreeSet::new();
    let mut result = Vec::new();
    let mut dup_count = 0usize;

    let mut rels: Vec<&FileRelationship> = analysis.all_relationships.iter().collect();
    rels.sort_by(|a, b| {
        reason_ord(a.reason)
            .cmp(&reason_ord(b.reason))
            .then_with(|| a.file_a.cmp(&b.file_a))
            .then_with(|| a.file_b.cmp(&b.file_b))
    });

    for r in rels {
        let (a, b) = if r.file_a <= r.file_b {
            (r.file_a.clone(), r.file_b.clone())
        } else {
            (r.file_b.clone(), r.file_a.clone())
        };
        let mut sorted_ev = r.evidence.clone();
        sorted_ev.sort();
        let key: RelDedupKey = (
            a.clone(),
            b.clone(),
            reason_ord(r.reason),
            sorted_ev.clone(),
        );
        let priority = match r.reason {
            RelationshipReason::ImportDependency => EvidencePriority::ImportRelationship,
            RelationshipReason::TestImplementationPair => EvidencePriority::TestRelationship,
            RelationshipReason::SharedChangedSymbol => {
                EvidencePriority::SupportingGroupRelationship
            }
            RelationshipReason::SharedModuleDirectory => EvidencePriority::ContextualMetadata,
        };
        if !seen.insert(key) {
            dup_count += 1;
            push_decision(
                decisions,
                fp,
                EvidenceUnitKind::FileRelationship,
                EvidenceCategory::HeuristicGrouping,
                priority,
                Some(a),
                Some(b),
                None,
                None,
                None,
                None,
                None,
                None,
                DecisionOutcome::Omitted,
                Some(ExclusionReason::DuplicateEvidence),
                0,
                0,
                "duplicate heuristic relationship eliminated".to_string(),
            );
            continue;
        }
        let sel = SelectedRelationship {
            snapshot_fingerprint: fp.clone(),
            file_a: a,
            file_b: b,
            reason: r.reason,
            confidence: r.confidence,
            evidence: sorted_ev,
            evidence_category: EvidenceCategory::HeuristicGrouping,
        };
        let est_bytes = estimate_relationship_bytes(&sel);
        let est_tokens = approx_tokens_for_bytes_len(est_bytes, estimator);
        result.push(RelationshipCandidate {
            rel: sel,
            priority,
            est_bytes,
            est_tokens,
        });
    }

    (result, dup_count)
}

fn build_selected_groups(
    analysis: &StructuralAnalysis,
    selected_file_set: &BTreeSet<RepoPath>,
    selected_relationships: &[SelectedRelationship],
) -> Vec<SelectedChangeGroup> {
    let mut groups: Vec<&crate::analysis::ChangeGroup> = analysis.groups.iter().collect();
    groups.sort_by_key(|g| g.group_id);

    let mut out = Vec::new();
    let mut covered_rels: BTreeSet<(RepoPath, RepoPath, u8)> = BTreeSet::new();
    for g in groups {
        let mut files: Vec<RepoPath> = g.files.clone();
        files.sort();
        let file_set: BTreeSet<&RepoPath> = files.iter().collect();
        let rels: Vec<SelectedRelationship> = selected_relationships
            .iter()
            .filter(|r| file_set.contains(&r.file_a) && file_set.contains(&r.file_b))
            .cloned()
            .collect();
        for r in &rels {
            covered_rels.insert((r.file_a.clone(), r.file_b.clone(), reason_ord(r.reason)));
        }
        let has_selected_file = files.iter().any(|f| selected_file_set.contains(f));
        if has_selected_file || !rels.is_empty() {
            out.push(SelectedChangeGroup {
                group_id: g.group_id,
                files,
                relationships: rels,
                evidence_category: EvidenceCategory::HeuristicGrouping,
            });
        }
    }

    // Preserve any upstream relationship not assigned to an explicit group so
    // `selected_groups` and `evidence_decisions` never silently diverge.
    let ungrouped: Vec<SelectedRelationship> = selected_relationships
        .iter()
        .filter(|r| {
            !covered_rels.contains(&(r.file_a.clone(), r.file_b.clone(), reason_ord(r.reason)))
        })
        .cloned()
        .collect();
    if !ungrouped.is_empty() {
        let mut files: BTreeSet<RepoPath> = BTreeSet::new();
        for r in &ungrouped {
            files.insert(r.file_a.clone());
            files.insert(r.file_b.clone());
        }
        let next_group_id = out.iter().map(|g| g.group_id + 1).max().unwrap_or(0);
        out.push(SelectedChangeGroup {
            group_id: next_group_id,
            files: files.into_iter().collect(),
            relationships: ungrouped,
            evidence_category: EvidenceCategory::HeuristicGrouping,
        });
    }
    out
}

fn build_numbered_lines(hunk: &DiffHunk) -> Vec<SelectedDiffLine> {
    let mut old_line = hunk.old_range.start;
    let mut new_line = hunk.new_range.start;
    let mut out = Vec::with_capacity(hunk.lines.len());

    for (idx, line) in hunk.lines.iter().enumerate() {
        let (old_no, new_no) = match line.kind {
            DiffLineKind::Context => {
                let pair = (Some(old_line), Some(new_line));
                old_line += 1;
                new_line += 1;
                pair
            }
            DiffLineKind::Removed => {
                let pair = (Some(old_line), None);
                old_line += 1;
                pair
            }
            DiffLineKind::Added => {
                let pair = (None, Some(new_line));
                new_line += 1;
                pair
            }
            DiffLineKind::NoNewlineMarker => (None, None),
        };
        let has_non_utf8 = std::str::from_utf8(&line.bytes).is_err();
        out.push(SelectedDiffLine {
            original_line_index: idx,
            kind: line.kind,
            old_line_no: old_no,
            new_line_no: new_no,
            bytes: line.bytes.clone(),
            has_non_utf8,
        });
    }
    out
}

fn build_complete_selected_hunk(
    fp: &crate::git::SnapshotFingerprint,
    hunk: &DiffHunk,
) -> SelectedHunk {
    let lines = build_numbered_lines(hunk);
    let total = lines.len();
    SelectedHunk {
        snapshot_fingerprint: fp.clone(),
        file_path: hunk.provenance.file_path.clone(),
        hunk_index: hunk.provenance.hunk_index,
        header: hunk.header.clone(),
        original_old_range: hunk.old_range,
        original_new_range: hunk.new_range,
        included_old_range: hunk.old_range,
        included_new_range: hunk.new_range,
        original_line_count: total,
        included_line_count: total,
        is_partial: false,
        omitted_ranges: Vec::new(),
        lines,
        evidence_category: EvidenceCategory::DirectDiff,
    }
}

fn is_public_api_signature(signature: &str) -> bool {
    let s = signature.trim_start();
    s.starts_with("pub ")
        || s.starts_with("pub(")
        || s.starts_with("export ")
        || s.starts_with("class ")
        || s.starts_with("interface ")
}

fn summarize_file_structural_evidence(
    fa: Option<&FileStructuralAnalysis>,
) -> (bool, usize, Vec<String>, Vec<String>) {
    let Some(analysis) = fa else {
        return (false, 0, Vec::new(), Vec::new());
    };

    let mut seen: BTreeSet<(u8, &str, u64)> = BTreeSet::new();
    let mut changed: Vec<(bool, &str, SymbolKind, u64)> = Vec::new();
    let mut any_pub = false;
    for assoc in &analysis.hunk_associations {
        let key = (
            side_ord(assoc.side),
            assoc.symbol_name.as_str(),
            assoc.symbol_range.start_line,
        );
        if !seen.insert(key) {
            continue;
        }
        let is_pub = analysis
            .symbols
            .iter()
            .find(|s| {
                s.side == assoc.side
                    && s.name == assoc.symbol_name
                    && s.range.start_line == assoc.symbol_range.start_line
            })
            .is_some_and(|s| is_public_api_signature(&s.signature));
        if is_pub {
            any_pub = true;
        }
        changed.push((
            is_pub,
            assoc.symbol_name.as_str(),
            assoc.symbol_kind,
            assoc.symbol_range.start_line,
        ));
    }

    changed.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.1.cmp(b.1))
    });
    let total_changed = changed.len();
    let top_changed_symbols: Vec<String> = changed
        .into_iter()
        .take(4)
        .map(|(_, name, kind, _)| {
            let k = match kind {
                SymbolKind::Function => "fn",
                SymbolKind::Method => "method",
                SymbolKind::Class => "class",
                SymbolKind::Struct => "struct",
                SymbolKind::Enum => "enum",
                SymbolKind::Trait => "trait",
                SymbolKind::Interface => "iface",
                SymbolKind::TypeAlias => "type",
                SymbolKind::Module => "mod",
                SymbolKind::Constant => "const",
                SymbolKind::Variable => "var",
            };
            format!("{k} {name}")
        })
        .collect();

    let mut key_imports = Vec::new();
    for imp in &analysis.imports {
        let m = imp.module_path.trim();
        if !m.is_empty() && !key_imports.iter().any(|existing: &String| existing == m) {
            key_imports.push(m.to_string());
            if key_imports.len() == 2 {
                break;
            }
        }
    }

    (any_pub, total_changed, top_changed_symbols, key_imports)
}

fn is_config_or_migration(path: &RepoPath) -> bool {
    let raw = String::from_utf8_lossy(path.as_bytes()).to_ascii_lowercase();
    let name = raw.rsplit('/').next().unwrap_or(&raw);
    raw.contains("migrations/")
        || name.ends_with(".sql")
        || matches!(
            name,
            "cargo.toml"
                | "pyproject.toml"
                | "package.json"
                | "tsconfig.json"
                | "docker-compose.yml"
                | "dockerfile"
        )
        || name.ends_with(".toml")
}

fn file_dir_key(path: &RepoPath) -> String {
    let raw = String::from_utf8_lossy(path.as_bytes());
    match raw.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => "<root>".to_string(),
    }
}

fn rank_hunk_candidates_for_coverage(
    candidates: &mut Vec<HunkCandidate<'_>>,
    file_diffs: &BTreeMap<&RepoPath, &ParsedFileDiff>,
    paired_test_files: &BTreeSet<RepoPath>,
    changed_sym_counts: &BTreeMap<RepoPath, (usize, bool)>,
) {
    let mut buckets: BTreeMap<(EvidencePriority, u8, String), Vec<HunkCandidate<'_>>> =
        BTreeMap::new();
    for cand in candidates.drain(..) {
        let key = (
            cand.priority,
            file_content_rank(&cand.file_path),
            file_dir_key(&cand.file_path),
        );
        buckets.entry(key).or_default().push(cand);
    }

    let mut tier_dirs: BTreeMap<(EvidencePriority, u8), Vec<Vec<HunkCandidate<'_>>>> =
        BTreeMap::new();
    for ((prio, tier, _dir), mut list) in buckets {
        list.sort_by(|a, b| {
            let impact = |c: &HunkCandidate<'_>| {
                let fd = file_diffs.get(&c.file_path);
                let del_or_ren = fd.is_some_and(|f| {
                    matches!(f.change.status, FileStatus::Deleted | FileStatus::Renamed)
                });
                let cfg_or_mig = is_config_or_migration(&c.file_path);
                let (sym_cnt, is_pub) = changed_sym_counts
                    .get(&c.file_path)
                    .copied()
                    .unwrap_or((0, false));
                let paired = paired_test_files.contains(&c.file_path);
                let mag = fd
                    .map(|f| f.change.additions.unwrap_or(0) + f.change.deletions.unwrap_or(0))
                    .unwrap_or(0);
                (del_or_ren, cfg_or_mig, is_pub, paired, sym_cnt, mag)
            };
            impact(b)
                .cmp(&impact(a))
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.hunk_index.cmp(&b.hunk_index))
        });
        tier_dirs.entry((prio, tier)).or_default().push(list);
    }

    for (_tier_key, mut dirs) in tier_dirs {
        while dirs.iter().any(|d| !d.is_empty()) {
            for dir_list in &mut dirs {
                if !dir_list.is_empty() {
                    candidates.push(dir_list.remove(0));
                }
            }
        }
    }
}

fn interleave_symbols_by_file(candidates: &mut Vec<SymbolCandidate>) {
    let mut by_prio_file: BTreeMap<(EvidencePriority, RepoPath), Vec<SymbolCandidate>> =
        BTreeMap::new();
    for cand in candidates.drain(..) {
        by_prio_file
            .entry((cand.priority, cand.symbol.file_path.clone()))
            .or_default()
            .push(cand);
    }

    let mut by_prio: BTreeMap<EvidencePriority, Vec<Vec<SymbolCandidate>>> = BTreeMap::new();
    for ((prio, _file), list) in by_prio_file {
        by_prio.entry(prio).or_default().push(list);
    }

    for (_prio, mut file_lists) in by_prio {
        loop {
            let mut any = false;
            for list in &mut file_lists {
                if !list.is_empty() {
                    candidates.push(list.remove(0));
                    any = true;
                }
            }
            if !any {
                break;
            }
        }
    }
}

fn apply_manifest_summary_budget(
    manifest: &mut ManifestSummary,
    available_tokens: u64,
    max_serialized_bytes: usize,
) {
    // Under tight budgets, keep only minimal staged inventory in the manifest so
    // direct diff evidence retains protected headroom.
    if available_tokens < 2_400 || max_serialized_bytes < 10_000 {
        for entry in &mut manifest.entries {
            entry.top_changed_symbols.clear();
            entry.key_imports.clear();
        }
        return;
    }

    // Cap optional structural-digest overhead in the manifest to <= 20% of available
    // evidence budget, prioritizing deletions/renames, public API changes, and larger diffs.
    let cap_bytes =
        (max_serialized_bytes / 5).min((available_tokens as usize).saturating_mul(4) / 5);
    let mut order: Vec<usize> = (0..manifest.entries.len()).collect();
    order.sort_by(|&a, &b| {
        let ea = &manifest.entries[a];
        let eb = &manifest.entries[b];
        let score = |e: &ManifestSummaryEntry| {
            let del_ren = matches!(e.status, FileStatus::Deleted | FileStatus::Renamed);
            let cfg = is_config_or_migration(&e.path);
            let mag = e.additions.unwrap_or(0) + e.deletions.unwrap_or(0);
            (
                del_ren,
                cfg,
                e.is_public_api_change,
                e.changed_symbol_count,
                mag,
            )
        };
        score(eb)
            .cmp(&score(ea))
            .then_with(|| ea.path.cmp(&eb.path))
    });

    let mut used = 0usize;
    for idx in order {
        let entry = &mut manifest.entries[idx];
        let sym_bytes: usize = entry.top_changed_symbols.iter().map(|s| s.len() + 2).sum();
        let imp_bytes: usize = entry.key_imports.iter().map(|s| s.len() + 2).sum();
        let cost = sym_bytes + imp_bytes + if sym_bytes + imp_bytes > 0 { 16 } else { 0 };
        if used.saturating_add(cost) <= cap_bytes {
            used += cost;
        } else {
            entry.top_changed_symbols.clear();
            entry.key_imports.clear();
        }
    }
}

fn file_content_rank(path: &RepoPath) -> u8 {
    let raw = String::from_utf8_lossy(path.as_bytes());
    let lower = raw.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if matches!(
        file_name,
        "cargo.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lockb"
            | "bun.lock"
            | "poetry.lock"
            | "uv.lock"
            | "pipfile.lock"
            | "gemfile.lock"
            | "composer.lock"
            | "go.sum"
            | "flake.lock"
    ) {
        return 2;
    }
    if lower.starts_with("docs/")
        || file_name.ends_with(".md")
        || file_name.ends_with(".rst")
        || file_name.ends_with(".txt")
        || file_name.ends_with(".adoc")
    {
        return 1;
    }
    0
}

fn build_partial_hunk(
    fp: &crate::git::SnapshotFingerprint,
    hunk: &DiffHunk,
    rem_bytes: usize,
    rem_tokens: u64,
    estimator: &dyn TokenEstimator,
) -> Option<(SelectedHunk, usize, u64)> {
    let numbered = build_numbered_lines(hunk);
    if numbered.is_empty() {
        return None;
    }

    // Reserve enough bytes for an explicit partial-hunk header disclosing omitted ranges.
    let partial_header_reserve_bytes = 220usize;
    let partial_header_reserve_tokens =
        approx_tokens_for_bytes_len(partial_header_reserve_bytes, estimator);
    if rem_bytes <= partial_header_reserve_bytes || rem_tokens <= partial_header_reserve_tokens {
        return None;
    }

    // Start at the first changed line (Added/Removed) so tiny budgets capture actual edits.
    let start_idx = numbered
        .iter()
        .position(|l| matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed))
        .unwrap_or(0);

    let mut cur_bytes = partial_header_reserve_bytes;
    let mut cur_tokens = partial_header_reserve_tokens;
    let mut end_idx = start_idx;

    while end_idx < numbered.len() {
        let lb = rendered_diff_line_bytes(&numbered[end_idx]);
        let lt = rendered_diff_line_tokens(&numbered[end_idx], estimator);
        if cur_bytes.saturating_add(lb) > rem_bytes || cur_tokens.saturating_add(lt) > rem_tokens {
            break;
        }
        cur_bytes += lb;
        cur_tokens += lt;
        end_idx += 1;
    }

    if end_idx == start_idx {
        return None;
    }

    let selected_lines = numbered[start_idx..end_idx].to_vec();
    let is_partial = start_idx > 0 || end_idx < numbered.len();
    let mut omitted_ranges = Vec::new();
    if start_idx > 0 {
        omitted_ranges.push(make_omitted_slice(&numbered, 0, start_idx));
    }
    if end_idx < numbered.len() {
        omitted_ranges.push(make_omitted_slice(&numbered, end_idx, numbered.len()));
    }

    let (included_old_range, included_new_range) = compute_included_ranges(&selected_lines, hunk);
    let partial = SelectedHunk {
        snapshot_fingerprint: fp.clone(),
        file_path: hunk.provenance.file_path.clone(),
        hunk_index: hunk.provenance.hunk_index,
        header: hunk.header.clone(),
        original_old_range: hunk.old_range,
        original_new_range: hunk.new_range,
        included_old_range,
        included_new_range,
        original_line_count: numbered.len(),
        included_line_count: selected_lines.len(),
        is_partial,
        omitted_ranges,
        lines: selected_lines,
        evidence_category: if is_partial {
            EvidenceCategory::PartialDiff
        } else {
            EvidenceCategory::DirectDiff
        },
    };
    Some((partial, cur_bytes, cur_tokens))
}

fn make_omitted_slice(lines: &[SelectedDiffLine], start: usize, end: usize) -> OmittedLineSlice {
    let slice = &lines[start..end];
    let old_nums: Vec<u64> = slice.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = slice.iter().filter_map(|l| l.new_line_no).collect();
    OmittedLineSlice {
        start_line_index: start,
        end_line_index: end,
        line_count: end - start,
        old_line_start: old_nums.first().copied(),
        old_line_end: old_nums.last().copied(),
        new_line_start: new_nums.first().copied(),
        new_line_end: new_nums.last().copied(),
    }
}

fn compute_included_ranges(lines: &[SelectedDiffLine], hunk: &DiffHunk) -> (LineRange, LineRange) {
    let old_nums: Vec<u64> = lines.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = lines.iter().filter_map(|l| l.new_line_no).collect();
    let old_range = match (old_nums.first(), old_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: hunk.old_range.start,
            count: 0,
        },
    };
    let new_range = match (new_nums.first(), new_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: hunk.new_range.start,
            count: 0,
        },
    };
    (old_range, new_range)
}

fn recompute_stats_and_manifest_flags(pkg: &mut ContextPackage) {
    let mut complete_hunks = 0usize;
    let mut partial_hunks = 0usize;
    let mut selected_symbols = 0usize;
    let mut selected_imports = 0usize;
    let mut selected_file_paths: BTreeSet<&RepoPath> = BTreeSet::new();

    for f in &pkg.selected_files {
        selected_file_paths.insert(&f.file_path);
        for h in &f.hunks {
            if h.is_partial {
                partial_hunks += 1;
            } else {
                complete_hunks += 1;
            }
        }
        selected_symbols += f.symbols.len();
        selected_imports += f.imports.len();
    }

    let mut rel_set: BTreeSet<(RepoPath, RepoPath, u8)> = BTreeSet::new();
    for g in &pkg.selected_groups {
        for r in &g.relationships {
            rel_set.insert((r.file_a.clone(), r.file_b.clone(), reason_ord(r.reason)));
        }
    }
    let selected_relationships = rel_set.len();

    for entry in &mut pkg.manifest_summary.entries {
        entry.detailed_evidence_included = selected_file_paths.contains(&entry.path);
    }

    pkg.stats.selected_file_count = pkg.selected_files.len();
    pkg.stats.omitted_file_count = pkg
        .stats
        .total_manifest_files
        .saturating_sub(pkg.stats.selected_file_count);
    pkg.stats.complete_hunks = complete_hunks;
    pkg.stats.partial_hunks = partial_hunks;
    pkg.stats.omitted_hunks = pkg
        .stats
        .total_hunks
        .saturating_sub(complete_hunks + partial_hunks);
    pkg.stats.selected_symbols = selected_symbols;
    pkg.stats.omitted_symbols = pkg
        .stats
        .total_changed_symbols
        .saturating_sub(selected_symbols);
    pkg.stats.selected_imports = selected_imports;
    pkg.stats.omitted_imports = pkg.stats.total_imports.saturating_sub(selected_imports);
    pkg.stats.selected_relationships = selected_relationships;
    pkg.stats.omitted_relationships = pkg
        .stats
        .total_relationships
        .saturating_sub(selected_relationships);
    pkg.stats.selected_groups = pkg.selected_groups.len();
    pkg.stats.omitted_groups = pkg
        .stats
        .total_groups
        .saturating_sub(pkg.selected_groups.len());
}

/// Remove the single lowest-priority selected item to strictly enforce rendered budget ceilings.
fn trim_lowest_priority_item(
    pkg: &mut ContextPackage,
    reason: ExclusionReason,
    _estimator: &dyn TokenEstimator,
) -> bool {
    // 1. Trim lowest-priority relationship across groups.
    let mut worst_rel: Option<(usize, usize, EvidencePriority)> = None;
    for (gi, g) in pkg.selected_groups.iter().enumerate() {
        for (ri, r) in g.relationships.iter().enumerate() {
            let p = match r.reason {
                RelationshipReason::ImportDependency => EvidencePriority::ImportRelationship,
                RelationshipReason::TestImplementationPair => EvidencePriority::TestRelationship,
                RelationshipReason::SharedChangedSymbol => {
                    EvidencePriority::SupportingGroupRelationship
                }
                RelationshipReason::SharedModuleDirectory => EvidencePriority::ContextualMetadata,
            };
            if worst_rel.is_none_or(|(_, _, wp)| p >= wp) {
                worst_rel = Some((gi, ri, p));
            }
        }
    }
    if let Some((gi, ri, _)) = worst_rel {
        let removed = pkg.selected_groups[gi].relationships.remove(ri);
        mark_relationship_omitted(&mut pkg.evidence_decisions, &removed, reason);
        return true;
    }

    // 2. Trim singleton/relationship-less group entries if present.
    if let Some(removed_group) = pkg.selected_groups.pop() {
        push_decision(
            &mut pkg.evidence_decisions,
            &pkg.snapshot_identity.fingerprint,
            EvidenceUnitKind::ChangeGroup,
            EvidenceCategory::HeuristicGrouping,
            EvidencePriority::ContextualMetadata,
            None,
            None,
            None,
            None,
            Some(removed_group.group_id),
            None,
            None,
            None,
            DecisionOutcome::Omitted,
            Some(reason),
            0,
            0,
            "change group header trimmed to enforce rendered budget".to_string(),
        );
        return true;
    }

    // 3. Trim last import declaration.
    for file in pkg.selected_files.iter_mut().rev() {
        if let Some(imp) = file.imports.pop() {
            mark_import_omitted(&mut pkg.evidence_decisions, &imp, reason);
            return true;
        }
    }

    // 4. Trim last changed symbol.
    for file in pkg.selected_files.iter_mut().rev() {
        if let Some(sym) = file.symbols.pop() {
            mark_symbol_omitted(&mut pkg.evidence_decisions, &sym, reason);
            return true;
        }
    }

    // 5. Trim last hunk (shrink by dropping trailing line if >1 line? Or drop entire last hunk).
    for file in pkg.selected_files.iter_mut().rev() {
        if let Some(hunk) = file.hunks.last_mut()
            && hunk.lines.len() > 1
        {
            let removed_line = hunk.lines.pop().expect("checked non-empty");
            hunk.included_line_count = hunk.lines.len();
            hunk.is_partial = true;
            let orig_end = hunk.original_line_count;
            let slice_start = removed_line.original_line_index;
            if let Some(last_omitted) = hunk.omitted_ranges.last_mut()
                && last_omitted.end_line_index == orig_end
                && last_omitted.start_line_index == slice_start + 1
            {
                last_omitted.start_line_index = slice_start;
                last_omitted.line_count += 1;
                if let Some(o) = removed_line.old_line_no {
                    last_omitted.old_line_start = Some(o);
                    last_omitted.old_line_end = last_omitted.old_line_end.or(Some(o));
                }
                if let Some(n) = removed_line.new_line_no {
                    last_omitted.new_line_start = Some(n);
                    last_omitted.new_line_end = last_omitted.new_line_end.or(Some(n));
                }
            } else {
                hunk.omitted_ranges.push(OmittedLineSlice {
                    start_line_index: slice_start,
                    end_line_index: slice_start + 1,
                    line_count: 1,
                    old_line_start: removed_line.old_line_no,
                    old_line_end: removed_line.old_line_no,
                    new_line_start: removed_line.new_line_no,
                    new_line_end: removed_line.new_line_no,
                });
            }
            let (old_r, new_r) = compute_included_ranges_from_lines(
                &hunk.lines,
                hunk.original_old_range.start,
                hunk.original_new_range.start,
            );
            hunk.included_old_range = old_r;
            hunk.included_new_range = new_r;
            mark_hunk_partial(&mut pkg.evidence_decisions, hunk);
            return true;
        }
        if let Some(hunk) = file.hunks.pop() {
            mark_hunk_omitted(&mut pkg.evidence_decisions, &hunk, reason);
            if file.hunks.is_empty() && file.total_hunks_in_file > 0 {
                let fp_path = file.file_path.clone();
                pkg.selected_files.retain(|f| f.file_path != fp_path);
            }
            return true;
        }
    }

    // 6. Trim last non-hunk file context.
    if let Some(removed_file) = pkg.selected_files.pop() {
        for d in &mut pkg.evidence_decisions {
            if d.unit_kind == EvidenceUnitKind::FileDirectMetadata
                && d.file_path.as_ref() == Some(&removed_file.file_path)
            {
                d.outcome = DecisionOutcome::Omitted;
                d.exclusion_reason = Some(reason);
                d.detail = "trimmed during final rendered budget verification".to_string();
            }
        }
        return true;
    }

    false
}

fn compute_included_ranges_from_lines(
    lines: &[SelectedDiffLine],
    fallback_old: u64,
    fallback_new: u64,
) -> (LineRange, LineRange) {
    let old_nums: Vec<u64> = lines.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = lines.iter().filter_map(|l| l.new_line_no).collect();
    let old_r = match (old_nums.first(), old_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: fallback_old,
            count: 0,
        },
    };
    let new_r = match (new_nums.first(), new_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: fallback_new,
            count: 0,
        },
    };
    (old_r, new_r)
}

fn mark_relationship_omitted(
    decisions: &mut [EvidenceDecision],
    rel: &SelectedRelationship,
    reason: ExclusionReason,
) {
    for d in decisions {
        if d.unit_kind == EvidenceUnitKind::FileRelationship
            && d.outcome != DecisionOutcome::Omitted
            && d.file_path.as_ref() == Some(&rel.file_a)
            && d.secondary_path.as_ref() == Some(&rel.file_b)
        {
            d.outcome = DecisionOutcome::Omitted;
            d.exclusion_reason = Some(reason);
            d.detail = "trimmed during final rendered budget verification".to_string();
            return;
        }
    }
}

fn mark_import_omitted(
    decisions: &mut [EvidenceDecision],
    imp: &SelectedImport,
    reason: ExclusionReason,
) {
    for d in decisions {
        if d.unit_kind == EvidenceUnitKind::ImportDeclaration
            && d.outcome != DecisionOutcome::Omitted
            && d.file_path.as_ref() == Some(&imp.file_path)
            && d.blob_oid.as_ref() == Some(&imp.blob_oid)
            && d.source_range == Some(imp.range)
        {
            d.outcome = DecisionOutcome::Omitted;
            d.exclusion_reason = Some(reason);
            d.detail = "trimmed during final rendered budget verification".to_string();
            return;
        }
    }
}

fn mark_symbol_omitted(
    decisions: &mut [EvidenceDecision],
    sym: &SelectedSymbol,
    reason: ExclusionReason,
) {
    for d in decisions {
        if d.unit_kind == EvidenceUnitKind::ChangedSymbol
            && d.outcome != DecisionOutcome::Omitted
            && d.file_path.as_ref() == Some(&sym.file_path)
            && d.symbol_name.as_deref() == Some(sym.name.as_str())
            && d.source_range == Some(sym.range)
        {
            d.outcome = DecisionOutcome::Omitted;
            d.exclusion_reason = Some(reason);
            d.detail = "trimmed during final rendered budget verification".to_string();
            return;
        }
    }
}

fn mark_hunk_partial(decisions: &mut [EvidenceDecision], hunk: &SelectedHunk) {
    for d in decisions {
        if d.unit_kind == EvidenceUnitKind::DiffHunk
            && d.outcome == DecisionOutcome::Included
            && d.file_path.as_ref() == Some(&hunk.file_path)
            && d.hunk_index == Some(hunk.hunk_index)
        {
            d.outcome = DecisionOutcome::IncludedPartial;
            d.detail = format!(
                "shrunk to partial hunk ({}/{} lines) during final budget verification",
                hunk.included_line_count, hunk.original_line_count
            );
            return;
        }
    }
}

fn mark_hunk_omitted(
    decisions: &mut [EvidenceDecision],
    hunk: &SelectedHunk,
    reason: ExclusionReason,
) {
    for d in decisions {
        if d.unit_kind == EvidenceUnitKind::DiffHunk
            && d.outcome != DecisionOutcome::Omitted
            && d.file_path.as_ref() == Some(&hunk.file_path)
            && d.hunk_index == Some(hunk.hunk_index)
        {
            d.outcome = DecisionOutcome::Omitted;
            d.exclusion_reason = Some(reason);
            d.detail = "trimmed during final rendered budget verification".to_string();
            return;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_decision(
    decisions: &mut Vec<EvidenceDecision>,
    fp: &crate::git::SnapshotFingerprint,
    unit_kind: EvidenceUnitKind,
    evidence_category: EvidenceCategory,
    priority: EvidencePriority,
    file_path: Option<RepoPath>,
    secondary_path: Option<RepoPath>,
    hunk_index: Option<usize>,
    symbol_name: Option<String>,
    group_id: Option<usize>,
    source_side: Option<SourceSide>,
    blob_oid: Option<ObjectId>,
    source_range: Option<SourceRange>,
    outcome: DecisionOutcome,
    exclusion_reason: Option<ExclusionReason>,
    estimated_tokens: u64,
    estimated_bytes: usize,
    detail: String,
) {
    decisions.push(EvidenceDecision {
        snapshot_fingerprint: fp.clone(),
        unit_kind,
        evidence_category,
        priority,
        file_path,
        secondary_path,
        hunk_index,
        symbol_name,
        group_id,
        source_side,
        blob_oid,
        source_range,
        outcome,
        exclusion_reason,
        estimated_tokens,
        estimated_bytes,
        detail,
    });
}

fn estimate_file_header_bytes(
    status: FileStatus,
    path: &RepoPath,
    old_path: Option<&RepoPath>,
    _evidence_kind: DiffEvidenceKind,
    language: Language,
    total_hunks: usize,
) -> usize {
    let rename_len = old_path.map(|p| format_repo_path(p).len() + 4).unwrap_or(0);
    // Conservative line length matching renderer `write_file_header`.
    32 + status.as_code().len()
        + format_repo_path(path).len()
        + rename_len
        + language.as_str().len()
        + total_hunks.to_string().len() * 2
}

fn estimate_hunk_bytes(hunk_index: usize, hunk: &DiffHunk) -> usize {
    let header_len = 24 + hunk_index.to_string().len() + hunk.header.len();
    let lines_len: usize = hunk
        .lines
        .iter()
        .map(|l| {
            let non_utf8_extra = if std::str::from_utf8(&l.bytes).is_err() {
                11
            } else {
                0
            };
            4 + l.bytes.len() + non_utf8_extra
        })
        .sum();
    header_len + lines_len
}

fn estimate_hunk_tokens(hunk_index: usize, hunk: &DiffHunk, estimator: &dyn TokenEstimator) -> u64 {
    let mut tokens = estimator.estimate_text(&format!("  [hunk #{} | ", hunk_index))
        + estimator.estimate_bytes(&hunk.header)
        + 1;
    for l in &hunk.lines {
        tokens += estimator.estimate_bytes(&l.bytes) + 1;
    }
    tokens
}

fn rendered_diff_line_bytes(line: &SelectedDiffLine) -> usize {
    let text = String::from_utf8_lossy(&line.bytes);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    let extra = if line.has_non_utf8 { 11 } else { 0 };
    4 + trimmed.len() + extra
}

fn rendered_diff_line_tokens(line: &SelectedDiffLine, estimator: &dyn TokenEstimator) -> u64 {
    let text = String::from_utf8_lossy(&line.bytes);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    estimator.estimate_text(trimmed) + 1
}

fn estimate_symbol_bytes(sym: &SelectedSymbol) -> usize {
    64 + format_repo_path(&sym.file_path).len()
        + sym.name.len()
        + sym.parent.as_deref().map(|p| p.len() + 2).unwrap_or(0)
        + sym.signature.len()
        + sym.matched_hunk_indices.len() * 4
}

fn estimate_import_bytes(imp: &SelectedImport) -> usize {
    56 + format_repo_path(&imp.file_path).len() + imp.raw_statement.len()
}

fn estimate_relationship_bytes(rel: &SelectedRelationship) -> usize {
    72 + format_repo_path(&rel.file_a).len()
        + format_repo_path(&rel.file_b).len()
        + rel.evidence.iter().map(|e| e.len() + 2).sum::<usize>()
}

fn approx_tokens_for_bytes_len(byte_len: usize, estimator: &dyn TokenEstimator) -> u64 {
    // Use estimator on a synthetic ASCII buffer of equivalent length so custom estimators apply.
    let s = "x".repeat(byte_len);
    estimator.estimate_text(&s)
}

fn side_ord(side: SourceSide) -> u8 {
    match side {
        SourceSide::Old => 0,
        SourceSide::New => 1,
    }
}

fn symbol_kind_ord(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function => 0,
        SymbolKind::Method => 1,
        SymbolKind::Class => 2,
        SymbolKind::Struct => 3,
        SymbolKind::Enum => 4,
        SymbolKind::Trait => 5,
        SymbolKind::Interface => 6,
        SymbolKind::TypeAlias => 7,
        SymbolKind::Module => 8,
        SymbolKind::Constant => 9,
        SymbolKind::Variable => 10,
    }
}

fn reason_ord(reason: RelationshipReason) -> u8 {
    match reason {
        RelationshipReason::ImportDependency => 0,
        RelationshipReason::TestImplementationPair => 1,
        RelationshipReason::SharedChangedSymbol => 2,
        RelationshipReason::SharedModuleDirectory => 3,
    }
}
