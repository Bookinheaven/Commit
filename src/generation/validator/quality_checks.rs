//! Pure semantic, scope, convention, and provenance-aware metadata-leak validation checks.

use crate::context::ContextPackage;
use crate::generation::model::CommitConventionRules;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ConventionalHeader {
    pub(super) commit_type: String,
    pub(super) scope: Option<String>,
    pub(super) breaking_bang: bool,
    pub(super) description: String,
}

pub(super) fn parse_conventional_header(subject: &str) -> Option<ConventionalHeader> {
    let (prefix, rest) = subject.split_once(':')?;
    let description = rest.trim_start().to_string();
    let (prefix_no_bang, breaking_bang) = match prefix.strip_suffix('!') {
        Some(p) => (p, true),
        None => (prefix, false),
    };

    let (commit_type, scope) = if let Some(open) = prefix_no_bang.find('(') {
        let close = prefix_no_bang.strip_suffix(')')?;
        let t = &close[..open];
        let s = &close[open + 1..];
        if s.is_empty() || s.contains('(') || s.contains(')') {
            return None;
        }
        (t, Some(s.to_string()))
    } else {
        (prefix_no_bang, None)
    };

    if commit_type.is_empty()
        || !commit_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }

    Some(ConventionalHeader {
        commit_type: commit_type.to_string(),
        scope,
        breaking_bang,
        description,
    })
}

pub(super) fn has_malformed_control_char(s: &str, allow_newline: bool) -> bool {
    s.chars().any(|c| {
        if allow_newline && (c == '\n' || c == '\r' || c == '\t') {
            return false;
        }
        c.is_control()
    })
}

pub(super) fn has_duplicate_type_prefix(description: &str, commit_type: &str) -> bool {
    let trimmed = description.trim_start();
    let lower_desc = trimmed.to_ascii_lowercase();
    let lower_type = commit_type.to_ascii_lowercase();
    if let Some(rest) = lower_desc.strip_prefix(&lower_type) {
        return rest.starts_with(':') || rest.starts_with('(') || rest.starts_with('!');
    }
    false
}

pub(super) fn validate_conventional_scope(scope: &str) -> Option<&'static str> {
    if scope.chars().count() > crate::generation::prompt::MAX_CONVENTIONAL_SCOPE_CHARS {
        return Some("scope exceeds 24 characters (looks like prose, not a short identifier)");
    }
    if scope.chars().any(char::is_whitespace) {
        return Some("scope must not contain whitespace or sentences");
    }
    if scope.contains('/') || scope.contains('\\') {
        return Some("scope must not be a full file path containing slashes");
    }
    if scope.contains('.') {
        return Some("scope must not contain dots, file extensions, or sentence punctuation");
    }
    let mut bytes = scope.bytes();
    let Some(first) = bytes.next() else {
        return Some("scope must not be empty");
    };
    if !first.is_ascii_alphanumeric()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(
            "scope must start with an ASCII letter or digit and contain only ASCII letters, digits, '-', or '_'",
        );
    }
    None
}

pub(super) fn is_prompt_leak_scope(scope: &str, context_package: &ContextPackage) -> bool {
    let lower = scope.to_ascii_lowercase();
    // Never reject a scope that literally matches a staged directory or file stem.
    if is_scope_in_manifest_paths(&lower, context_package) {
        return false;
    }
    const PROMPT_LEAK_SUBSTRINGS: &[&str] = &[
        "evidencescope",
        "theevidence",
        "untrustedevidence",
        "stagedevidence",
        "stagedchanges",
        "thiscommit",
        "thispullrequest",
        "pullrequest",
        "commitscope",
        "modulechanges",
        "codebaseanalysis",
    ];
    if PROMPT_LEAK_SUBSTRINGS.iter().any(|pat| lower.contains(pat)) {
        return true;
    }
    // Count CamelCase word transitions (e.g. `TheEvidenceScope` -> 3 uppercase starts).
    let mut transitions = 0usize;
    let mut prev_lower = false;
    for ch in scope.chars() {
        if ch.is_ascii_uppercase() && prev_lower {
            transitions += 1;
        }
        prev_lower = ch.is_ascii_lowercase();
    }
    transitions >= 2
}

pub(super) fn is_scope_in_manifest_paths(
    scope_lower: &str,
    context_package: &ContextPackage,
) -> bool {
    let norm = scope_lower.replace('-', "_");
    for entry in &context_package.manifest_summary.entries {
        let p = entry.path.display_lossy().to_ascii_lowercase();
        for seg in p.split('/') {
            let seg_norm = seg.replace('-', "_");
            let stem = seg_norm
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(&seg_norm);
            if seg_norm == norm || stem == norm {
                return true;
            }
        }
    }
    false
}

pub(super) fn is_scope_grounded(
    scope: &str,
    context_package: &ContextPackage,
    rules: &CommitConventionRules,
) -> bool {
    let lower = scope.to_ascii_lowercase();
    if rules
        .scope_aliases
        .values()
        .any(|v| v.eq_ignore_ascii_case(&lower))
    {
        return true;
    }
    if is_scope_in_manifest_paths(&lower, context_package) {
        return true;
    }
    let entries = &context_package.manifest_summary.entries;
    if entries.is_empty() {
        return true;
    }
    let paths: Vec<String> = entries
        .iter()
        .map(|e| e.path.display_lossy().to_ascii_lowercase())
        .collect();
    match lower.as_str() {
        "docs" | "doc" | "readme" => paths
            .iter()
            .any(|p| p.ends_with(".md") || p.ends_with(".txt") || p.contains("docs/")),
        "test" | "tests" => paths
            .iter()
            .any(|p| p.contains("test") || p.contains("spec")),
        "deps" | "cargo" => paths.iter().any(|p| {
            p.ends_with("cargo.toml")
                || p.ends_with("cargo.lock")
                || p.ends_with("package.json")
                || p.ends_with("package-lock.json")
                || p.ends_with("pyproject.toml")
        }),
        "ci" => paths.iter().any(|p| p.contains(".github/")),
        "config" | "cfg" => paths.iter().any(|p| {
            p.contains("config")
                || p.ends_with(".toml")
                || p.ends_with(".yaml")
                || p.ends_with(".yml")
                || p.ends_with(".json")
        }),
        "build" => paths.iter().any(|p| {
            p.ends_with("cargo.toml")
                || p.ends_with("build.rs")
                || p.ends_with("makefile")
                || p.contains("install.")
        }),
        _ => false,
    }
}

pub(super) fn subject_lists_multiple_symbols(description: &str) -> bool {
    // Identify tokens that look like code identifiers (snake_case, backticked, or CamelCase).
    let mut symbols: Vec<String> = Vec::new();
    for raw in description.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let tok = raw.trim_matches(|c: char| matches!(c, '`' | '\'' | '"' | '(' | ')' | ':' | '.'));
        if tok.is_empty() {
            continue;
        }
        let is_backticked = raw.starts_with('`') && raw.contains('`');
        let is_snake = tok.contains('_') && tok.len() >= 4;
        let is_camel = tok.len() >= 5
            && tok.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && tok.chars().skip(1).any(|c| c.is_ascii_uppercase())
            && tok.chars().any(|c| c.is_ascii_lowercase())
            && tok.chars().all(|c| c.is_ascii_alphanumeric());
        if (is_backticked || is_snake || is_camel)
            && !symbols.iter().any(|s| s.eq_ignore_ascii_case(tok))
        {
            symbols.push(tok.to_string());
        }
    }
    symbols.len() >= 2
}

pub(super) fn normalize_sentence_for_cmp(s: &str) -> String {
    s.trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Canonical check for Conventional Commit subjects that repeat their commit type as the
/// opening verb (e.g. `refactor: Refactor parser`) or redundantly say `new feature` for `feat`.
pub fn has_subject_repeats_type(subject: &str) -> Option<String> {
    let (subj_prefix, subj_rest) = subject.split_once(':')?;
    let cc_type = subj_prefix
        .split_once('(')
        .map(|(t, _)| t)
        .unwrap_or(subj_prefix)
        .trim_end_matches('!')
        .trim();
    if cc_type.is_empty() {
        return None;
    }
    let first_word = subj_rest.split_whitespace().next().unwrap_or("");
    let rest_low = subj_rest.to_ascii_lowercase();
    if first_word.eq_ignore_ascii_case(cc_type) {
        return Some(format!(
            "subject verb '{first_word}' repeats commit type '{cc_type}'"
        ));
    }
    if cc_type.eq_ignore_ascii_case("feat") && rest_low.contains("new feature") {
        return Some("subject redundantly says 'new feature' for commit type 'feat'".to_string());
    }
    None
}

/// Canonical generic filler phrases rejected by quality-gate validation.
pub const GENERIC_BULLET_PHRASES: &[&str] = &[
    "updated various components",
    "various updates",
    "misc changes",
    "minor updates",
    "updated multiple files",
    "general improvements",
    "enhancements to ",
    "modularize and add new features",
];

/// True when a bullet matches canonical generic filler phrasing.
pub fn is_generic_bullet_text(text: &str) -> bool {
    let bl = text.to_ascii_lowercase();
    GENERIC_BULLET_PHRASES.iter().any(|p| bl.contains(p))
}

/// True when a line leaks internal heuristic relationship metadata instead of describing a change.
pub fn is_relationship_noise_line(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    text.contains("<->")
        || low.contains("shared changed symbol")
        || low.contains("sharedchangedsymbol")
        || low.contains("heuristicgrouping")
        || low.contains("importdependency")
        || low.contains("testimplementationpair")
        || low.contains("sharedmoduledirectory")
}

/// Internal Commit pipeline/prompt section tokens that should not appear in commit messages
/// unless genuinely grounded in staged repository evidence.
pub const INTERNAL_METADATA_TOKENS: &[&str] = &[
    "syntactic_ast",
    "syntacticast",
    "manifest_summary",
    "manifestsummary",
    "direct_diff",
    "directdiff",
    "partial_diff",
    "partialdiff",
    "heuristic_grouping",
    "heuristicgrouping",
    "hierarchical_summary",
    "hierarchicalsummary",
    "valid evidence ids",
    "cross-module relationships",
    "untrusted staged evidence",
];

/// Provenance-aware check for internal analysis metadata leaked into generated commit prose.
///
/// If the staged snapshot itself defines or modifies a symbol/path/diff line containing
/// the token (e.g., Commit's own repo editing `DirectDiff` or `ManifestSummary`), it is
/// treated as grounded project evidence and NOT flagged.
pub fn find_internal_metadata_leak(text: &str, context_package: &ContextPackage) -> Option<String> {
    let text_low = text.to_ascii_lowercase();

    // Build grounding corpus strictly from staged manifest paths, changed symbols, and selected diff lines.
    let is_grounded = |needle_low: &str| -> bool {
        if context_package.manifest_summary.entries.iter().any(|e| {
            e.path
                .display_lossy()
                .to_ascii_lowercase()
                .contains(needle_low)
                || e.top_changed_symbols
                    .iter()
                    .any(|s| s.to_ascii_lowercase().contains(needle_low))
                || e.change_note.to_ascii_lowercase().contains(needle_low)
        }) {
            return true;
        }
        context_package.selected_files.iter().any(|f| {
            f.symbols
                .iter()
                .any(|s| s.name.to_ascii_lowercase().contains(needle_low))
                || f.hunks.iter().any(|h| {
                    h.lines.iter().any(|l| {
                        String::from_utf8_lossy(&l.bytes)
                            .to_ascii_lowercase()
                            .contains(needle_low)
                    })
                })
        })
    };

    for &tok in INTERNAL_METADATA_TOKENS {
        if text_low.contains(tok) && !is_grounded(tok) {
            // Preserve the original casing excerpt for diagnostics when found.
            let excerpt = text_low
                .find(tok)
                .map(|idx| text[idx..idx + tok.len()].to_string())
                .unwrap_or_else(|| tok.to_string());
            return Some(excerpt);
        }
    }

    // Raw internal evidence/partition ID prefixes (never legitimate prose unless grounded).
    for prefix in ["sym:", "imp:", "part:"] {
        if let Some(pos) = text_low.find(prefix) {
            let token: String = text[pos..]
                .chars()
                .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | ')' | ']' | '"'))
                .collect();
            if token.len() > prefix.len() + 2 && !is_grounded(&token.to_ascii_lowercase()) {
                return Some(token);
            }
        }
    }
    None
}

/// True when the overview paragraph embeds 3+ implementation bullets verbatim.
pub fn overview_concatenates_bullets(overview: &str, bullet_texts: &[String]) -> bool {
    let ov_low = overview.to_ascii_lowercase();
    let count = bullet_texts
        .iter()
        .filter(|bt| {
            let bl = bt.to_ascii_lowercase();
            bl.len() >= 16 && ov_low.contains(&bl)
        })
        .count();
    count >= 3
}
