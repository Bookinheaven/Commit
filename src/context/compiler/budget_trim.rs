//! Token/byte cost accounting, omission decision recording, size estimation, and iterative trimming.

use crate::analysis::{EvidenceCategory, Language, RelationshipReason, SourceRange, SourceSide};
use crate::context::budget::{ContextCost, PreliminaryBudget, TokenEstimator};
use crate::context::model::{
    ContextPackage, DecisionOutcome, EvidenceDecision, EvidencePriority, EvidenceUnitKind,
    ExclusionReason, OmittedLineSlice, SelectedDiffLine, SelectedHunk, SelectedImport,
    SelectedRelationship, SelectedSymbol,
};
use crate::context::renderer::{file_content_rank, format_repo_path};
use crate::diff::{DiffEvidenceKind, DiffHunk, DiffLineKind};
use crate::git::{FileStatus, ObjectId, RepoPath};
use std::collections::BTreeSet;

use super::candidates::reason_ord;
use super::hunk_selection::{compute_included_ranges_from_lines, is_substantive_diff_line};

pub(super) fn empty_cost(
    budget: &PreliminaryBudget,
    estimator: &dyn TokenEstimator,
) -> ContextCost {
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

pub(super) fn finalized_cost(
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

pub(super) fn recompute_stats_and_manifest_flags(pkg: &mut ContextPackage) {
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
pub(super) fn trim_lowest_priority_item(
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

    // 5. Trim last hunk (shrink by dropping trailing line if >1 substantive line remains; otherwise drop whole hunk).
    for file in pkg.selected_files.iter_mut().rev() {
        let is_doc = file_content_rank(&file.file_path) == 1;
        if let Some(hunk) = file.hunks.last_mut()
            && hunk.lines.len() > 1
            && hunk.lines[..hunk.lines.len() - 1].iter().any(|l| {
                matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed)
                    && is_substantive_diff_line(&l.bytes, is_doc)
            })
        {
            let removed_line = hunk.lines.pop().expect("checked non-empty");
            hunk.included_line_count = hunk.lines.len();
            hunk.is_partial = true;
            hunk.evidence_category = EvidenceCategory::PartialDiff;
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

pub(super) fn mark_relationship_omitted(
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

pub(super) fn mark_import_omitted(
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

pub(super) fn mark_symbol_omitted(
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

pub(super) fn mark_hunk_partial(decisions: &mut [EvidenceDecision], hunk: &SelectedHunk) {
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

pub(super) fn mark_hunk_omitted(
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
pub(super) fn push_decision(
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

pub(super) fn estimate_file_header_bytes(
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

pub(super) fn estimate_hunk_bytes(hunk_index: usize, hunk: &DiffHunk) -> usize {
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

pub(super) fn estimate_hunk_tokens(
    hunk_index: usize,
    hunk: &DiffHunk,
    estimator: &dyn TokenEstimator,
) -> u64 {
    let mut tokens = estimator.estimate_text(&format!("  [hunk #{} | ", hunk_index))
        + estimator.estimate_bytes(&hunk.header)
        + 1;
    for l in &hunk.lines {
        tokens += estimator.estimate_bytes(&l.bytes) + 1;
    }
    tokens
}

pub(super) fn rendered_diff_line_bytes(line: &SelectedDiffLine) -> usize {
    let text = String::from_utf8_lossy(&line.bytes);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    let extra = if line.has_non_utf8 { 11 } else { 0 };
    4 + trimmed.len() + extra
}

pub(super) fn rendered_diff_line_tokens(
    line: &SelectedDiffLine,
    estimator: &dyn TokenEstimator,
) -> u64 {
    let text = String::from_utf8_lossy(&line.bytes);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    estimator.estimate_text(trimmed) + 1
}

pub(super) fn estimate_symbol_bytes(sym: &SelectedSymbol) -> usize {
    64 + format_repo_path(&sym.file_path).len()
        + sym.name.len()
        + sym.parent.as_deref().map(|p| p.len() + 2).unwrap_or(0)
        + sym.signature.len()
        + sym.matched_hunk_indices.len() * 4
}

pub(super) fn estimate_import_bytes(imp: &SelectedImport) -> usize {
    56 + format_repo_path(&imp.file_path).len() + imp.raw_statement.len()
}

pub(super) fn estimate_relationship_bytes(rel: &SelectedRelationship) -> usize {
    72 + format_repo_path(&rel.file_a).len()
        + format_repo_path(&rel.file_b).len()
        + rel.evidence.iter().map(|e| e.len() + 2).sum::<usize>()
}

pub(super) fn approx_tokens_for_bytes_len(byte_len: usize, estimator: &dyn TokenEstimator) -> u64 {
    // Use estimator on a synthetic ASCII buffer of equivalent length so custom estimators apply.
    let s = "x".repeat(byte_len);
    estimator.estimate_text(&s)
}
