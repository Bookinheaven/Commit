//! Compact per-file manifest summary generation and manifest budget compaction.

use crate::analysis::{FileStructuralAnalysis, Language, ParserStatus};
use crate::context::model::{
    ContextDiagnostic, DiagnosticSeverity, ManifestSummary, ManifestSummaryEntry,
};
use crate::diff::{DiffEvidenceKind, ParsedFileDiff};
use crate::git::{FileStatus, RepoPath, RepositorySnapshot, StagedObjectType};
use std::collections::{BTreeMap, BTreeSet};

use super::candidates::summarize_file_structural_evidence;

pub(super) fn build_manifest_summary(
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

pub(super) fn is_config_or_migration(path: &RepoPath) -> bool {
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

pub(super) fn file_dir_key(path: &RepoPath) -> String {
    let raw = String::from_utf8_lossy(path.as_bytes());
    match raw.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => "<root>".to_string(),
    }
}

pub(super) fn apply_manifest_summary_budget(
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
    let cap_bytes = (max_serialized_bytes / 5).min(
        (available_tokens as usize)
            .saturating_mul(crate::context::DEFAULT_CHARS_PER_TOKEN as usize)
            / 5,
    );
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
