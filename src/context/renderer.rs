//! Deterministic structured-to-text renderer for [`ContextPackage`].
//!
//! Rendering reads `&ContextPackage` without mutating or discarding any
//! underlying structured evidence, and clearly separates `DirectDiff`,
//! `SyntacticAst`, and `HeuristicGrouping` sections.

use crate::analysis::{Confidence, EvidenceCategory, RelationshipReason, SourceSide, SymbolKind};
use crate::context::budget::TokenEstimator;
use crate::context::model::{
    ContextPackage, ManifestSummaryEntry, OmittedLineSlice, SelectedChangeGroup,
    SelectedFileContext, SelectedHunk, SelectedImport, SelectedRelationship, SelectedSymbol,
};
use crate::diff::{DiffEvidenceKind, DiffLineKind};
use crate::git::{HeadState, RepoPath, StagedObjectType};
use std::fmt::Write as _;

/// Rendered text view of a [`ContextPackage`] alongside its exact byte size and
/// approximate token estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedContext {
    pub text: String,
    pub byte_len: usize,
    pub estimated_tokens: u64,
    pub estimation_method: String,
}

/// Deterministically render `package` into model-readable text without altering
/// or discarding the underlying structured evidence.
pub fn render_context_package(
    package: &ContextPackage,
    estimator: &dyn TokenEstimator,
) -> RenderedContext {
    let mut out = String::new();

    // 1. Snapshot identity
    let _ = writeln!(out, "=== SNAPSHOT ===");
    let _ = writeln!(
        out,
        "fingerprint: {}",
        package.snapshot_identity.fingerprint
    );
    match &package.snapshot_identity.head_state {
        HeadState::Normal { oid, branch_ref } => {
            let _ = writeln!(out, "head: {branch_ref} ({oid})");
        }
        HeadState::Detached { oid } => {
            let _ = writeln!(out, "head: detached ({oid})");
        }
        HeadState::Unborn { branch_ref } => {
            let _ = writeln!(out, "head: unborn ({branch_ref})");
        }
    }

    // 2. Complete staged manifest summary (independent of selection)
    let m = &package.manifest_summary;
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "=== STAGED MANIFEST ({} files, +{}, -{}) ===",
        m.total_files, m.total_additions, m.total_deletions
    );
    for entry in &m.entries {
        write_manifest_entry(&mut out, entry);
    }

    // 3. Selected direct diff evidence + file metadata
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "=== DIRECT DIFF EVIDENCE (category: DirectDiff, files: {}/{}) ===",
        package.stats.selected_file_count, package.stats.total_manifest_files
    );
    for file in &package.selected_files {
        write_file_header(&mut out, file);
        for hunk in &file.hunks {
            write_hunk(&mut out, hunk);
        }
    }

    // 4. Syntactic AST symbols (strictly separated from DirectDiff & HeuristicGrouping)
    let any_symbols = package.selected_files.iter().any(|f| !f.symbols.is_empty());
    if any_symbols {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "=== CHANGED SYMBOLS (category: SyntacticAst, selected: {}/{}) ===",
            package.stats.selected_symbols, package.stats.total_changed_symbols
        );
        for file in &package.selected_files {
            for sym in &file.symbols {
                write_symbol(&mut out, sym);
            }
        }
    }

    // 5. Syntactic imports
    let any_imports = package.selected_files.iter().any(|f| !f.imports.is_empty());
    if any_imports {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "=== IMPORTS (category: SyntacticAst, selected: {}/{}) ===",
            package.stats.selected_imports, package.stats.total_imports
        );
        for file in &package.selected_files {
            for imp in &file.imports {
                write_import(&mut out, imp);
            }
        }
    }

    // 6. Heuristic change groups (explicitly labeled as non-verified heuristics)
    if !package.selected_groups.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "=== HEURISTIC CHANGE GROUPS (category: HeuristicGrouping; NOT compiler-verified) ==="
        );
        for group in &package.selected_groups {
            write_group(&mut out, group);
        }
    }

    // 7. Omissions & completeness summary
    let s = &package.stats;
    let _ = writeln!(out);
    let _ = writeln!(out, "=== COVERAGE & OMISSIONS ===");
    let _ = writeln!(
        out,
        "hunks: complete={} partial={} omitted={} (total={})",
        s.complete_hunks, s.partial_hunks, s.omitted_hunks, s.total_hunks
    );
    let _ = writeln!(
        out,
        "symbols: selected={} omitted={} (total={})",
        s.selected_symbols, s.omitted_symbols, s.total_changed_symbols
    );
    let _ = writeln!(
        out,
        "imports: selected={} omitted={} (total={})",
        s.selected_imports, s.omitted_imports, s.total_imports
    );
    let _ = writeln!(
        out,
        "relationships: selected={} omitted={} (total={})",
        s.selected_relationships, s.omitted_relationships, s.total_relationships
    );
    if s.duplicate_units_eliminated > 0 {
        let _ = writeln!(
            out,
            "duplicates_eliminated: {}",
            s.duplicate_units_eliminated
        );
    }

    let byte_len = out.len();
    let estimated_tokens = estimator.estimate_text(&out);
    RenderedContext {
        text: out,
        byte_len,
        estimated_tokens,
        estimation_method: estimator.method_name(),
    }
}

/// Injective, deterministic ASCII/UTF-8 identifier for raw repository path bytes.
///
/// Valid UTF-8 characters (except `%` and control characters) are kept verbatim;
/// `%`, ASCII control bytes, and invalid UTF-8 bytes are percent-encoded as `%XX`
/// (uppercase hex). Distinct raw byte paths can NEVER collide.
pub fn canonical_path_id(path: &RepoPath) -> String {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut idx = 0usize;

    while idx < bytes.len() {
        let slice = &bytes[idx..];
        match std::str::from_utf8(slice) {
            Ok(valid) => {
                for ch in valid.chars() {
                    if ch == '%' || ch.is_control() {
                        for b in ch.encode_utf8(&mut [0u8; 4]).bytes() {
                            let _ = write!(out, "%{b:02X}");
                        }
                    } else {
                        out.push(ch);
                    }
                }
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    let valid = std::str::from_utf8(&slice[..valid_len]).expect("valid prefix");
                    for ch in valid.chars() {
                        if ch == '%' || ch.is_control() {
                            for b in ch.encode_utf8(&mut [0u8; 4]).bytes() {
                                let _ = write!(out, "%{b:02X}");
                            }
                        } else {
                            out.push(ch);
                        }
                    }
                }
                let invalid_len = err.error_len().unwrap_or(slice.len() - valid_len);
                for &b in &slice[valid_len..valid_len + invalid_len] {
                    let _ = write!(out, "%{b:02X}");
                }
                idx += valid_len + invalid_len;
            }
        }
    }

    out
}

pub(crate) fn format_repo_path(path: &RepoPath) -> String {
    let is_utf8 = std::str::from_utf8(path.as_bytes()).is_ok();
    let encoded = canonical_path_id(path);
    if is_utf8 {
        encoded
    } else {
        format!("{encoded} [non-utf8]")
    }
}

fn escape_control_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_category(cat: EvidenceCategory) -> &'static str {
    match cat {
        EvidenceCategory::DirectDiff => "DirectDiff",
        EvidenceCategory::SyntacticAst => "SyntacticAst",
        EvidenceCategory::HeuristicGrouping => "HeuristicGrouping",
        EvidenceCategory::ExternalSemantic => "ExternalSemantic",
    }
}

fn format_side(side: SourceSide) -> &'static str {
    match side {
        SourceSide::Old => "old",
        SourceSide::New => "new",
    }
}

fn format_symbol_kind(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Function => "fn",
        SymbolKind::Method => "method",
        SymbolKind::Class => "class",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::TypeAlias => "type",
        SymbolKind::Module => "mod",
        SymbolKind::Constant => "const",
        SymbolKind::Variable => "var",
    }
}

fn format_reason(reason: RelationshipReason) -> &'static str {
    match reason {
        RelationshipReason::ImportDependency => "import_dependency",
        RelationshipReason::TestImplementationPair => "test_implementation_pair",
        RelationshipReason::SharedChangedSymbol => "shared_changed_symbol",
        RelationshipReason::SharedModuleDirectory => "shared_module_directory",
    }
}

fn format_confidence(conf: Confidence) -> &'static str {
    match conf {
        Confidence::Low => "low",
        Confidence::Medium => "medium",
        Confidence::High => "high",
    }
}

fn format_object_type(ot: StagedObjectType) -> &'static str {
    match ot {
        StagedObjectType::RegularFile => "file",
        StagedObjectType::BinaryFile => "binary",
        StagedObjectType::Symlink => "symlink",
        StagedObjectType::Submodule => "submodule",
    }
}

fn format_evidence_kind(ek: DiffEvidenceKind) -> &'static str {
    match ek {
        DiffEvidenceKind::TextHunks => "text_hunks",
        DiffEvidenceKind::BinaryMetadata => "binary_metadata",
        DiffEvidenceKind::ModeOnlyChange => "mode_only",
        DiffEvidenceKind::SubmoduleGitlink => "submodule_gitlink",
        DiffEvidenceKind::SymlinkChange => "symlink",
        DiffEvidenceKind::EmptyFileChange => "empty_file",
    }
}

fn write_manifest_entry(out: &mut String, entry: &ManifestSummaryEntry) {
    let detail_flag = if entry.detailed_evidence_included {
        "included"
    } else {
        "summary-only"
    };
    let stats = match (entry.additions, entry.deletions) {
        (Some(a), Some(d)) => format!("+{a}/-{d}"),
        _ => "n/a".to_string(),
    };
    let rename_note = entry
        .old_path
        .as_ref()
        .map(|old| format!(" (from {})", format_repo_path(old)))
        .unwrap_or_default();
    let mut extras = Vec::new();
    if !entry.change_note.is_empty() {
        extras.push(entry.change_note.clone());
    }
    if !entry.top_changed_symbols.is_empty() {
        let api_tag = if entry.is_public_api_change {
            "api "
        } else {
            ""
        };
        let more = if entry.changed_symbol_count > entry.top_changed_symbols.len() {
            format!(
                " (+{})",
                entry.changed_symbol_count - entry.top_changed_symbols.len()
            )
        } else {
            String::new()
        };
        extras.push(format!(
            "{api_tag}syms={}{more}: {}",
            entry.changed_symbol_count,
            entry.top_changed_symbols.join(", ")
        ));
    } else if !entry.key_imports.is_empty() && !entry.detailed_evidence_included {
        extras.push(format!("imports: {}", entry.key_imports.join(", ")));
    }
    let extra_str = if extras.is_empty() {
        String::new()
    } else {
        format!(" | {}", extras.join("; "))
    };
    let _ = writeln!(
        out,
        "  {} {}{} [{} {} {} {}{extra_str}]",
        entry.status.as_code(),
        format_repo_path(&entry.path),
        rename_note,
        format_object_type(entry.object_type),
        entry.language.as_str(),
        stats,
        detail_flag,
    );
}

fn write_file_header(out: &mut String, file: &SelectedFileContext) {
    let rename_note = file
        .old_path
        .as_ref()
        .map(|old| format!(" <- {}", format_repo_path(old)))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "file: {} {}{} [{} | {} | hunks {}/{}]",
        file.status.as_code(),
        format_repo_path(&file.file_path),
        rename_note,
        format_evidence_kind(file.evidence_kind),
        file.language.as_str(),
        file.hunks.len(),
        file.total_hunks_in_file,
    );
}

fn write_hunk(out: &mut String, hunk: &SelectedHunk) {
    let header_lossy = String::from_utf8_lossy(&hunk.header);
    if hunk.is_partial {
        let omitted_desc: Vec<String> = hunk
            .omitted_ranges
            .iter()
            .map(format_omitted_slice)
            .collect();
        let _ = writeln!(
            out,
            "  [PARTIAL HUNK #{} | original -{},+{} | included -{},+{} ({}/{} lines) | omitted: {}]",
            hunk.hunk_index,
            format_range(hunk.original_old_range.start, hunk.original_old_range.count),
            format_range(hunk.original_new_range.start, hunk.original_new_range.count),
            format_range(hunk.included_old_range.start, hunk.included_old_range.count),
            format_range(hunk.included_new_range.start, hunk.included_new_range.count),
            hunk.included_line_count,
            hunk.original_line_count,
            omitted_desc.join("; "),
        );
    } else {
        let _ = writeln!(
            out,
            "  [hunk #{} | {}]",
            hunk.hunk_index,
            header_lossy.trim_end()
        );
    }
    for line in &hunk.lines {
        let prefix = match line.kind {
            DiffLineKind::Context => ' ',
            DiffLineKind::Added => '+',
            DiffLineKind::Removed => '-',
            DiffLineKind::NoNewlineMarker => '\\',
        };
        let text = String::from_utf8_lossy(&line.bytes);
        let text_trimmed = text.strip_suffix('\n').unwrap_or(&text);
        let text_trimmed = text_trimmed.strip_suffix('\r').unwrap_or(text_trimmed);
        if line.has_non_utf8 {
            let _ = writeln!(out, "  {prefix}{text_trimmed} [non-utf8]");
        } else {
            let _ = writeln!(out, "  {prefix}{text_trimmed}");
        }
    }
}

fn format_range(start: u64, count: u64) -> String {
    format!("{start},{count}")
}

fn format_omitted_slice(slice: &OmittedLineSlice) -> String {
    let mut parts = vec![format!(
        "hunk_lines {}..{} ({} lines)",
        slice.start_line_index, slice.end_line_index, slice.line_count
    )];
    if let (Some(s), Some(e)) = (slice.old_line_start, slice.old_line_end) {
        parts.push(format!("old {s}..={e}"));
    }
    if let (Some(s), Some(e)) = (slice.new_line_start, slice.new_line_end) {
        parts.push(format!("new {s}..={e}"));
    }
    parts.join(", ")
}

fn write_symbol(out: &mut String, sym: &SelectedSymbol) {
    let parent = sym
        .parent
        .as_deref()
        .map(|p| format!("{p}::"))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "  [{}] {} ({}, {} {}{}, lines {}-{}, blob {}, hunks {:?}): {}",
        format_category(sym.evidence_category),
        format_repo_path(&sym.file_path),
        format_side(sym.side),
        format_symbol_kind(sym.kind),
        parent,
        sym.name,
        sym.range.start_line,
        sym.range.end_line,
        short_oid(&sym.blob_oid.to_string()),
        sym.matched_hunk_indices,
        escape_control_chars(&sym.signature),
    );
}

fn write_import(out: &mut String, imp: &SelectedImport) {
    let _ = writeln!(
        out,
        "  [{}] {} ({}, lines {}-{}, blob {}): {}",
        format_category(imp.evidence_category),
        format_repo_path(&imp.file_path),
        format_side(imp.side),
        imp.range.start_line,
        imp.range.end_line,
        short_oid(&imp.blob_oid.to_string()),
        escape_control_chars(&imp.raw_statement),
    );
}

fn write_group(out: &mut String, group: &SelectedChangeGroup) {
    let files: Vec<String> = group.files.iter().map(format_repo_path).collect();
    let _ = writeln!(
        out,
        "  group #{}: [{}] ({})",
        group.group_id,
        files.join(", "),
        format_category(group.evidence_category)
    );
    for rel in &group.relationships {
        write_relationship(out, rel);
    }
}

fn write_relationship(out: &mut String, rel: &SelectedRelationship) {
    let _ = writeln!(
        out,
        "    - {} <-> {} | {} | confidence={} | {} | {}",
        format_repo_path(&rel.file_a),
        format_repo_path(&rel.file_b),
        format_reason(rel.reason),
        format_confidence(rel.confidence),
        format_category(rel.evidence_category),
        rel.evidence.join("; "),
    );
}

fn short_oid(oid: &str) -> &str {
    oid.get(..12).unwrap_or(oid)
}
