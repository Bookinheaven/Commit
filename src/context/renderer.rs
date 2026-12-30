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

    // 1. Minimal snapshot header (omit raw SHA/BLAKE3 hashes that waste tokens and distract models).
    let head_note = match &package.snapshot_identity.head_state {
        HeadState::Normal { branch_ref, .. } => format!("branch: {branch_ref}"),
        HeadState::Detached { .. } => "branch: detached".to_string(),
        HeadState::Unborn { branch_ref } => format!("branch: unborn ({branch_ref})"),
    };
    let _ = writeln!(out, "=== STAGED SNAPSHOT ({head_note}) ===");

    // 2. Complete staged manifest summary (independent of selection)
    let m = &package.manifest_summary;
    let deleted_regular_count = m
        .entries
        .iter()
        .filter(|e| {
            e.status == crate::git::FileStatus::Deleted
                && e.object_type == StagedObjectType::RegularFile
        })
        .count();
    let skip_deleted_bodies = deleted_regular_count >= 6;
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "=== STAGED MANIFEST ({} files, +{}, -{}) ===",
        m.total_files, m.total_additions, m.total_deletions
    );
    write_manifest_entries_compact(&mut out, &m.entries);

    // 2b. Compact multi-module overview when changes span multiple directories.
    write_module_change_overview(&mut out, &m.entries);

    // 3. Selected direct diff evidence + file metadata (ordered deterministically by content
    //    tier so source/config/test files precede docs and lockfiles).
    // When many regular files are deleted (>= 6), their deletion counts and paths are already
    // summarized in STAGED MANIFEST / DELETE-ONLY dir summaries; omitting raw `-` bodies avoids
    // 3-4x token bloat on cleanup commits (mirroring Python v0.1.0 exclude_deleted=True).
    let mut ordered_selected_files: Vec<&SelectedFileContext> =
        package.selected_files.iter().collect();
    ordered_selected_files.sort_by(|a, b| {
        (file_content_rank(&a.file_path), &a.file_path)
            .cmp(&(file_content_rank(&b.file_path), &b.file_path))
    });

    let is_skipped_deleted = |file: &SelectedFileContext| {
        skip_deleted_bodies
            && file.status == crate::git::FileStatus::Deleted
            && file.object_type == StagedObjectType::RegularFile
    };
    let rendered_file_count = ordered_selected_files
        .iter()
        .filter(|f| !is_skipped_deleted(f))
        .count();
    let skipped_selected_files = ordered_selected_files
        .len()
        .saturating_sub(rendered_file_count);
    let _ = writeln!(out);
    if skipped_selected_files > 0 {
        let _ = writeln!(
            out,
            "=== DIRECT DIFF EVIDENCE (category: DirectDiff, rendered: {rendered_file_count}, selected: {}/{}, {skipped_selected_files} deleted omitted; summarized above) ===",
            package.stats.selected_file_count, package.stats.total_manifest_files
        );
    } else if skip_deleted_bodies {
        let _ = writeln!(
            out,
            "=== DIRECT DIFF EVIDENCE (category: DirectDiff, rendered: {rendered_file_count}, selected: {}/{}, {deleted_regular_count} deleted summarized above) ===",
            package.stats.selected_file_count, package.stats.total_manifest_files
        );
    } else {
        let _ = writeln!(
            out,
            "=== DIRECT DIFF EVIDENCE (category: DirectDiff, files: {}/{}) ===",
            package.stats.selected_file_count, package.stats.total_manifest_files
        );
    }
    for file in &ordered_selected_files {
        if is_skipped_deleted(file) {
            continue;
        }
        write_file_header(&mut out, file);
        for hunk in &file.hunks {
            write_hunk(&mut out, hunk);
        }
    }

    // 4. Syntactic AST symbols (strictly separated from DirectDiff & HeuristicGrouping)
    let rendered_symbol_count: usize = ordered_selected_files
        .iter()
        .filter(|f| !is_skipped_deleted(f))
        .map(|f| f.symbols.len())
        .sum();
    if rendered_symbol_count > 0 {
        let _ = writeln!(out);
        if rendered_symbol_count < package.stats.selected_symbols {
            let _ = writeln!(
                out,
                "=== CHANGED SYMBOLS (category: SyntacticAst, rendered: {rendered_symbol_count}, selected: {}/{}) ===",
                package.stats.selected_symbols, package.stats.total_changed_symbols
            );
        } else {
            let _ = writeln!(
                out,
                "=== CHANGED SYMBOLS (category: SyntacticAst, selected: {}/{}) ===",
                package.stats.selected_symbols, package.stats.total_changed_symbols
            );
        }
        for file in &ordered_selected_files {
            if is_skipped_deleted(file) {
                continue;
            }
            write_file_symbols(
                &mut out,
                &file.symbols,
                file.status == crate::git::FileStatus::Deleted,
            );
        }
    }

    // 5. Syntactic imports
    let rendered_import_count: usize = ordered_selected_files
        .iter()
        .filter(|f| !is_skipped_deleted(f))
        .map(|f| f.imports.len())
        .sum();
    if rendered_import_count > 0 {
        let _ = writeln!(out);
        if rendered_import_count < package.stats.selected_imports {
            let _ = writeln!(
                out,
                "=== IMPORTS (category: SyntacticAst, rendered: {rendered_import_count}, selected: {}/{}) ===",
                package.stats.selected_imports, package.stats.total_imports
            );
        } else {
            let _ = writeln!(
                out,
                "=== IMPORTS (category: SyntacticAst, selected: {}/{}) ===",
                package.stats.selected_imports, package.stats.total_imports
            );
        }
        for file in &ordered_selected_files {
            if is_skipped_deleted(file) {
                continue;
            }
            write_file_imports(&mut out, &file.imports);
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

    // 7. Omissions summary (only emit when something was actually partial or omitted).
    let s = &package.stats;
    if s.partial_hunks > 0
        || s.omitted_hunks > 0
        || s.omitted_symbols > 0
        || s.omitted_imports > 0
        || s.omitted_relationships > 0
    {
        let _ = writeln!(out);
        let _ = writeln!(out, "=== COVERAGE & OMISSIONS ===");
        let _ = writeln!(
            out,
            "hunks: complete={} partial={} omitted={} (total={})",
            s.complete_hunks, s.partial_hunks, s.omitted_hunks, s.total_hunks
        );
        if s.omitted_symbols > 0 || s.omitted_imports > 0 || s.omitted_relationships > 0 {
            let _ = writeln!(
                out,
                "omitted: symbols={} imports={} relationships={}",
                s.omitted_symbols, s.omitted_imports, s.omitted_relationships
            );
        }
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

/// Deterministic content-priority tier for staged repository paths.
///
/// `0` = source, tests, config, and build files.
/// `1` = documentation (`docs/`, `.md`, `.rst`, `.txt`, `.adoc`).
/// `2` = lockfiles (`Cargo.lock`, `package-lock.json`, etc.).
pub fn file_content_rank(path: &RepoPath) -> u8 {
    let raw = String::from_utf8_lossy(path.as_bytes());
    path_str_content_rank(&raw)
}

/// Deterministic content-priority tier for a raw path string (matching [`file_content_rank`]).
pub fn path_str_content_rank(path: &str) -> u8 {
    let lower = path.to_ascii_lowercase();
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
    // Build/dependency manifests using `.txt` extension belong to tier 0, not documentation.
    if file_name == "requirements.txt"
        || (file_name.starts_with("requirements-") && file_name.ends_with(".txt"))
        || file_name == "constraints.txt"
        || file_name == "cmakelists.txt"
    {
        return 0;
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

/// True when `path` represents a test/spec file (supporting evidence when production code also changed).
pub fn is_test_file_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name);
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.starts_with("spec/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/spec/")
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
}

/// Four-tier evidence-selection rank separating production source/config (0) from
/// supporting tests (1), docs (2), and lockfiles (3).
///
/// NOTE: On tests-only or docs-only commits there are no tier-0 files, so tests/docs
/// naturally receive full priority.
pub fn path_evidence_selection_tier(path: &str) -> u8 {
    match path_str_content_rank(path) {
        2 => 3, // lockfiles
        1 => 2, // docs
        _ if is_test_file_path(path) => 1,
        _ => 0,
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
        EvidenceCategory::PartialDiff => "PartialDiff",
        EvidenceCategory::ManifestSummary => "ManifestSummary",
        EvidenceCategory::SyntacticAst => "SyntacticAst",
        EvidenceCategory::HeuristicGrouping => "HeuristicGrouping",
        EvidenceCategory::HierarchicalSummary => "HierarchicalSummary",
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

/// Render manifest entries compactly when a repository change contains many
/// deletion-only regular files, aggregating pure-deletion subtrees while
/// keeping every non-deletion, binary, symlink, submodule, or detailed file
/// individually listed with exact counts preserved.
fn write_manifest_entries_compact(out: &mut String, entries: &[ManifestSummaryEntry]) {
    use crate::git::FileStatus;
    use std::collections::{BTreeMap, BTreeSet};

    let deleted_regular_count = entries
        .iter()
        .filter(|e| {
            e.status == FileStatus::Deleted && e.object_type == StagedObjectType::RegularFile
        })
        .count();

    if deleted_regular_count < 6 {
        for entry in entries {
            write_manifest_entry(out, entry);
        }
        return;
    }

    // Group deletion-only regular files by immediate directory first.
    let mut del_by_dir: BTreeMap<String, Vec<&ManifestSummaryEntry>> = BTreeMap::new();
    let mut kept_individual: Vec<&ManifestSummaryEntry> = Vec::new();
    for entry in entries {
        if entry.status == FileStatus::Deleted && entry.object_type == StagedObjectType::RegularFile
        {
            let path_str = canonical_path_id(&entry.path);
            let dir = path_str
                .rsplit_once('/')
                .map(|(d, _)| d.to_string())
                .unwrap_or_default();
            del_by_dir.entry(dir).or_default().push(entry);
        } else {
            kept_individual.push(entry);
        }
    }

    // First emit all non-deletion / detailed entries individually so modifications are never buried.
    for entry in kept_individual {
        write_manifest_entry(out, entry);
    }

    // Promote deletion directories into top-level subtree summaries when many subdirs share a root.
    let mut small_dirs: Vec<(String, Vec<&ManifestSummaryEntry>)> = Vec::new();
    let mut by_top_root: BTreeMap<String, (BTreeSet<String>, Vec<&ManifestSummaryEntry>)> =
        BTreeMap::new();
    for (dir, list) in del_by_dir {
        if dir.is_empty() || list.len() < 3 {
            small_dirs.push((dir, list));
        } else {
            let root = dir.split('/').next().unwrap_or(&dir).to_string();
            let entry = by_top_root.entry(root).or_default();
            entry.0.insert(dir);
            entry.1.extend(list);
        }
    }

    // Emit small deletion groups individually (keeps exact file paths visible).
    for (_dir, list) in small_dirs {
        for entry in list {
            write_manifest_entry(out, entry);
        }
    }

    // Emit compact subtree summaries (clearly labeled ManifestSummary).
    for (root, (subdirs, files)) in by_top_root {
        let total_files = files.len();
        let total_del_lines: u64 = files.iter().filter_map(|e| e.deletions).sum();
        let bin_count = files
            .iter()
            .filter(|e| e.object_type == StagedObjectType::BinaryFile)
            .count();
        if subdirs.len() > 1 {
            let _ = writeln!(
                out,
                "DELETE-ONLY [dir summary] {root}/ ({total_files} files REMOVED across {} subdirs, -{total_del_lines} lines, {bin_count} binary; NO files or functions added) [summary-only, ManifestSummary]",
                subdirs.len()
            );
        } else {
            let dir_name = subdirs.iter().next().cloned().unwrap_or(root);
            let _ = writeln!(
                out,
                "DELETE-ONLY [dir summary] {dir_name}/ ({total_files} files REMOVED, -{total_del_lines} lines, {bin_count} binary; NO files or functions added) [summary-only, ManifestSummary]"
            );
        }
    }
}

/// Emit a compact deterministic module-level overview when non-deleted changes
/// span multiple directories (`>= 2` dirs and `>= 6` non-deleted files).
fn write_module_change_overview(out: &mut String, entries: &[ManifestSummaryEntry]) {
    use crate::git::FileStatus;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct ModAgg {
        files: usize,
        added: usize,
        modified: usize,
        renamed: usize,
        add_lines: u64,
        del_lines: u64,
        symbols: Vec<String>,
    }

    let mut by_dir: BTreeMap<String, ModAgg> = BTreeMap::new();
    let mut non_deleted_count = 0usize;
    for e in entries {
        if e.status == FileStatus::Deleted {
            continue;
        }
        non_deleted_count += 1;
        let p = canonical_path_id(&e.path);
        let dir = p
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_else(|| "(root)".to_string());
        let agg = by_dir.entry(dir).or_default();
        agg.files += 1;
        match e.status {
            FileStatus::Added => agg.added += 1,
            FileStatus::Modified | FileStatus::TypeChanged => agg.modified += 1,
            FileStatus::Renamed | FileStatus::Copied => agg.renamed += 1,
            FileStatus::Deleted | FileStatus::Unmerged => {}
        }
        agg.add_lines += e.additions.unwrap_or(0);
        agg.del_lines += e.deletions.unwrap_or(0);
        for s in &e.top_changed_symbols {
            if agg.symbols.len() < 4 && !agg.symbols.contains(s) {
                agg.symbols.push(s.clone());
            }
        }
    }

    if by_dir.len() < 2 || non_deleted_count < 6 {
        return;
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "=== MODULE CHANGE OVERVIEW ({} modules, {} non-deleted files; deterministic manifest grouping, NOT compiler-verified) ===",
        by_dir.len(),
        non_deleted_count
    );
    for (dir, agg) in by_dir {
        let mut counts = Vec::new();
        if agg.added > 0 {
            counts.push(format!("A={}", agg.added));
        }
        if agg.modified > 0 {
            counts.push(format!("M={}", agg.modified));
        }
        if agg.renamed > 0 {
            counts.push(format!("R/C={}", agg.renamed));
        }
        let sym_note = if agg.symbols.is_empty() {
            String::new()
        } else {
            format!(" | syms: {}", agg.symbols.join(", "))
        };
        let _ = writeln!(
            out,
            "  - {dir}: {} file(s) ({}), +{}/-{} lines{sym_note}",
            agg.files,
            counts.join(","),
            agg.add_lines,
            agg.del_lines
        );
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
    let rename_note = match &file.old_path {
        Some(old) if file.status == crate::git::FileStatus::Renamed => {
            format!(" (RENAMED from {})", format_repo_path(old))
        }
        Some(old) => format!(" <- {}", format_repo_path(old)),
        None => String::new(),
    };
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

/// Render symbols pairing Old/New entries for the same declaration so unchanged
/// signatures emit a single `(modified, ...)` line instead of duplicate `(old)`/`(new)`
/// lines that small models frequently misread as `"Renamed X to X"`.
fn write_file_symbols(out: &mut String, symbols: &[SelectedSymbol], file_deleted: bool) {
    use std::collections::BTreeMap;

    type SymKey<'a> = (&'a [u8], &'static str, Option<&'a str>, &'a str);
    let mut old_by_key: BTreeMap<SymKey<'_>, &SelectedSymbol> = BTreeMap::new();
    let mut new_by_key: BTreeMap<SymKey<'_>, &SelectedSymbol> = BTreeMap::new();
    let mut order: Vec<SymKey<'_>> = Vec::new();
    let mut seen: std::collections::BTreeSet<SymKey<'_>> = std::collections::BTreeSet::new();

    for sym in symbols {
        let key: SymKey<'_> = (
            sym.file_path.as_bytes(),
            format_symbol_kind(sym.kind),
            sym.parent.as_deref(),
            sym.name.as_str(),
        );
        if seen.insert(key) {
            order.push(key);
        }
        match sym.side {
            SourceSide::Old => {
                old_by_key.entry(key).or_insert(sym);
            }
            SourceSide::New => {
                new_by_key.entry(key).or_insert(sym);
            }
        }
    }

    for key in order {
        match (old_by_key.get(&key), new_by_key.get(&key)) {
            (Some(old_s), Some(new_s)) => {
                let parent = new_s
                    .parent
                    .as_deref()
                    .map(|p| format!("{p}::"))
                    .unwrap_or_default();
                let old_sig = escape_control_chars(&old_s.signature);
                let new_sig = escape_control_chars(&new_s.signature);
                if old_sig == new_sig {
                    let _ = writeln!(
                        out,
                        "  {} (modified, {} {}{}): {new_sig}",
                        format_repo_path(&new_s.file_path),
                        format_symbol_kind(new_s.kind),
                        parent,
                        new_s.name,
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  {} (sig changed, {} {}{}): {old_sig} -> {new_sig}",
                        format_repo_path(&new_s.file_path),
                        format_symbol_kind(new_s.kind),
                        parent,
                        new_s.name,
                    );
                }
            }
            (Some(old_s), None) => {
                write_symbol(out, old_s, file_deleted);
            }
            (None, Some(new_s)) => {
                write_symbol(out, new_s, false);
            }
            (None, None) => {}
        }
    }
}

fn write_symbol(out: &mut String, sym: &SelectedSymbol, file_deleted: bool) {
    let parent = sym
        .parent
        .as_deref()
        .map(|p| format!("{p}::"))
        .unwrap_or_default();
    let side_label = if file_deleted && sym.side == SourceSide::Old {
        "REMOVED"
    } else {
        format_side(sym.side)
    };
    let _ = writeln!(
        out,
        "  {} ({side_label}, {} {}{}): {}",
        format_repo_path(&sym.file_path),
        format_symbol_kind(sym.kind),
        parent,
        sym.name,
        escape_control_chars(&sym.signature),
    );
}

fn write_file_imports(out: &mut String, imports: &[SelectedImport]) {
    use std::collections::BTreeMap;

    type ImpKey<'a> = (&'a [u8], &'a str);
    let mut old_by_key: BTreeMap<ImpKey<'_>, &SelectedImport> = BTreeMap::new();
    let mut new_by_key: BTreeMap<ImpKey<'_>, &SelectedImport> = BTreeMap::new();
    let mut order: Vec<ImpKey<'_>> = Vec::new();
    let mut seen: std::collections::BTreeSet<ImpKey<'_>> = std::collections::BTreeSet::new();

    for imp in imports {
        let key: ImpKey<'_> = (imp.file_path.as_bytes(), imp.raw_statement.as_str());
        if seen.insert(key) {
            order.push(key);
        }
        match imp.side {
            SourceSide::Old => {
                old_by_key.entry(key).or_insert(imp);
            }
            SourceSide::New => {
                new_by_key.entry(key).or_insert(imp);
            }
        }
    }

    for key in order {
        match (old_by_key.get(&key), new_by_key.get(&key)) {
            (Some(_), Some(new_i)) => {
                let _ = writeln!(
                    out,
                    "  {} (unchanged): {}",
                    format_repo_path(&new_i.file_path),
                    escape_control_chars(&new_i.raw_statement),
                );
            }
            (Some(old_i), None) => write_import(out, old_i),
            (None, Some(new_i)) => write_import(out, new_i),
            (None, None) => {}
        }
    }
}

fn write_import(out: &mut String, imp: &SelectedImport) {
    let _ = writeln!(
        out,
        "  {} ({}): {}",
        format_repo_path(&imp.file_path),
        format_side(imp.side),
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
