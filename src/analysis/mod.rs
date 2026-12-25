//! Deterministic structural analysis and evidence-based grouping layer.
//!
//! Uses selective Tree-sitter parsing strictly on staged Git object blobs
//! (never working-tree files) and associates changed diff hunks with overlapping
//! syntactic symbols.

pub mod extractor;
pub mod grouping;
pub mod language;
pub mod model;

pub use grouping::build_change_groups;
pub use language::detect_language;
pub use model::{
    ChangeGroup, Confidence, EvidenceCategory, ExtractedSymbol, FileRelationship,
    FileStructuralAnalysis, HunkSymbolAssociation, ImportDeclaration, Language, ParseDiagnostic,
    ParserStatus, RelationshipReason, SourceRange, SourceSide, StructuralAnalysis, SymbolKind,
};

use crate::diff::{DiffHunk, DiffLineKind, ParsedFileDiff, ParsedStagedDiff};
use crate::git::{FileStatus, GitBackend, RepositorySnapshot, StagedObjectType};

/// Analyze all staged files in `parsed_diff` strictly using staged Git blob OIDs.
///
/// Failures or unsupported languages in individual files never abort analysis of
/// other staged files; all original manifest entries remain represented.
pub fn analyze_staged_changes<B: GitBackend>(
    backend: &B,
    snapshot: &RepositorySnapshot,
    parsed_diff: &ParsedStagedDiff,
) -> StructuralAnalysis {
    let mut files = Vec::with_capacity(parsed_diff.files.len());
    let mut ast_parsed_file_count = 0usize;
    let mut unsupported_file_count = 0usize;

    for file_diff in &parsed_diff.files {
        let analyzed = analyze_single_file(backend, snapshot, file_diff);
        match analyzed.parser_status {
            ParserStatus::Parsed | ParserStatus::PartialWithErrors => ast_parsed_file_count += 1,
            ParserStatus::UnsupportedLanguage => unsupported_file_count += 1,
            _ => {}
        }
        files.push(analyzed);
    }

    let (groups, all_relationships) = build_change_groups(&files);

    StructuralAnalysis {
        snapshot_fingerprint: snapshot.fingerprint.clone(),
        direct_diff_file_count: parsed_diff.files.len(),
        ast_parsed_file_count,
        unsupported_file_count,
        files,
        groups,
        all_relationships,
    }
}

fn analyze_single_file<B: GitBackend>(
    backend: &B,
    snapshot: &RepositorySnapshot,
    file_diff: &ParsedFileDiff,
) -> FileStructuralAnalysis {
    let change = &file_diff.change;
    let language = detect_language(&change.path);

    let mut result = FileStructuralAnalysis {
        file_path: change.path.clone(),
        old_path: change.old_path.clone(),
        status: change.status,
        object_type: change.object_type,
        language,
        parser_status: ParserStatus::Empty,
        old_blob_oid: change.old_oid.clone(),
        new_blob_oid: change.new_oid.clone(),
        symbols: Vec::new(),
        imports: Vec::new(),
        hunk_associations: Vec::new(),
        diagnostics: Vec::new(),
        hunk_count: file_diff.hunks.len(),
    };

    if matches!(
        change.object_type,
        StagedObjectType::BinaryFile | StagedObjectType::Symlink | StagedObjectType::Submodule
    ) {
        result.parser_status = ParserStatus::SkippedNonText(change.object_type);
        return result;
    }

    if language == Language::Unsupported {
        result.parser_status = ParserStatus::UnsupportedLanguage;
        return result;
    }

    // Decide which staged blob OIDs to parse (never working-tree files).
    let mut sides_to_parse = Vec::new();
    match change.status {
        FileStatus::Added => {
            if let Some(oid) = &change.new_oid {
                sides_to_parse.push((SourceSide::New, change.path.clone(), oid.clone()));
            }
        }
        FileStatus::Deleted => {
            if let Some(oid) = &change.old_oid {
                sides_to_parse.push((SourceSide::Old, change.path.clone(), oid.clone()));
            }
        }
        _ => {
            if let Some(oid) = &change.old_oid {
                let p = change
                    .old_path
                    .clone()
                    .unwrap_or_else(|| change.path.clone());
                sides_to_parse.push((SourceSide::Old, p, oid.clone()));
            }
            if let Some(oid) = &change.new_oid {
                sides_to_parse.push((SourceSide::New, change.path.clone(), oid.clone()));
            }
        }
    }

    let mut any_parsed = false;
    let mut any_errors = false;
    let mut any_failed = false;
    let mut all_empty = true;

    for (side, path_for_side, oid) in sides_to_parse {
        match backend.read_change_blob(&snapshot.repo_root, change, &oid) {
            Ok(bytes) => {
                match extractor::extract_from_blob(language, &bytes, &path_for_side, side, &oid) {
                    Ok(ext) => {
                        if !ext.is_empty {
                            all_empty = false;
                        }
                        any_parsed = true;
                        if ext.has_syntax_errors {
                            any_errors = true;
                        }
                        result.symbols.extend(ext.symbols);
                        result.imports.extend(ext.imports);
                        result.diagnostics.extend(ext.diagnostics);
                    }
                    Err(msg) => {
                        any_failed = true;
                        result.diagnostics.push(ParseDiagnostic {
                            file_path: path_for_side,
                            side: Some(side),
                            blob_oid: Some(oid),
                            range: None,
                            message: msg,
                        });
                    }
                }
            }
            Err(err) => {
                any_failed = true;
                result.diagnostics.push(ParseDiagnostic {
                    file_path: path_for_side,
                    side: Some(side),
                    blob_oid: Some(oid),
                    range: None,
                    message: format!("failed to read staged blob: {err}"),
                });
            }
        }
    }

    result.parser_status = if any_parsed && any_errors {
        ParserStatus::PartialWithErrors
    } else if any_parsed && !all_empty {
        ParserStatus::Parsed
    } else if any_failed {
        ParserStatus::Failed
    } else {
        ParserStatus::Empty
    };

    // Associate each changed diff hunk with overlapping Old/New symbols.
    for (hunk_idx, hunk) in file_diff.hunks.iter().enumerate() {
        associate_hunk_with_symbols(
            hunk_idx,
            hunk,
            &result.symbols,
            &mut result.hunk_associations,
        );
    }

    result
}

fn associate_hunk_with_symbols(
    hunk_index: usize,
    hunk: &DiffHunk,
    symbols: &[ExtractedSymbol],
    out: &mut Vec<HunkSymbolAssociation>,
) {
    let (old_changed, new_changed) = collect_changed_line_numbers(hunk);

    for sym in symbols {
        let changed = match sym.side {
            SourceSide::Old => &old_changed,
            SourceSide::New => &new_changed,
        };
        let matched: Vec<u64> = changed
            .iter()
            .copied()
            .filter(|&line| sym.range.overlaps_line(line))
            .collect();
        if !matched.is_empty() {
            out.push(HunkSymbolAssociation {
                file_path: sym.file_path.clone(),
                hunk_index,
                side: sym.side,
                blob_oid: sym.blob_oid.clone(),
                symbol_name: sym.name.clone(),
                symbol_kind: sym.kind,
                parent: sym.parent.clone(),
                symbol_range: sym.range,
                matched_lines: matched,
                evidence_category: EvidenceCategory::SyntacticAst,
            });
        }
    }
}

fn collect_changed_line_numbers(hunk: &DiffHunk) -> (Vec<u64>, Vec<u64>) {
    let mut old_line = hunk.old_range.start;
    let mut new_line = hunk.new_range.start;
    let mut old_changed = Vec::new();
    let mut new_changed = Vec::new();

    for line in &hunk.lines {
        match line.kind {
            DiffLineKind::Context => {
                old_line += 1;
                new_line += 1;
            }
            DiffLineKind::Removed => {
                old_changed.push(old_line);
                old_line += 1;
            }
            DiffLineKind::Added => {
                new_changed.push(new_line);
                new_line += 1;
            }
            DiffLineKind::NoNewlineMarker => {}
        }
    }

    (old_changed, new_changed)
}
