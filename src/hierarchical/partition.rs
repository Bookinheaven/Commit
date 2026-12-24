//! Deterministic partitioning of staged changes into bounded [`AnalysisUnit`]s.
//!
//! Rules:
//! 1. Every staged file belongs to EXACTLY one primary [`AnalysisUnit`].
//! 2. Test-to-implementation pairs stay together when within unit caps.
//! 3. Small files in the same module/directory are batched cleanly without conflating
//!    unrelated directories; standalone files remain singletons when appropriate.
//! 4. Oversized groups and oversized files are subdivided deterministically so no single
//!    large file can prevent other modules from being analyzed.
//! 5. Cross-unit relationships remain explicitly tagged `HeuristicGrouping`.

use crate::analysis::{
    EvidenceCategory, FileStructuralAnalysis, ParserStatus, RelationshipReason, StructuralAnalysis,
};
use crate::diff::{DiffLineKind, ParsedFileDiff, ParsedStagedDiff};
use crate::git::{RepoPath, RepositorySnapshot};
use crate::hierarchical::model::{
    AnalysisUnit, AnalysisUnitEvidence, AnalysisUnitFile, AnalysisUnitPlan, CrossUnitRelationship,
    HierarchicalAnalysisPlan, HierarchicalBudgetLimits, ProcessingStrategy,
};
use crate::policy::ResourcePressureLevel;
use std::collections::{BTreeMap, BTreeSet};

/// Partition all staged files deterministically according to `limits`.
pub fn build_analysis_unit_plan(
    snapshot: &RepositorySnapshot,
    parsed_diff: &ParsedStagedDiff,
    analysis: &StructuralAnalysis,
    limits: &HierarchicalBudgetLimits,
) -> AnalysisUnitPlan {
    let diff_map: BTreeMap<&RepoPath, &ParsedFileDiff> = parsed_diff
        .files
        .iter()
        .map(|f| (&f.change.path, f))
        .collect();
    let ast_map: BTreeMap<&RepoPath, &FileStructuralAnalysis> =
        analysis.files.iter().map(|a| (&a.file_path, a)).collect();

    // Collect every staged file from the authoritative manifest.
    let mut file_entries: BTreeMap<RepoPath, AnalysisUnitFile> = BTreeMap::new();
    for entry in &snapshot.manifest.entries {
        let fd = diff_map.get(&entry.path).copied();
        let fa = ast_map.get(&entry.path).copied();
        let raw_diff_bytes = fd.map(estimate_file_diff_bytes).unwrap_or(0);
        let hunk_count = fd.map(|f| f.hunks.len()).unwrap_or(0);
        let changed_symbol_count = fa
            .map(|a| {
                a.hunk_associations
                    .iter()
                    .map(|h| (h.symbol_name.as_str(), h.symbol_range.start_line))
                    .collect::<BTreeSet<_>>()
                    .len()
            })
            .unwrap_or(0);
        file_entries.insert(
            entry.path.clone(),
            AnalysisUnitFile {
                path: entry.path.clone(),
                old_path: entry.old_path.clone(),
                status: entry.status,
                object_type: entry.object_type,
                language: fa
                    .map(|a| a.language)
                    .unwrap_or(crate::analysis::Language::Unsupported),
                parser_status: fa
                    .map(|a| a.parser_status)
                    .unwrap_or(ParserStatus::UnsupportedLanguage),
                additions: entry.additions,
                deletions: entry.deletions,
                hunk_count,
                raw_diff_bytes,
                changed_symbol_count,
            },
        );
    }

    let all_paths: Vec<RepoPath> = file_entries.keys().cloned().collect();
    let n = all_paths.len();
    let path_to_idx: BTreeMap<&RepoPath, usize> =
        all_paths.iter().enumerate().map(|(i, p)| (p, i)).collect();

    // Union-find ONLY for strong deterministic pairings (test/impl pairs + same directory),
    // keeping unrelated modules clearly separated.
    let mut parent: Vec<usize> = (0..n).collect();
    let mut pair_reasons: BTreeMap<usize, BTreeSet<&'static str>> = BTreeMap::new();

    for rel in &analysis.all_relationships {
        if (rel.reason == RelationshipReason::TestImplementationPair
            || is_test_impl_pair(&rel.file_a, &rel.file_b))
            && let (Some(&ia), Some(&ib)) =
                (path_to_idx.get(&rel.file_a), path_to_idx.get(&rel.file_b))
        {
            let r = uf_union(&mut parent, ia, ib);
            pair_reasons.entry(r).or_default().insert("test_impl_pair");
        }
    }

    // Separate large deletion-only regular file subtrees so they are summarized
    // compactly instead of exploding into dozens of 6-file analysis units.
    let total_deleted_regular = all_paths
        .iter()
        .filter(|p| {
            let uf = &file_entries[*p];
            uf.status == crate::git::FileStatus::Deleted
                && uf.object_type == crate::git::StagedObjectType::RegularFile
        })
        .count();
    let compact_deletions = total_deleted_regular >= 6;
    let mut deletion_subtrees: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    // Group remaining singletons inside the same non-root directory (keeps modules cohesive).
    let mut dir_buckets: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, path) in all_paths.iter().enumerate() {
        let uf = &file_entries[path];
        if compact_deletions
            && uf.status == crate::git::FileStatus::Deleted
            && uf.object_type == crate::git::StagedObjectType::RegularFile
        {
            let root = path
                .display_lossy()
                .split('/')
                .next()
                .unwrap_or("(root)")
                .to_string();
            deletion_subtrees.entry(root).or_default().push(i);
            continue;
        }
        let root = uf_find(&mut parent, i);
        let is_test_paired = pair_reasons
            .get(&root)
            .is_some_and(|s| s.contains("test_impl_pair"));
        if is_test_paired {
            continue;
        }
        if let Some(dir) = directory_of(path) {
            dir_buckets.entry(dir).or_default().push(i);
        }
    }
    for indices in dir_buckets.into_values() {
        if indices.len() > 1 {
            let first = indices[0];
            for &idx in &indices[1..] {
                let r = uf_union(&mut parent, first, idx);
                pair_reasons
                    .entry(r)
                    .or_default()
                    .insert("shared_directory");
            }
        }
    }

    // Gather connected buckets in deterministic sorted order (excluding pure-deletion subtree members).
    let deleted_member_set: BTreeSet<usize> = deletion_subtrees
        .values()
        .flat_map(|v| v.iter().copied())
        .collect();
    let mut buckets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        if deleted_member_set.contains(&i) {
            continue;
        }
        let root = uf_find(&mut parent, i);
        buckets.entry(root).or_default().push(i);
    }

    let max_files = limits.max_files_per_unit.max(1);
    let max_bytes = limits.max_diff_bytes_per_unit.max(4_096);
    let mut units: Vec<AnalysisUnit> = Vec::new();
    let mut subdivision_decisions: Vec<String> = Vec::new();
    let mut file_to_unit: BTreeMap<RepoPath, usize> = BTreeMap::new();

    for (root, mut indices) in buckets {
        indices.sort_by(|&a, &b| all_paths[a].cmp(&all_paths[b]));
        let reasons = pair_reasons.get(&root);
        let is_heuristic = reasons.is_some();
        let basis = if let Some(rs) = reasons {
            rs.iter().copied().collect::<Vec<_>>().join("+")
        } else if indices.len() == 1 {
            "singleton".to_string()
        } else {
            "directory_batch".to_string()
        };

        // Deterministically split oversized groups by file count and diff byte threshold.
        let mut chunks: Vec<Vec<usize>> = Vec::new();
        let mut cur: Vec<usize> = Vec::new();
        let mut cur_bytes = 0usize;
        for idx in indices {
            let f_bytes = file_entries[&all_paths[idx]].raw_diff_bytes;
            if !cur.is_empty() && (cur.len() >= max_files || cur_bytes + f_bytes > max_bytes) {
                chunks.push(cur);
                cur = Vec::new();
                cur_bytes = 0;
            }
            cur_bytes += f_bytes;
            cur.push(idx);
        }
        if !cur.is_empty() {
            chunks.push(cur);
        }

        let was_split = chunks.len() > 1;
        let group_label = derive_unit_label(&all_paths, &chunks.concat());
        if was_split {
            subdivision_decisions.push(format!(
                "subdivided group '{group_label}' into {} units (limits: max_files={max_files}, max_diff_bytes={max_bytes})",
                chunks.len()
            ));
        }

        for (part_idx, chunk) in chunks.into_iter().enumerate() {
            let unit_id = units.len();
            let chunk_label = derive_unit_label(&all_paths, &chunk);
            let label = if was_split {
                format!("{chunk_label} [part {}]", part_idx + 1)
            } else {
                chunk_label
            };
            let mut u_files = Vec::with_capacity(chunk.len());
            let mut ev = AnalysisUnitEvidence::default();
            let mut cats = BTreeSet::new();
            let mut unit_path_set = BTreeSet::new();

            for idx in chunk {
                let path = &all_paths[idx];
                unit_path_set.insert(path.clone());
                file_to_unit.insert(path.clone(), unit_id);
                let uf = file_entries[path].clone();
                ev.total_hunks += uf.hunk_count;
                ev.total_diff_bytes += uf.raw_diff_bytes;
                ev.total_symbols += uf.changed_symbol_count;
                if let Some(fa) = ast_map.get(path).copied() {
                    ev.total_imports += fa.imports.len();
                    if matches!(
                        fa.parser_status,
                        ParserStatus::Parsed | ParserStatus::PartialWithErrors
                    ) {
                        cats.insert(EvidenceCategory::SyntacticAst);
                    }
                }
                if uf.hunk_count > 0 {
                    cats.insert(EvidenceCategory::DirectDiff);
                } else {
                    cats.insert(EvidenceCategory::ManifestSummary);
                }
                u_files.push(uf);
            }

            let internal_rels = analysis
                .all_relationships
                .iter()
                .filter(|r| unit_path_set.contains(&r.file_a) && unit_path_set.contains(&r.file_b))
                .count();
            ev.internal_relationship_count = internal_rels;
            if internal_rels > 0 {
                cats.insert(EvidenceCategory::HeuristicGrouping);
            }
            ev.evidence_categories = cats.into_iter().collect();

            let subdivision_reason = if was_split {
                Some(format!(
                    "subdivided to stay within max_files={max_files}, max_diff_bytes={max_bytes}"
                ))
            } else {
                None
            };

            units.push(AnalysisUnit {
                unit_id,
                label,
                grouping_basis: basis.clone(),
                is_heuristic_grouping: is_heuristic,
                subdivision_reason,
                files: u_files,
                evidence: ev,
            });
        }
    }

    // Append compact deletion-subtree summary units (retaining ALL staged files inside unit.files).
    for (subtree_root, mut del_indices) in deletion_subtrees {
        del_indices.sort_by(|&a, &b| all_paths[a].cmp(&all_paths[b]));
        let unit_id = units.len();
        let mut u_files = Vec::with_capacity(del_indices.len());
        let mut ev = AnalysisUnitEvidence::default();
        for idx in del_indices {
            let path = &all_paths[idx];
            file_to_unit.insert(path.clone(), unit_id);
            let uf = file_entries[path].clone();
            ev.total_hunks += uf.hunk_count;
            ev.total_diff_bytes += uf.raw_diff_bytes;
            ev.total_symbols += uf.changed_symbol_count;
            u_files.push(uf);
        }
        ev.evidence_categories = vec![EvidenceCategory::ManifestSummary];
        let count = u_files.len();
        units.push(AnalysisUnit {
            unit_id,
            label: format!("{subtree_root}/ ({count} deleted files)"),
            grouping_basis: "deletion_subtree_summary".to_string(),
            is_heuristic_grouping: false,
            subdivision_reason: None,
            files: u_files,
            evidence: ev,
        });
    }

    // Collect cross-unit relationships explicitly tagged as HeuristicGrouping.
    let mut cross_unit_relationships = Vec::new();
    for rel in &analysis.all_relationships {
        if let (Some(&ua), Some(&ub)) =
            (file_to_unit.get(&rel.file_a), file_to_unit.get(&rel.file_b))
            && ua != ub
        {
            cross_unit_relationships.push(CrossUnitRelationship::from_reason(
                ua,
                ub,
                rel.file_a.display_lossy(),
                rel.file_b.display_lossy(),
                rel.reason,
            ));
        }
    }

    AnalysisUnitPlan {
        snapshot_fingerprint: snapshot.fingerprint.clone(),
        total_staged_files: all_paths.len(),
        units,
        cross_unit_relationships,
        subdivision_decisions,
        max_files_per_unit: max_files,
        max_diff_bytes_per_unit: max_bytes,
    }
}

/// Produce a dry-run [`HierarchicalAnalysisPlan`] without calling any model.
///
/// Never fabricates runtime duration estimates.
pub fn build_dry_run_plan(
    unit_plan: &AnalysisUnitPlan,
    limits: &HierarchicalBudgetLimits,
    pressure: ResourcePressureLevel,
    available_single_pass_tokens: u64,
    total_estimated_diff_tokens: u64,
) -> HierarchicalAnalysisPlan {
    let (eff_limits, pressure_warning) = limits.adjust_for_pressure(pressure);
    let mut warnings = Vec::new();
    if let Some(w) = pressure_warning {
        warnings.push(w);
    }

    let needs_hierarchical = unit_plan.units.len() > 1
        && total_estimated_diff_tokens > available_single_pass_tokens.saturating_mul(3) / 4;
    let strategy = if needs_hierarchical {
        ProcessingStrategy::HierarchicalSequential
    } else {
        ProcessingStrategy::DirectSinglePass
    };

    let mut known_omissions = Vec::new();
    let unit_count = unit_plan.units.len();
    let capped_units = match strategy {
        ProcessingStrategy::DirectSinglePass => 0,
        ProcessingStrategy::HierarchicalSequential => {
            if unit_count > eff_limits.max_analysis_units {
                let (selected, omitted_units) =
                    select_units_for_budget(unit_plan, eff_limits.max_analysis_units);
                let omitted = omitted_units.len();
                let omitted_files: usize = omitted_units.iter().map(|u| u.files.len()).sum();
                let selected_subsystems: BTreeSet<String> =
                    selected.iter().map(|u| subsystem_key(u)).collect();
                known_omissions.push(format!(
                    "{omitted} analysis unit(s) ({omitted_files} file(s)) exceed max_analysis_units ({}); subsystem-balanced selection keeps {} unit(s) across {} subsystem(s)",
                    eff_limits.max_analysis_units,
                    selected.len(),
                    selected_subsystems.len()
                ));
                warnings.push(format!(
                    "coverage incomplete under current profile/pressure: {omitted} unit(s) exceed limit ({omitted_files} file(s) not analyzed in detail)"
                ));
            }
            unit_count.min(eff_limits.max_analysis_units)
        }
    };

    let estimated_request_count = match strategy {
        ProcessingStrategy::DirectSinglePass => 1,
        ProcessingStrategy::HierarchicalSequential => {
            if eff_limits.max_analysis_units == 0 {
                0
            } else {
                (capped_units + 1).min(eff_limits.max_requests_per_operation)
            }
        }
    };

    let est_in = eff_limits.max_operation_input_tokens;
    let est_out = match strategy {
        ProcessingStrategy::DirectSinglePass => eff_limits.per_unit_output_tokens,
        ProcessingStrategy::HierarchicalSequential => eff_limits
            .per_unit_output_tokens
            .saturating_mul(estimated_request_count as u64)
            .min(eff_limits.max_operation_output_tokens),
    };

    HierarchicalAnalysisPlan {
        snapshot_fingerprint: unit_plan.snapshot_fingerprint.to_string(),
        strategy,
        staged_file_count: unit_plan.total_staged_files,
        analysis_unit_count: unit_count,
        estimated_request_count,
        estimated_prompt_tokens: total_estimated_diff_tokens,
        max_input_tokens: available_single_pass_tokens,
        estimated_total_input_budget: est_in,
        estimated_total_output_budget: est_out,
        max_analysis_units: eff_limits.max_analysis_units,
        max_requests_per_operation: eff_limits.max_requests_per_operation,
        pressure_level: pressure,
        unit_labels: unit_plan
            .units
            .iter()
            .map(|u| format!("#{} {} ({} file(s))", u.unit_id, u.label, u.files.len()))
            .collect(),
        known_omissions,
        warnings,
    }
}

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) -> usize {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra == rb {
        return ra;
    }
    if ra < rb {
        parent[rb] = ra;
        ra
    } else {
        parent[ra] = rb;
        rb
    }
}

fn file_stem_lossy(path: &RepoPath) -> String {
    let s = path.display_lossy();
    let name = s.rsplit('/').next().unwrap_or(&s);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => name.to_string(),
    }
}

fn normalized_test_target(stem: &str) -> Option<&str> {
    stem.strip_prefix("test_")
        .or_else(|| stem.strip_suffix("_test"))
        .or_else(|| stem.strip_suffix("_tests"))
        .or_else(|| stem.strip_suffix(".test"))
        .or_else(|| stem.strip_suffix(".spec"))
}

fn is_test_impl_pair(a: &RepoPath, b: &RepoPath) -> bool {
    let sa = file_stem_lossy(a);
    let sb = file_stem_lossy(b);
    normalized_test_target(&sa) == Some(sb.as_str())
        || normalized_test_target(&sb) == Some(sa.as_str())
}

fn directory_of(path: &RepoPath) -> Option<String> {
    let s = path.display_lossy();
    s.rsplit_once('/').map(|(d, _)| d.to_string())
}

fn derive_unit_label(all_paths: &[RepoPath], indices: &[usize]) -> String {
    if indices.len() == 1 {
        return all_paths[indices[0]].display_lossy();
    }
    let dirs: Vec<Option<String>> = indices
        .iter()
        .map(|&i| directory_of(&all_paths[i]))
        .collect();
    if let Some(first_dir) = dirs[0].as_deref()
        && dirs.iter().all(|d| d.as_deref() == Some(first_dir))
    {
        return first_dir.to_string();
    }
    // Fall back to longest common directory prefix across all files in this chunk
    // so multi-file units are never mislabeled after a single member filename.
    let seg_lists: Vec<Vec<String>> = indices
        .iter()
        .map(|&i| {
            let p = all_paths[i].display_lossy();
            let mut parts: Vec<String> = p.split('/').map(ToOwned::to_owned).collect();
            parts.pop();
            parts
        })
        .collect();
    if let Some(first) = seg_lists.first() {
        let mut common = Vec::new();
        for (depth, seg) in first.iter().enumerate() {
            if seg_lists
                .iter()
                .all(|s| s.get(depth).map(String::as_str) == Some(seg.as_str()))
            {
                common.push(seg.as_str());
            } else {
                break;
            }
        }
        if !common.is_empty() {
            return common.join("/");
        }
    }
    format!("mixed ({} files)", indices.len())
}

fn subsystem_key(unit: &AnalysisUnit) -> String {
    let first = match unit.files.first() {
        Some(f) => f.path.display_lossy(),
        None => return "(empty)".to_string(),
    };
    let mut parts = first.split('/');
    let p0 = parts.next().unwrap_or("(root)");
    let p1 = parts.next();
    match (p0, p1, unit.files.first()) {
        ("src", Some(sub), _) if first.matches('/').count() >= 2 => format!("src/{sub}"),
        (_, Some(_), _) => p0.to_string(),
        _ => "(root)".to_string(),
    }
}

fn unit_change_weight(unit: &AnalysisUnit) -> u64 {
    (unit.evidence.total_hunks as u64) * 3
        + (unit.evidence.total_symbols as u64) * 2
        + (unit.files.len() as u64) * 2
        + unit.total_additions().min(500) / 25
        + unit.total_deletions().min(500) / 25
}

/// Deterministically select up to `max_units` units via subsystem-balanced round-robin,
/// ordered by change weight within each subsystem so late-alphabet modules (e.g. `src/tui`)
/// are not starved by multi-part splits of early-alphabet modules.
///
/// Returns `(selected, omitted)` with each slice sorted deterministically by `unit_id`.
pub fn select_units_for_budget(
    unit_plan: &AnalysisUnitPlan,
    max_units: usize,
) -> (Vec<&AnalysisUnit>, Vec<&AnalysisUnit>) {
    if max_units >= unit_plan.units.len() {
        return (unit_plan.units.iter().collect(), Vec::new());
    }
    if max_units == 0 {
        return (Vec::new(), unit_plan.units.iter().collect());
    }

    let mut by_sub: BTreeMap<String, Vec<&AnalysisUnit>> = BTreeMap::new();
    for u in &unit_plan.units {
        by_sub.entry(subsystem_key(u)).or_default().push(u);
    }
    for list in by_sub.values_mut() {
        list.sort_by(|a, b| {
            unit_change_weight(b)
                .cmp(&unit_change_weight(a))
                .then_with(|| a.unit_id.cmp(&b.unit_id))
        });
    }

    // Order subsystems by total weight descending (deterministic tie-break by name).
    let mut sub_order: Vec<(String, u64)> = by_sub
        .iter()
        .map(|(k, list)| (k.clone(), list.iter().map(|u| unit_change_weight(u)).sum()))
        .collect();
    sub_order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut selected_ids = BTreeSet::new();
    let mut round = 0usize;
    while selected_ids.len() < max_units {
        let mut progressed = false;
        for (sub, _) in &sub_order {
            if selected_ids.len() >= max_units {
                break;
            }
            if let Some(u) = by_sub.get(sub).and_then(|v| v.get(round)) {
                selected_ids.insert(u.unit_id);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }

    let mut selected = Vec::with_capacity(selected_ids.len());
    let mut omitted = Vec::with_capacity(unit_plan.units.len() - selected_ids.len());
    for u in &unit_plan.units {
        if selected_ids.contains(&u.unit_id) {
            selected.push(u);
        } else {
            omitted.push(u);
        }
    }
    (selected, omitted)
}

fn estimate_file_diff_bytes(fd: &ParsedFileDiff) -> usize {
    fd.hunks
        .iter()
        .map(|h| {
            h.lines
                .iter()
                .map(|l| match l.kind {
                    DiffLineKind::Context => l.bytes.len() + 2,
                    _ => l.bytes.len() + 2,
                })
                .sum::<usize>()
                + 64
        })
        .sum()
}
