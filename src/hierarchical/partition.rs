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
use crate::diff::{ParsedFileDiff, ParsedStagedDiff};
use crate::git::{RepoPath, RepositorySnapshot};
use crate::hierarchical::model::{
    AnalysisBatchPlan, AnalysisUnit, AnalysisUnitEvidence, AnalysisUnitFile, AnalysisUnitPlan,
    CrossUnitRelationship, HierarchicalAnalysisPlan, HierarchicalBudgetLimits, ProcessingStrategy,
    SubFilePartition, SubFilePartitionStrategy,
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
            // If a single file alone exceeds `max_bytes`, subdivide it deterministically into
            // meaningful sub-file partitions (AST symbol groups -> hunk ranges -> line ranges)
            // targeting <= 18 KiB (~6k tokens) per partition so individual units fit their
            // context window without silently omitting hunks.
            if chunk.len() == 1 {
                let only_idx = chunk[0];
                let only_path = &all_paths[only_idx];
                let uf = &file_entries[only_path];
                if uf.raw_diff_bytes > max_bytes
                    && let Some(fd) = diff_map.get(only_path).copied()
                {
                    let target_part_bytes = max_bytes.clamp(4_096, 18_432);
                    let fa_opt = ast_map.get(only_path).copied();
                    let sub_parts = partition_oversized_file(
                        snapshot.fingerprint.as_str(),
                        fd,
                        fa_opt,
                        target_part_bytes,
                    );
                    if sub_parts.len() > 1 {
                        let strat_name = format!("{:?}", sub_parts[0].strategy);
                        subdivision_decisions.push(format!(
                            "sub-file partitioned '{}' ({} bytes) into {} {} partitions (target <= {} bytes)",
                            only_path.display_lossy(),
                            uf.raw_diff_bytes,
                            sub_parts.len(),
                            strat_name,
                            target_part_bytes
                        ));
                        for sp in sub_parts {
                            let unit_id = units.len();
                            file_to_unit.entry(only_path.clone()).or_insert(unit_id);
                            let mut cats = BTreeSet::new();
                            if !sp.hunk_indices.is_empty() {
                                cats.insert(EvidenceCategory::DirectDiff);
                            }
                            if let Some(fa) = fa_opt
                                && matches!(
                                    fa.parser_status,
                                    ParserStatus::Parsed | ParserStatus::PartialWithErrors
                                )
                            {
                                cats.insert(EvidenceCategory::SyntacticAst);
                            }
                            let ev = AnalysisUnitEvidence {
                                total_hunks: sp.hunk_indices.len(),
                                total_diff_bytes: sp.estimated_diff_bytes,
                                total_symbols: sp.symbol_names.len(),
                                total_imports: fa_opt.map(|a| a.imports.len()).unwrap_or(0),
                                internal_relationship_count: 0,
                                evidence_categories: cats.into_iter().collect(),
                            };
                            let label = format!(
                                "{} [subpart {}/{}]",
                                only_path.display_lossy(),
                                sp.part_index + 1,
                                sp.part_count
                            );
                            units.push(AnalysisUnit {
                                unit_id,
                                label,
                                grouping_basis: format!("subfile_{strat_name}"),
                                is_heuristic_grouping: false,
                                subdivision_reason: Some(format!(
                                    "file exceeded unit cap ({} > {} bytes); partitioned by {strat_name}",
                                    uf.raw_diff_bytes, max_bytes
                                )),
                                files: vec![uf.clone()],
                                evidence: ev,
                                sub_file_partition: Some(sp),
                            });
                        }
                        continue;
                    }
                }
            }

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
                sub_file_partition: None,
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
            sub_file_partition: None,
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

/// Estimate the complete hierarchical request workload (per-unit envelopes, diff evidence,
/// expected unit-summary output, and final synthesis input/output) using a model-agnostic
/// heuristic derived directly from the real system prompt and schema contract.
///
/// NOTE: Without an exact provider tokenizer or model-specific calibration, this estimate is
/// explicitly marked uncertain and must never replace hard cumulative runtime limits.
pub fn estimate_hierarchical_workload(
    unit_plan: &AnalysisUnitPlan,
    eff_limits: &HierarchicalBudgetLimits,
    total_estimated_diff_tokens: u64,
) -> crate::hierarchical::model::HierarchicalWorkloadEstimate {
    estimate_hierarchical_workload_with_cap(
        unit_plan,
        eff_limits,
        total_estimated_diff_tokens,
        None,
    )
}

/// Estimate the complete hierarchical request workload using an explicit single-request
/// input-token ceiling (falling back to the profile's baseline single-request cap when `None`).
///
/// Mirrors the real request-construction path:
/// - Exact `group_analysis_system_prompt()` length (`chars / DEFAULT_CHARS_PER_TOKEN`).
/// - Unit header + `VALID EVIDENCE IDS` envelope (`estimate_group_prompt_envelope_tokens_for_unit`).
/// - Per-unit rendered context bounded by what `compile_context()` can actually emit under
///   `single_request_cap - per_unit_output_tokens - safety_margin_tokens - unit_envelope_est`.
/// - Shared file-level imports/symbols counted on partition 0 only (matching `slice_analysis_for_partition`).
pub fn estimate_hierarchical_workload_with_cap(
    unit_plan: &AnalysisUnitPlan,
    eff_limits: &HierarchicalBudgetLimits,
    total_estimated_diff_tokens: u64,
    single_request_input_cap: Option<u64>,
) -> crate::hierarchical::model::HierarchicalWorkloadEstimate {
    use crate::hierarchical::model::{
        HierarchicalWorkloadEstimate, PreflightVerdict, baseline_safety_margin_tokens,
        baseline_single_request_input_cap,
    };

    let unit_count = unit_plan.units.len();
    if eff_limits.max_units_per_batch == 0 || eff_limits.max_batches == 0 {
        return HierarchicalWorkloadEstimate {
            estimate_is_uncertain: true,
            uncertainty_note: "halted by critical resource pressure (zero batch capacity)"
                .to_string(),
            limiting_resource: Some("critical_pressure".to_string()),
            verdict: PreflightVerdict::HaltedByPressure,
            ..Default::default()
        };
    }

    let cpt = crate::context::DEFAULT_CHARS_PER_TOKEN;
    // Measure the REAL group-analysis system prompt length (zero hand-typed drift).
    let sys_tokens = (crate::hierarchical::service::group_analysis::group_analysis_system_prompt()
        .len() as u64)
        .div_ceil(cpt);
    let single_cap = single_request_input_cap
        .unwrap_or_else(|| baseline_single_request_input_cap(eff_limits.profile));
    let safety_margin = baseline_safety_margin_tokens(eff_limits.profile);

    let mut unit_in_total = 0u64;
    let mut unit_out_total = 0u64;
    let raw_diff_sum: u64 = unit_plan
        .units
        .iter()
        .map(|u| (u.evidence.total_diff_bytes as u64).div_ceil(cpt))
        .sum();
    // Never shrink diff evidence below each unit's real diff bytes, and only scale up when the
    // caller's full-diff estimate exceeds the sum of unit diff bytes.
    let scale_num = total_estimated_diff_tokens.max(raw_diff_sum).max(1);
    let scale_den = raw_diff_sum.max(1);

    for u in &unit_plan.units {
        let is_partitioned = u.sub_file_partition.is_some();
        let is_continuation = u
            .sub_file_partition
            .as_ref()
            .is_some_and(|sp| sp.part_index > 0);
        // Header + focused VALID EVIDENCE IDS (mirrors `build_group_analysis_prompt`).
        let est_ev_ids = (u.evidence.total_hunks.min(16)
            + u.files.len().min(8)
            + if is_continuation {
                0
            } else {
                u.evidence.total_symbols.min(8)
            })
        .clamp(2, 28) as u64;
        let part_hdr = if let Some(sp) = &u.sub_file_partition {
            let sym_tok = (sp
                .symbol_names
                .iter()
                .map(|s| s.len() as u64 + 2)
                .sum::<u64>())
            .div_ceil(cpt);
            85u64.saturating_add(sym_tok)
        } else {
            0
        };
        let header_schema = 55u64
            .saturating_add(part_hdr)
            .saturating_add((u.files.len().min(28) as u64).saturating_mul(16))
            .saturating_add(est_ev_ids.saturating_mul(14));

        // Bound rendered context by the exact per-unit budget enforced by `compile_context()`.
        let unit_env_reserve =
            crate::hierarchical::service::helpers::estimate_group_prompt_envelope_tokens_for_unit(
                u.files.len(),
                is_partitioned,
            );
        let max_rendered_tokens = single_cap
            .saturating_sub(eff_limits.per_unit_output_tokens)
            .saturating_sub(safety_margin)
            .saturating_sub(unit_env_reserve)
            .max(128);

        let manifest_hdr = 40u64.saturating_add((u.files.len().min(28) as u64).saturating_mul(18));
        // Continuation partitions drop repeated file-level imports (and line-range symbols).
        let ast_overhead = if is_continuation {
            0
        } else {
            let sym_tok = (u.evidence.total_symbols.min(16) as u64).saturating_mul(32);
            let imp_tok = (u.evidence.total_imports.min(20) as u64).saturating_mul(18);
            sym_tok.saturating_add(imp_tok)
        };
        let u_diff_raw = (u.evidence.total_diff_bytes as u64).div_ceil(cpt);
        let u_diff_scaled = u_diff_raw
            .saturating_mul(scale_num)
            .div_ceil(scale_den)
            .max(20);
        let u_rendered = manifest_hdr
            .saturating_add(u_diff_scaled)
            .saturating_add(ast_overhead)
            .min(max_rendered_tokens);
        unit_in_total = unit_in_total.saturating_add(
            sys_tokens
                .saturating_add(header_schema)
                .saturating_add(u_rendered),
        );

        // Expected compact summary output derived from schema shape + unit complexity
        // (group_purpose + 1..4 concrete changes + evidence_ids + JSON braces/keys),
        // NOT hardcoded to a single model's observed average.
        let extra_files = u.files.len().saturating_sub(1).min(8) as u64;
        let extra_hunks = u.evidence.total_hunks.saturating_sub(1).min(12) as u64;
        let size_bump = (u.evidence.total_diff_bytes as u64) / 1_536;
        let est_out = 78u64
            .saturating_add(extra_files.saturating_mul(12))
            .saturating_add(extra_hunks.saturating_mul(8))
            .saturating_add(size_bump.min(64))
            .min(eff_limits.per_unit_output_tokens.max(78));
        unit_out_total = unit_out_total.saturating_add(est_out);
    }

    let per_unit_in_avg = if unit_count > 0 {
        unit_in_total / unit_count as u64
    } else {
        0
    };

    // Synthesis request envelope: system instructions + rules header + compact per-slot summary.
    let synth_sys_header = 510u64;
    let synth_in = synth_sys_header.saturating_add((unit_count as u64).saturating_mul(55));
    // Expected synthesis output: header/overview + per-bullet prose, capped conservatively.
    let synth_out_cap = eff_limits.per_unit_output_tokens.clamp(384, 768);
    let synth_out = 85u64
        .saturating_add((unit_count as u64).saturating_mul(18))
        .min(synth_out_cap);

    let total_in = unit_in_total.saturating_add(synth_in);
    let total_out = unit_out_total.saturating_add(synth_out);

    let hard_units = eff_limits.hard_max_total_analysis_units();
    let hard_batches = eff_limits.hard_max_batches();
    let needed_batches = unit_count.div_ceil(eff_limits.max_units_per_batch);

    let (verdict, limiting_resource) = if unit_count > hard_units || needed_batches > hard_batches {
        (
            PreflightVerdict::ExceedsBudget,
            Some("hard_unit_limit".to_string()),
        )
    } else if total_in > eff_limits.max_operation_input_tokens {
        (
            PreflightVerdict::ExceedsBudget,
            Some("cumulative_input_tokens".to_string()),
        )
    } else if total_out > eff_limits.max_operation_output_tokens {
        (
            PreflightVerdict::ExceedsBudget,
            Some("cumulative_output_tokens".to_string()),
        )
    } else if total_in >= (eff_limits.max_operation_input_tokens * 85) / 100
        || total_out >= (eff_limits.max_operation_output_tokens * 85) / 100
    {
        let tight = if total_out * eff_limits.max_operation_input_tokens
            >= total_in * eff_limits.max_operation_output_tokens
        {
            "cumulative_output_tokens"
        } else {
            "cumulative_input_tokens"
        };
        (PreflightVerdict::Uncertain, Some(tight.to_string()))
    } else {
        (PreflightVerdict::Fits, None)
    };

    HierarchicalWorkloadEstimate {
        per_unit_input_tokens_avg: per_unit_in_avg,
        unit_analysis_input_tokens: unit_in_total,
        unit_analysis_output_tokens: unit_out_total,
        synthesis_input_tokens: synth_in,
        synthesis_output_tokens: synth_out,
        total_input_tokens: total_in,
        total_output_tokens: total_out,
        estimate_is_uncertain: true,
        uncertainty_note: "heuristic chars/3 + schema-complexity estimate (no exact provider tokenizer or model-specific calibration)".to_string(),
        limiting_resource,
        verdict,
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
    let per_batch_cap = eff_limits.max_units_per_batch;
    let pref_max_batches = eff_limits.max_batches;
    let hard_max_batches = eff_limits.hard_max_batches();
    let hard_total_cap = eff_limits.hard_max_total_analysis_units();
    let is_halted_by_pressure = per_batch_cap == 0 || hard_max_batches == 0 || hard_total_cap == 0;
    let batches = match strategy {
        ProcessingStrategy::DirectSinglePass => Vec::new(),
        ProcessingStrategy::HierarchicalSequential => {
            if is_halted_by_pressure {
                Vec::new()
            } else {
                build_analysis_batches(unit_plan, per_batch_cap)
            }
        }
    };
    let workload_estimate = match strategy {
        ProcessingStrategy::DirectSinglePass => {
            crate::hierarchical::model::HierarchicalWorkloadEstimate {
                total_input_tokens: total_estimated_diff_tokens,
                total_output_tokens: eff_limits.per_unit_output_tokens,
                estimate_is_uncertain: true,
                uncertainty_note: "single-pass heuristic estimate".to_string(),
                limiting_resource: None,
                verdict: crate::hierarchical::model::PreflightVerdict::Fits,
                ..Default::default()
            }
        }
        ProcessingStrategy::HierarchicalSequential => estimate_hierarchical_workload_with_cap(
            unit_plan,
            &eff_limits,
            total_estimated_diff_tokens,
            Some(available_single_pass_tokens),
        ),
    };
    let batch_count = batches.len();
    let exceeds_input_tokens =
        workload_estimate.total_input_tokens > eff_limits.max_operation_input_tokens;
    let exceeds_output_tokens =
        workload_estimate.total_output_tokens > eff_limits.max_operation_output_tokens;
    let exceeds_hard_cap =
        !is_halted_by_pressure && (unit_count > hard_total_cap || batch_count > hard_max_batches);
    let capped_units = match strategy {
        ProcessingStrategy::DirectSinglePass => 0,
        ProcessingStrategy::HierarchicalSequential => {
            if is_halted_by_pressure {
                known_omissions.push(format!(
                    "all {unit_count} analysis unit(s) halted: zero batch capacity under {pressure:?} resource pressure"
                ));
                warnings.push(format!(
                    "execution halted under {pressure:?} resource pressure (0 units/batch capacity)"
                ));
            } else if exceeds_input_tokens {
                let (selected, omitted_units) = select_units_for_budget(unit_plan, hard_total_cap);
                let omitted = omitted_units.len();
                let omitted_files: usize = omitted_units.iter().map(|u| u.files.len()).sum();
                known_omissions.push(format!(
                    "estimated total input tokens ({}, avg {}/unit + {} synthesis) exceed cumulative input budget ({}); {omitted} unit(s) ({omitted_files} file(s)) exceed hard limit",
                    workload_estimate.total_input_tokens,
                    workload_estimate.per_unit_input_tokens_avg,
                    workload_estimate.synthesis_input_tokens,
                    eff_limits.max_operation_input_tokens
                ));
                warnings.push(format!(
                    "cumulative input-token budget likely exceeded: estimated {} > limit {} ({} subsystem-balanced unit(s) shown for inspection)",
                    workload_estimate.total_input_tokens,
                    eff_limits.max_operation_input_tokens,
                    selected.len()
                ));
            } else if exceeds_output_tokens {
                known_omissions.push(format!(
                    "estimated total output tokens ({}, {} units + {} synthesis) exceed cumulative output budget ({})",
                    workload_estimate.total_output_tokens,
                    workload_estimate.unit_analysis_output_tokens,
                    workload_estimate.synthesis_output_tokens,
                    eff_limits.max_operation_output_tokens
                ));
                warnings.push(format!(
                    "cumulative output-token budget likely exceeded: estimated {} > limit {}",
                    workload_estimate.total_output_tokens, eff_limits.max_operation_output_tokens
                ));
            } else if exceeds_hard_cap {
                let (selected, omitted_units) = select_units_for_budget(unit_plan, hard_total_cap);
                let omitted = omitted_units.len();
                let omitted_files: usize = omitted_units.iter().map(|u| u.files.len()).sum();
                let selected_subsystems: BTreeSet<String> =
                    selected.iter().map(|u| subsystem_key(u)).collect();
                known_omissions.push(format!(
                    "{omitted} analysis unit(s) ({omitted_files} file(s)) exceed hard sequential multi-batch limit ({hard_total_cap} units across {hard_max_batches} batch(es) x {per_batch_cap}/batch); subsystem-balanced selection keeps {} unit(s) across {} subsystem(s)",
                    selected.len(),
                    selected_subsystems.len()
                ));
                warnings.push(format!(
                    "coverage incomplete under current profile/pressure: {omitted} unit(s) exceed hard limit ({omitted_files} file(s) not analyzed in detail)"
                ));
            } else if batch_count > pref_max_batches {
                warnings.push(format!(
                    "plan extends to {batch_count} sequential batches ({unit_count} total units, max {per_batch_cap}/batch, default={pref_max_batches}, hard_max={hard_max_batches}) within cumulative budgets (est. in {}/{}, out {}/{})",
                    workload_estimate.total_input_tokens,
                    eff_limits.max_operation_input_tokens,
                    workload_estimate.total_output_tokens,
                    eff_limits.max_operation_output_tokens
                ));
            } else if batch_count > 1 {
                warnings.push(format!(
                    "plan uses bounded multi-batch execution: {batch_count} sequential batches ({unit_count} total units, max {per_batch_cap}/batch, max {pref_max_batches} preferred / {hard_max_batches} hard)"
                ));
            }
            if workload_estimate.verdict == crate::hierarchical::model::PreflightVerdict::Uncertain
            {
                warnings.push(format!(
                    "preflight estimate is near profile ceiling ({}); actual provider usage may pause or stop execution",
                    workload_estimate
                        .limiting_resource
                        .as_deref()
                        .unwrap_or("budget")
                ));
            }
            unit_count.min(hard_total_cap)
        }
    };

    let eff_max_requests = if is_halted_by_pressure {
        0
    } else if batch_count > 1 {
        hard_total_cap.saturating_add(1)
    } else {
        eff_limits.max_requests_per_operation
    };
    let estimated_request_count = match strategy {
        ProcessingStrategy::DirectSinglePass => 1,
        ProcessingStrategy::HierarchicalSequential => {
            if eff_limits.max_analysis_units == 0 || hard_total_cap == 0 {
                0
            } else {
                (capped_units + 1).min(eff_max_requests)
            }
        }
    };

    let est_in = eff_limits.max_operation_input_tokens;
    let est_out = match strategy {
        ProcessingStrategy::DirectSinglePass => eff_limits.per_unit_output_tokens,
        ProcessingStrategy::HierarchicalSequential => eff_limits.max_operation_output_tokens,
    };

    HierarchicalAnalysisPlan {
        snapshot_fingerprint: unit_plan.snapshot_fingerprint.to_string(),
        strategy,
        staged_file_count: unit_plan.total_staged_files,
        analysis_unit_count: unit_count,
        estimated_request_count,
        estimated_prompt_tokens: workload_estimate.total_input_tokens,
        max_input_tokens: available_single_pass_tokens,
        estimated_total_input_budget: est_in,
        estimated_total_output_budget: est_out,
        workload_estimate,
        max_analysis_units: eff_limits.max_analysis_units,
        max_requests_per_operation: eff_max_requests,
        pressure_level: pressure,
        planned_partitions: unit_plan
            .units
            .iter()
            .filter(|u| u.sub_file_partition.is_some())
            .count(),
        batch_count,
        max_batches: hard_max_batches,
        max_units_per_batch: per_batch_cap,
        max_total_analysis_units: hard_total_cap,
        batches,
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
    fd.hunks.iter().map(estimate_hunk_bytes).sum()
}

/// Deterministically group ordered analysis units into sequential batches of at most
/// `max_units_per_batch` units without losing or reordering any unit or partition.
pub fn build_analysis_batches(
    unit_plan: &AnalysisUnitPlan,
    max_units_per_batch: usize,
) -> Vec<AnalysisBatchPlan> {
    if max_units_per_batch == 0 || unit_plan.units.is_empty() {
        return Vec::new();
    }
    let cap = max_units_per_batch;
    let cpt = crate::context::DEFAULT_CHARS_PER_TOKEN;
    let mut batches = Vec::new();
    for (batch_id, chunk) in unit_plan.units.chunks(cap).enumerate() {
        let unit_ids: Vec<usize> = chunk.iter().map(|u| u.unit_id).collect();
        let estimated_diff_bytes: usize = chunk.iter().map(|u| u.evidence.total_diff_bytes).sum();
        let estimated_tokens = (estimated_diff_bytes as u64).div_ceil(cpt);
        batches.push(AnalysisBatchPlan {
            batch_id,
            unit_ids,
            estimated_diff_bytes,
            estimated_tokens,
        });
    }
    batches
}

fn estimate_hunk_bytes(h: &crate::diff::DiffHunk) -> usize {
    h.lines.iter().map(|l| l.bytes.len() + 2).sum::<usize>() + 64
}

fn deterministic_partition_id(
    snapshot_fp: &str,
    path: &RepoPath,
    strategy: SubFilePartitionStrategy,
    part_index: usize,
    boundary: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(snapshot_fp.as_bytes());
    hasher.update(b"\0");
    hasher.update(path.as_bytes());
    hasher.update(b"\0");
    hasher.update(format!("{strategy:?}:{part_index}:{boundary}").as_bytes());
    let hex = hasher.finalize().to_hex();
    format!("part:{}#{part_index}", &hex[..10])
}

/// Deterministically partition an oversized single staged file into bounded,
/// meaningful [`SubFilePartition`]s without random IDs or silent evidence loss.
///
/// Priority order:
/// 1. `AstSymbolGroup` — group hunks by associated changed AST symbol(s).
/// 2. `DiffHunkRange` — contiguous hunk ranges when AST associations are unavailable.
/// 3. `ContiguousLineRange` — bounded contiguous line slices inside a single giant hunk,
///    splitting on blank/declaration boundaries when possible.
///
/// Returns an empty vector when the file already fits within `max_bytes`.
pub fn partition_oversized_file(
    snapshot_fp: &str,
    fd: &ParsedFileDiff,
    fa: Option<&FileStructuralAnalysis>,
    max_bytes: usize,
) -> Vec<SubFilePartition> {
    let total_bytes = estimate_file_diff_bytes(fd);
    if total_bytes <= max_bytes || fd.hunks.is_empty() {
        return Vec::new();
    }

    let blob_oid = fd
        .change
        .new_oid
        .as_ref()
        .or(fd.change.old_oid.as_ref())
        .map(|o| o.as_str().to_string());
    let cpt = crate::context::DEFAULT_CHARS_PER_TOKEN;

    // Case 3: Single giant hunk exceeding `max_bytes` -> ContiguousLineRange split.
    if fd.hunks.len() == 1 {
        let hunk = &fd.hunks[0];
        let lines = &hunk.lines;
        if lines.len() <= 2 {
            return Vec::new();
        }
        let target_b = max_bytes.max(4_096);
        let mut ranges: Vec<(usize, usize, usize)> = Vec::new();
        let mut start = 0usize;
        let mut cur_b = 64usize;
        let mut last_good_break: Option<usize> = None;

        for (i, line) in lines.iter().enumerate() {
            let lb = line.bytes.len() + 2;
            let trimmed = String::from_utf8_lossy(&line.bytes);
            let t = trimmed.trim();
            let is_break = t.is_empty()
                || t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("async fn ")
                || t.starts_with("#[test]")
                || t.starts_with("def ")
                || t.starts_with("class ")
                || t.starts_with("function ")
                || t.starts_with("impl ")
                || t.starts_with("pub struct ")
                || t.starts_with("pub enum ");
            if i > start && is_break && cur_b >= target_b / 2 {
                last_good_break = Some(i);
            }
            if i > start && cur_b + lb > target_b {
                let split_at = last_good_break.filter(|&b| b > start).unwrap_or(i);
                let slice_b: usize = lines[start..split_at]
                    .iter()
                    .map(|l| l.bytes.len() + 2)
                    .sum::<usize>()
                    + 64;
                ranges.push((start, split_at, slice_b));
                start = split_at;
                cur_b = 64
                    + lines[start..=i]
                        .iter()
                        .map(|l| l.bytes.len() + 2)
                        .sum::<usize>();
                last_good_break = None;
            } else {
                cur_b += lb;
            }
        }
        if start < lines.len() {
            let slice_b: usize = lines[start..]
                .iter()
                .map(|l| l.bytes.len() + 2)
                .sum::<usize>()
                + 64;
            ranges.push((start, lines.len(), slice_b));
        }
        if ranges.len() <= 1 {
            return Vec::new();
        }
        let part_count = ranges.len();
        return ranges
            .into_iter()
            .enumerate()
            .map(|(part_index, (s, e, est_b))| {
                let boundary = format!("h0:{s}..{e}");
                let pid = deterministic_partition_id(
                    snapshot_fp,
                    &fd.change.path,
                    SubFilePartitionStrategy::ContiguousLineRange,
                    part_index,
                    &boundary,
                );
                let shared_note = if part_index > 0 {
                    Some(format!(
                        "continuation of hunk #0 lines {s}..{e} (file header shared, not re-counted)"
                    ))
                } else {
                    Some(format!(
                        "initial slice of hunk #0 lines {s}..{e} (parent hunk counted once across partitions)"
                    ))
                };
                SubFilePartition {
                    partition_id: pid,
                    snapshot_fingerprint: snapshot_fp.to_string(),
                    file_path: fd.change.path.clone(),
                    blob_oid: blob_oid.clone(),
                    strategy: SubFilePartitionStrategy::ContiguousLineRange,
                    part_index,
                    part_count,
                    hunk_indices: vec![0],
                    symbol_names: Vec::new(),
                    line_range: Some((s, e)),
                    estimated_diff_bytes: est_b,
                    estimated_tokens: (est_b as u64).div_ceil(cpt),
                    shared_context_note: shared_note,
                    is_complete: est_b <= max_bytes,
                }
            })
            .collect();
    }

    // Map each hunk_index -> associated changed symbol names (deduplicated).
    let mut hunk_syms: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
    if let Some(a) = fa {
        for assoc in &a.hunk_associations {
            hunk_syms
                .entry(assoc.hunk_index)
                .or_default()
                .insert(assoc.symbol_name.clone());
        }
    }
    let has_ast_groups = hunk_syms.len() >= fd.hunks.len() / 2 && !hunk_syms.is_empty();
    let strategy = if has_ast_groups {
        SubFilePartitionStrategy::AstSymbolGroup
    } else {
        SubFilePartitionStrategy::DiffHunkRange
    };

    // Pack contiguous hunk indices deterministically, keeping consecutive hunks sharing
    // the same primary changed AST symbol together whenever they fit in `max_bytes`.
    let mut groups: Vec<(Vec<usize>, BTreeSet<String>, usize)> = Vec::new();
    for (hi, hunk) in fd.hunks.iter().enumerate() {
        let hb = estimate_hunk_bytes(hunk);
        let syms = hunk_syms.get(&hi).cloned().unwrap_or_default();
        if let Some((last_hunks, last_syms, last_b)) = groups.last_mut() {
            let shares_sym = has_ast_groups && !syms.is_empty() && !last_syms.is_disjoint(&syms);
            if *last_b + hb <= max_bytes || (shares_sym && *last_b + hb <= max_bytes + 2_048) {
                last_hunks.push(hi);
                last_syms.extend(syms);
                *last_b += hb;
                continue;
            }
        }
        groups.push((vec![hi], syms, hb));
    }

    if groups.len() <= 1 {
        return Vec::new();
    }
    let part_count = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(part_index, (hunk_indices, sym_set, est_b))| {
            let boundary = format!(
                "h:{}..={}",
                hunk_indices.first().copied().unwrap_or(0),
                hunk_indices.last().copied().unwrap_or(0)
            );
            let pid = deterministic_partition_id(
                snapshot_fp,
                &fd.change.path,
                strategy,
                part_index,
                &boundary,
            );
            let symbol_names: Vec<String> = sym_set.into_iter().collect();
            let shared_note = if fa.is_some_and(|a| !a.imports.is_empty()) {
                Some(
                    "file imports/signature context shared across partitions (not re-counted)"
                        .to_string(),
                )
            } else {
                None
            };
            SubFilePartition {
                partition_id: pid,
                snapshot_fingerprint: snapshot_fp.to_string(),
                file_path: fd.change.path.clone(),
                blob_oid: blob_oid.clone(),
                strategy,
                part_index,
                part_count,
                hunk_indices,
                symbol_names,
                line_range: None,
                estimated_diff_bytes: est_b,
                estimated_tokens: (est_b as u64).div_ceil(cpt),
                shared_context_note: shared_note,
                is_complete: est_b <= max_bytes,
            }
        })
        .collect()
}
