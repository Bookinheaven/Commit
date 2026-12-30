//! Structural evidence candidate collection (symbols, imports, relationships, heuristic groups).

use crate::analysis::{
    EvidenceCategory, FileRelationship, FileStructuralAnalysis, HunkSymbolAssociation,
    ImportDeclaration, RelationshipReason, SourceSide, StructuralAnalysis, SymbolKind,
};
use crate::context::budget::TokenEstimator;
use crate::context::model::{
    DecisionOutcome, EvidenceDecision, EvidencePriority, EvidenceUnitKind, ExclusionReason,
    SelectedChangeGroup, SelectedImport, SelectedRelationship, SelectedSymbol,
};
use crate::diff::{DiffEvidenceKind, DiffHunk};
use crate::git::RepoPath;
use std::collections::{BTreeMap, BTreeSet};

use super::budget_trim::{
    approx_tokens_for_bytes_len, estimate_import_bytes, estimate_relationship_bytes,
    estimate_symbol_bytes, push_decision,
};

pub(super) struct NonHunkCandidate {
    pub(super) file_path: RepoPath,
    pub(super) evidence_kind: DiffEvidenceKind,
    pub(super) est_bytes: usize,
    pub(super) est_tokens: u64,
}

pub(super) struct HunkCandidate<'a> {
    pub(super) file_path: RepoPath,
    pub(super) hunk_index: usize,
    pub(super) priority: EvidencePriority,
    pub(super) hunk: &'a DiffHunk,
    pub(super) est_bytes: usize,
    pub(super) est_tokens: u64,
}

pub(super) struct SymbolCandidate {
    pub(super) symbol: SelectedSymbol,
    pub(super) priority: EvidencePriority,
    pub(super) est_bytes: usize,
    pub(super) est_tokens: u64,
}

pub(super) struct ImportCandidate {
    pub(super) import: SelectedImport,
    pub(super) est_bytes: usize,
    pub(super) est_tokens: u64,
}

pub(super) struct RelationshipCandidate {
    pub(super) rel: SelectedRelationship,
    pub(super) priority: EvidencePriority,
    pub(super) est_bytes: usize,
    pub(super) est_tokens: u64,
}

type SymbolDedupKey = (RepoPath, u8, String, u8, Option<String>, String, u64, u64);

pub(super) fn collect_changed_symbols(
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

pub(super) fn collect_imports(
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

pub(super) fn collect_relationships(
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

pub(super) fn build_selected_groups(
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

pub(super) fn is_public_api_signature(signature: &str) -> bool {
    let s = signature.trim_start();
    s.starts_with("pub ")
        || s.starts_with("pub(")
        || s.starts_with("export ")
        || s.starts_with("class ")
        || s.starts_with("interface ")
}

pub(super) fn summarize_file_structural_evidence(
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

    // Deduplicate `(name, kind)` across Old/New blob sides so modified functions/tests
    // never appear twice inside `top_changed_symbols` or inflate `changed_symbol_count`.
    let mut seen_sym_key: BTreeSet<(&str, &str)> = BTreeSet::new();
    changed.retain(|(_, name, kind, _)| {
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
        seen_sym_key.insert((*name, k))
    });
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

pub(super) fn interleave_symbols_by_file(candidates: &mut Vec<SymbolCandidate>) {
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

pub(super) fn side_ord(side: SourceSide) -> u8 {
    match side {
        SourceSide::Old => 0,
        SourceSide::New => 1,
    }
}

pub(super) fn symbol_kind_ord(kind: SymbolKind) -> u8 {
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

pub(super) fn reason_ord(reason: RelationshipReason) -> u8 {
    match reason {
        RelationshipReason::ImportDependency => 0,
        RelationshipReason::TestImplementationPair => 1,
        RelationshipReason::SharedChangedSymbol => 2,
        RelationshipReason::SharedModuleDirectory => 3,
    }
}
