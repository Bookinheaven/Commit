//! Partition-aware slicing of snapshots, parsed diffs, and AST analysis, plus file aggregation.
//!
//! Preserves exact hunk indices and provenance when oversized files are split across
//! sub-file partitions and re-aggregates validated partition summaries before synthesis.

use crate::analysis::ParserStatus;
use crate::git::{RepositorySnapshot, StagedFileManifest};
use crate::hierarchical::model::{AnalysisUnit, AnalysisUnitPlan, ChangeGroupSummary};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn slice_snapshot(
    full: &RepositorySnapshot,
    keep: &BTreeSet<&crate::git::RepoPath>,
) -> RepositorySnapshot {
    let entries: Vec<_> = full
        .manifest
        .entries
        .iter()
        .filter(|e| keep.contains(&e.path))
        .cloned()
        .collect();
    let total_additions = entries.iter().map(|e| e.additions.unwrap_or(0)).sum();
    let total_deletions = entries.iter().map(|e| e.deletions.unwrap_or(0)).sum();
    RepositorySnapshot {
        repo_root: full.repo_root.clone(),
        git_dir: full.git_dir.clone(),
        head_state: full.head_state.clone(),
        manifest: StagedFileManifest {
            entries,
            total_additions,
            total_deletions,
        },
        staged_diff: crate::diff::DiffStorage::InMemory(Vec::new()),
        fingerprint: full.fingerprint.clone(),
    }
}

pub(crate) fn slice_parsed_diff_for_partition(
    full: &crate::diff::ParsedStagedDiff,
    keep: &BTreeSet<&crate::git::RepoPath>,
    partition: Option<&crate::hierarchical::model::SubFilePartition>,
) -> crate::diff::ParsedStagedDiff {
    let mut files = Vec::new();
    let mut raw_byte_len = 0u64;
    for f in &full.files {
        if !keep.contains(&f.change.path) {
            continue;
        }
        let mut fc = f.clone();
        if let Some(sp) = partition
            && sp.file_path == f.change.path
        {
            if let Some((s, e)) = sp.line_range
                && let Some(&target_hi) = sp.hunk_indices.first()
                && let Some(orig_hunk) = f.hunks.get(target_hi)
            {
                let mut h = orig_hunk.clone();
                let lo = s.min(h.lines.len());
                let hi = e.min(h.lines.len()).max(lo);
                h.lines = h.lines[lo..hi].to_vec();
                fc.hunks = vec![h];
            } else {
                let keep_h: BTreeSet<usize> = sp.hunk_indices.iter().copied().collect();
                fc.hunks = f
                    .hunks
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| keep_h.contains(i))
                    .map(|(_, h)| h.clone())
                    .collect();
            }
        }
        for h in &fc.hunks {
            raw_byte_len = raw_byte_len.saturating_add(
                h.lines
                    .iter()
                    .map(|l| l.bytes.len() as u64 + 2)
                    .sum::<u64>()
                    + 64,
            );
        }
        files.push(fc);
    }
    let total_hunks = files.iter().map(|f| f.hunks.len()).sum();
    crate::diff::ParsedStagedDiff {
        snapshot_fingerprint: full.snapshot_fingerprint.clone(),
        files,
        total_hunks,
        raw_byte_len,
        is_spooled: false,
    }
}

pub(crate) fn slice_analysis_for_partition(
    full: &crate::analysis::StructuralAnalysis,
    keep: &BTreeSet<&crate::git::RepoPath>,
    partition: Option<&crate::hierarchical::model::SubFilePartition>,
) -> crate::analysis::StructuralAnalysis {
    let mut files = Vec::new();
    for f in &full.files {
        if !keep.contains(&f.file_path) {
            continue;
        }
        let mut fc = f.clone();
        if let Some(sp) = partition
            && sp.file_path == f.file_path
        {
            if sp.part_index > 0 {
                // File-level imports are already included on partition 0 (`shared_context_note`).
                // Repeating all 30+ imports on every continuation slice bloats multi-part prompts
                // without adding new evidence.
                fc.imports.clear();
            }
            if sp.line_range.is_none() || sp.part_index == 0 {
                // Remap original hunk indices to local sliced indices while keeping imports on part 0.
                let remap: BTreeMap<usize, usize> = sp
                    .hunk_indices
                    .iter()
                    .enumerate()
                    .map(|(local, &orig)| (orig, local))
                    .collect();
                fc.hunk_associations = f
                    .hunk_associations
                    .iter()
                    .filter_map(|a| {
                        remap.get(&a.hunk_index).map(|&local_hi| {
                            let mut ac = a.clone();
                            ac.hunk_index = local_hi;
                            ac
                        })
                    })
                    .collect();
            } else {
                // For continuation `ContiguousLineRange` slices, file-level symbol associations
                // are already attached to partition 0; do not repeat them on every slice.
                fc.hunk_associations.clear();
            }
        }
        files.push(fc);
    }
    let all_relationships: Vec<_> = full
        .all_relationships
        .iter()
        .filter(|r| keep.contains(&r.file_a) && keep.contains(&r.file_b))
        .cloned()
        .collect();
    let ast_parsed_file_count = files
        .iter()
        .filter(|f| {
            matches!(
                f.parser_status,
                ParserStatus::Parsed | ParserStatus::PartialWithErrors
            )
        })
        .count();
    let unsupported_file_count = files
        .iter()
        .filter(|f| f.parser_status == ParserStatus::UnsupportedLanguage)
        .count();
    let direct_diff_file_count = files.len();
    crate::analysis::StructuralAnalysis {
        snapshot_fingerprint: full.snapshot_fingerprint.clone(),
        files,
        groups: Vec::new(),
        all_relationships,
        direct_diff_file_count,
        ast_parsed_file_count,
        unsupported_file_count,
    }
}

/// Deterministically aggregate multiple sub-file partition summaries belonging to the
/// same staged file into one coherent file-level [`ChangeGroupSummary`] before synthesis.
///
/// Deduplicates repeated changes from overlapping boundary context, preserves original
/// `evidence_ids`, `source_categories`, `implementation_anchors`, and `uncertainties`,
/// and leaves unpartitioned units untouched.
pub fn aggregate_file_partition_summaries(
    plan: &AnalysisUnitPlan,
    summaries: &BTreeMap<usize, ChangeGroupSummary>,
) -> (Vec<ChangeGroupSummary>, usize) {
    let mut file_parts: BTreeMap<crate::git::RepoPath, Vec<&ChangeGroupSummary>> = BTreeMap::new();
    let mut unit_by_id: BTreeMap<usize, &AnalysisUnit> = BTreeMap::new();
    for u in &plan.units {
        unit_by_id.insert(u.unit_id, u);
        if let Some(sp) = &u.sub_file_partition
            && let Some(sum) = summaries.get(&u.unit_id)
        {
            file_parts
                .entry(sp.file_path.clone())
                .or_default()
                .push(sum);
        }
    }

    let mut aggregated_files: BTreeSet<crate::git::RepoPath> = BTreeSet::new();
    let mut out = Vec::new();
    let mut aggregated_count = 0usize;

    for u in &plan.units {
        let Some(sum) = summaries.get(&u.unit_id) else {
            continue;
        };
        if let Some(sp) = &u.sub_file_partition {
            let parts = file_parts
                .get(&sp.file_path)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if parts.len() > 1 {
                if !aggregated_files.insert(sp.file_path.clone()) {
                    continue; // already emitted aggregated summary for this file
                }
                aggregated_count += 1;
                let mut seen_changes = BTreeSet::new();
                let mut changes = Vec::new();
                let mut seen_anchors = BTreeSet::new();
                let mut anchors = Vec::new();
                let mut seen_ev = BTreeSet::new();
                let mut evidence_ids = Vec::new();
                let mut cats = BTreeSet::new();
                let mut seen_unc = BTreeSet::new();
                let mut uncertainties = Vec::new();
                let mut purposes = Vec::new();
                let mut seen_p = BTreeSet::new();

                for p in parts {
                    let pt = p.group_purpose.trim();
                    if !pt.is_empty() && seen_p.insert(pt.to_ascii_lowercase()) {
                        purposes.push(pt.to_string());
                    }
                    for ch in &p.changes {
                        let key = ch.trim().to_ascii_lowercase();
                        if !key.is_empty() && seen_changes.insert(key) && changes.len() < 8 {
                            changes.push(ch.clone());
                        }
                    }
                    for anc in &p.implementation_anchors {
                        if seen_anchors.insert(anc.to_ascii_lowercase()) && anchors.len() < 8 {
                            anchors.push(anc.clone());
                        }
                    }
                    for ev in &p.evidence_ids {
                        if seen_ev.insert(ev.clone()) {
                            evidence_ids.push(ev.clone());
                        }
                    }
                    for &c in &p.source_categories {
                        cats.insert(c);
                    }
                    for un in &p.uncertainties {
                        if seen_unc.insert(un.to_ascii_lowercase()) {
                            uncertainties.push(un.clone());
                        }
                    }
                }
                let combined_purpose = purposes.into_iter().take(2).collect::<Vec<_>>().join("; ");
                out.push(ChangeGroupSummary {
                    group_id: parts[0].group_id,
                    unit_label: sp.file_path.display_lossy(),
                    group_purpose: combined_purpose,
                    changes,
                    file_roles: Vec::new(),
                    relationships: Vec::new(),
                    uncertainties,
                    implementation_anchors: anchors,
                    evidence_ids,
                    source_categories: cats.into_iter().collect(),
                    coverage_note: format!(
                        "aggregated from {} sub-file partitions of {}",
                        parts.len(),
                        sp.file_path.display_lossy()
                    ),
                });
                continue;
            }
        }
        out.push(sum.clone());
    }
    out.sort_by_key(|s| s.group_id);
    (out, aggregated_count)
}
