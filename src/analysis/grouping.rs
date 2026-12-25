//! Deterministic, explainable heuristic grouping of related staged files.
//!
//! Produces `HeuristicGrouping` evidence strictly separated from `DirectDiff`
//! and `SyntacticAst` evidence. Does not claim to build a compiler-verified call graph.

use crate::analysis::model::{
    ChangeGroup, Confidence, EvidenceCategory, FileRelationship, FileStructuralAnalysis,
    RelationshipReason,
};
use crate::git::RepoPath;
use std::collections::{BTreeMap, BTreeSet};

const GENERIC_SYMBOLS: &[&str] = &[
    "main", "init", "new", "run", "test", "get", "set", "ok", "err", "default", "from", "into",
    "drop", "clone", "fmt", "id", "name", "value", "data", "item", "index", "helper", "handler",
];

/// Compute explainable heuristic relationships and deterministic `ChangeGroup`s.
pub fn build_change_groups(
    files: &[FileStructuralAnalysis],
) -> (Vec<ChangeGroup>, Vec<FileRelationship>) {
    let n = files.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }

    let mut parent: Vec<usize> = (0..n).collect();
    let mut relationships: Vec<FileRelationship> = Vec::new();

    for i in 0..n {
        for j in (i + 1)..n {
            if let Some(rel) = find_strongest_relationship(&files[i], &files[j]) {
                union(&mut parent, i, j);
                relationships.push(rel);
            }
        }
    }

    // Group file indices by connected component preserving deterministic order.
    let mut buckets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..n {
        let root = find(&mut parent, i);
        buckets.entry(root).or_default().push(i);
    }

    let mut groups: Vec<ChangeGroup> = Vec::new();
    for (group_id, indices) in buckets.into_values().enumerate() {
        let file_set: BTreeSet<&RepoPath> =
            indices.iter().map(|&idx| &files[idx].file_path).collect();
        let group_files: Vec<RepoPath> = indices
            .iter()
            .map(|&idx| files[idx].file_path.clone())
            .collect();
        let mut hunk_refs = Vec::new();
        for &idx in &indices {
            for h_idx in 0..files[idx].hunk_count {
                hunk_refs.push((files[idx].file_path.clone(), h_idx));
            }
        }
        let group_rels: Vec<FileRelationship> = relationships
            .iter()
            .filter(|r| file_set.contains(&r.file_a) && file_set.contains(&r.file_b))
            .cloned()
            .collect();

        groups.push(ChangeGroup {
            group_id,
            files: group_files,
            hunk_refs,
            relationships: group_rels,
            evidence_category: EvidenceCategory::HeuristicGrouping,
        });
    }

    (groups, relationships)
}

fn find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let ra = find(parent, a);
    let rb = find(parent, b);
    if ra != rb {
        if ra < rb {
            parent[rb] = ra;
        } else {
            parent[ra] = rb;
        }
    }
}

fn find_strongest_relationship(
    a: &FileStructuralAnalysis,
    b: &FileStructuralAnalysis,
) -> Option<FileRelationship> {
    // 1. Direct import relationship between changed files (High confidence)
    if let Some(ev) = detect_import_link(a, b) {
        return Some(make_rel(
            a,
            b,
            RelationshipReason::ImportDependency,
            ev,
            Confidence::High,
        ));
    }

    // 2. Test-to-implementation pairing (High confidence)
    if let Some(ev) = detect_test_pair(a, b) {
        return Some(make_rel(
            a,
            b,
            RelationshipReason::TestImplementationPair,
            ev,
            Confidence::High,
        ));
    }

    // 3. Shared non-trivial changed/declared symbols (Medium confidence)
    if let Some(ev) = detect_shared_symbol(a, b) {
        return Some(make_rel(
            a,
            b,
            RelationshipReason::SharedChangedSymbol,
            ev,
            Confidence::Medium,
        ));
    }

    // 4. Shared non-root code directory (Low confidence)
    if let Some(ev) = detect_shared_dir(a, b) {
        return Some(make_rel(
            a,
            b,
            RelationshipReason::SharedModuleDirectory,
            ev,
            Confidence::Low,
        ));
    }

    None
}

fn make_rel(
    a: &FileStructuralAnalysis,
    b: &FileStructuralAnalysis,
    reason: RelationshipReason,
    evidence: Vec<String>,
    confidence: Confidence,
) -> FileRelationship {
    FileRelationship {
        file_a: a.file_path.clone(),
        file_b: b.file_path.clone(),
        reason,
        evidence,
        confidence,
        evidence_category: EvidenceCategory::HeuristicGrouping,
    }
}

fn path_stem_lossy(path: &RepoPath) -> String {
    let s = path.display_lossy();
    let file = s.rsplit('/').next().unwrap_or(&s);
    match file.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.to_string(),
        _ => file.to_string(),
    }
}

fn path_dir_lossy(path: &RepoPath) -> Option<String> {
    let s = path.display_lossy();
    s.rsplit_once('/').map(|(d, _)| d.to_string())
}

fn detect_import_link(
    a: &FileStructuralAnalysis,
    b: &FileStructuralAnalysis,
) -> Option<Vec<String>> {
    let mut hits = Vec::new();
    let check =
        |src: &FileStructuralAnalysis, target: &FileStructuralAnalysis, hits: &mut Vec<String>| {
            let target_stem = path_stem_lossy(target.file_path_ref());
            if target_stem.len() < 2
                || target_stem == "__init__"
                || target_stem == "mod"
                || target_stem == "index"
            {
                return;
            }
            for imp in &src.imports {
                let mod_norm = imp
                    .module_path
                    .replace("::", "/")
                    .replace('.', "/")
                    .trim_matches('/')
                    .to_string();
                let segments: Vec<&str> = mod_norm.split('/').filter(|s| !s.is_empty()).collect();
                let matches_mod = segments.contains(&target_stem.as_str())
                    || imp.imported_names.iter().any(|n| n == &target_stem);
                if matches_mod {
                    hits.push(format!(
                        "{} imports '{}' matching {}",
                        src.file_path.display_lossy(),
                        imp.module_path,
                        target.file_path.display_lossy()
                    ));
                    break;
                }
            }
        };

    check(a, b, &mut hits);
    check(b, a, &mut hits);
    if hits.is_empty() { None } else { Some(hits) }
}

trait FilePathRef {
    fn file_path_ref(&self) -> &RepoPath;
}
impl FilePathRef for FileStructuralAnalysis {
    fn file_path_ref(&self) -> &RepoPath {
        &self.file_path
    }
}

fn normalize_test_stem(stem: &str) -> Option<&str> {
    let lower = stem;
    if let Some(rest) = lower.strip_prefix("test_") {
        return Some(rest);
    }
    if let Some(rest) = lower.strip_suffix("_test") {
        return Some(rest);
    }
    if let Some(rest) = lower.strip_suffix("_tests") {
        return Some(rest);
    }
    if let Some(rest) = lower.strip_suffix(".test") {
        return Some(rest);
    }
    if let Some(rest) = lower.strip_suffix(".spec") {
        return Some(rest);
    }
    None
}

fn detect_test_pair(a: &FileStructuralAnalysis, b: &FileStructuralAnalysis) -> Option<Vec<String>> {
    let stem_a = path_stem_lossy(&a.file_path);
    let stem_b = path_stem_lossy(&b.file_path);

    if let Some(target) = normalize_test_stem(&stem_a)
        && target == stem_b
    {
        return Some(vec![format!(
            "test file {} matches implementation {}",
            a.file_path.display_lossy(),
            b.file_path.display_lossy()
        )]);
    }
    if let Some(target) = normalize_test_stem(&stem_b)
        && target == stem_a
    {
        return Some(vec![format!(
            "test file {} matches implementation {}",
            b.file_path.display_lossy(),
            a.file_path.display_lossy()
        )]);
    }
    None
}

fn detect_shared_symbol(
    a: &FileStructuralAnalysis,
    b: &FileStructuralAnalysis,
) -> Option<Vec<String>> {
    let collect_names = |f: &FileStructuralAnalysis| -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        for assoc in &f.hunk_associations {
            let n = assoc.symbol_name.as_str();
            if n.len() >= 4 && !GENERIC_SYMBOLS.contains(&n.to_ascii_lowercase().as_str()) {
                set.insert(n.to_string());
            }
        }
        for imp in &f.imports {
            for n in &imp.imported_names {
                if n.len() >= 4 && !GENERIC_SYMBOLS.contains(&n.to_ascii_lowercase().as_str()) {
                    set.insert(n.clone());
                }
            }
        }
        set
    };

    let names_a = collect_names(a);
    let names_b = collect_names(b);
    let shared: Vec<String> = names_a.intersection(&names_b).cloned().collect();
    if shared.is_empty() {
        None
    } else {
        Some(vec![format!(
            "shared symbol reference(s): {}",
            shared.join(", ")
        )])
    }
}

fn detect_shared_dir(
    a: &FileStructuralAnalysis,
    b: &FileStructuralAnalysis,
) -> Option<Vec<String>> {
    let dir_a = path_dir_lossy(&a.file_path)?;
    let dir_b = path_dir_lossy(&b.file_path)?;
    if dir_a == dir_b && !dir_a.is_empty() {
        Some(vec![format!("both staged in directory '{dir_a}'")])
    } else {
        None
    }
}
