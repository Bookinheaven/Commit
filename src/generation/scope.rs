//! Deterministic, application-owned Conventional Commit scope resolution.
//!
//! Separates commit-message prose generation from scope ownership so models
//! cannot invent arbitrary scopes such as `ThisPullRequest`, `TheEvidenceScope`,
//! `project`, or `Codebase`. Staged repository paths and configured aliases are
//! the single source of truth; when a single meaningful component cannot be
//! established, scope is omitted honestly (`None`).

use crate::context::ManifestSummaryEntry;
use crate::generation::model::{CommitConvention, CommitConventionRules};
use crate::generation::prompt::MAX_CONVENTIONAL_SCOPE_CHARS;
use std::collections::BTreeSet;

/// Common repository root folders that are NOT meaningful component scopes
/// unless explicitly mapped via `rules.scope_aliases`.
const COMMON_REPO_ROOTS: &[&str] = &[
    "src", "lib", "app", "pkg", "crates", "internal", "packages", "source",
];

/// Generic / prompt-meta / commit-type words never accepted as inferred scopes.
const GENERIC_NON_SCOPES: &[&str] = &[
    "thispullrequest",
    "pullrequest",
    "pull_request",
    "pr",
    "theevidencescope",
    "evidencescope",
    "evidence",
    "codebase",
    "changes",
    "change",
    "project",
    "repo",
    "repository",
    "module",
    "modules",
    "file",
    "files",
    "commit",
    "update",
    "updates",
    "staged",
    "untrusted",
    "misc",
    "general",
    "all",
    "other",
    "various",
    "refactor",
    "feat",
    "fix",
    "chore",
    "style",
    "docs",
    "test",
    "tests",
    "perf",
    "build",
    "ci",
    "revert",
    "main",
    "mod",
    "index",
    "init",
    "__init__",
    "lib",
    "src",
];

/// Outcome of deterministic scope resolution from staged paths and rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScope {
    /// Final application-owned scope (`None` when ambiguous, cross-component, root-only, or disabled).
    pub scope: Option<String>,
    /// Concise provenance explanation describing why this scope (or `None`) was chosen.
    pub reason: String,
    /// Grounded component identifiers discovered in staged paths (used to validate feedback requests).
    pub candidate_components: Vec<String>,
}

/// Resolve a deterministic Conventional Commit scope strictly from staged manifest entries
/// and configured `rules.scope_aliases`.
///
/// Unstaged and untracked files are never seen here because callers pass only staged entries.
pub fn resolve_deterministic_scope(
    entries: &[ManifestSummaryEntry],
    rules: &CommitConventionRules,
) -> ResolvedScope {
    if rules.convention != CommitConvention::ConventionalCommits {
        return ResolvedScope {
            scope: None,
            reason: "custom convention active; scope ownership not applied".to_string(),
            candidate_components: Vec::new(),
        };
    }
    if !rules.allow_scope {
        return ResolvedScope {
            scope: None,
            reason: "scopes disabled by convention rules".to_string(),
            candidate_components: Vec::new(),
        };
    }
    if entries.is_empty() {
        return ResolvedScope {
            scope: None,
            reason: "no staged entries available".to_string(),
            candidate_components: Vec::new(),
        };
    }

    let mut primary_components: BTreeSet<String> = BTreeSet::new();
    let mut auxiliary_components: BTreeSet<String> = BTreeSet::new();
    let mut all_grounded: BTreeSet<String> = BTreeSet::new();
    let mut unmapped_root_file = false;

    for entry in entries {
        let raw_path = entry.path.display_lossy();
        let norm_path = raw_path.replace('\\', "/");

        // 1. Configured alias match (longest prefix wins).
        if let Some(alias) = match_configured_alias(&norm_path, &rules.scope_aliases) {
            all_grounded.insert(alias.clone());
            primary_components.insert(alias);
            continue;
        }

        // 2. Extract meaningful component from repository path structure.
        match extract_path_component(&norm_path) {
            PathComponent::Primary(comp) => {
                all_grounded.insert(comp.clone());
                primary_components.insert(comp);
            }
            PathComponent::Auxiliary(aux) => {
                all_grounded.insert(aux.clone());
                auxiliary_components.insert(aux);
            }
            PathComponent::RootOrUnscoped => {
                unmapped_root_file = true;
            }
        }
    }

    let candidate_components: Vec<String> = all_grounded.into_iter().collect();

    if primary_components.len() == 1 {
        let only = primary_components.iter().next().cloned().expect("len == 1");
        // If there are unrelated root-level code files outside this component (e.g. `src/main.rs`),
        // only omit when NOT solely auxiliary docs/tests.
        if unmapped_root_file {
            return ResolvedScope {
                scope: None,
                reason: format!(
                    "changes span '{only}' and unscoped root-level file(s); omitting scope"
                ),
                candidate_components,
            };
        }
        return ResolvedScope {
            scope: Some(only.clone()),
            reason: if auxiliary_components.is_empty() {
                format!("all staged paths belong to component '{only}'")
            } else {
                format!(
                    "all non-auxiliary staged paths belong to component '{only}' (+ tests/docs)"
                )
            },
            candidate_components,
        };
    }

    if primary_components.len() > 1 {
        let list: Vec<&str> = primary_components.iter().map(String::as_str).collect();
        return ResolvedScope {
            scope: None,
            reason: format!(
                "cross-component change spans {} components ({}); omitting scope",
                list.len(),
                list.join(", ")
            ),
            candidate_components,
        };
    }

    // Zero primary components: accept auxiliary scope ONLY if all entries share one aux category
    // (e.g. docs-only or tests-only commit) with no unrelated root-level files.
    if !unmapped_root_file && auxiliary_components.len() == 1 {
        let only = auxiliary_components
            .iter()
            .next()
            .cloned()
            .expect("len == 1");
        return ResolvedScope {
            scope: Some(only.clone()),
            reason: format!("all staged paths belong to '{only}'"),
            candidate_components,
        };
    }

    ResolvedScope {
        scope: None,
        reason:
            "no single meaningful component scope established from staged paths; omitting scope"
                .to_string(),
        candidate_components,
    }
}

/// Resolve scope honoring an explicit user-feedback scope request ONLY when it is
/// consistent with convention rules and grounded in staged components or configured aliases.
pub fn resolve_scope_with_feedback(
    entries: &[ManifestSummaryEntry],
    rules: &CommitConventionRules,
    user_feedback: Option<&str>,
) -> ResolvedScope {
    let base = resolve_deterministic_scope(entries, rules);
    if rules.convention != CommitConvention::ConventionalCommits || !rules.allow_scope {
        return base;
    }
    let Some(fb) = user_feedback else {
        return base;
    };
    let Some(requested) = parse_requested_scope_from_feedback(fb) else {
        return base;
    };
    if requested.eq_ignore_ascii_case("none") || requested.eq_ignore_ascii_case("null") {
        if rules.require_scope {
            return base;
        }
        return ResolvedScope {
            scope: None,
            reason: "scope omitted per explicit user feedback".to_string(),
            candidate_components: base.candidate_components,
        };
    }
    let req_norm = requested.to_ascii_lowercase();
    let is_alias_val = rules
        .scope_aliases
        .values()
        .any(|v| v.eq_ignore_ascii_case(&req_norm));
    let is_grounded = is_alias_val
        || base
            .candidate_components
            .iter()
            .any(|c| c.eq_ignore_ascii_case(&req_norm));

    if is_valid_scope_identifier(&req_norm) && is_grounded {
        ResolvedScope {
            scope: Some(req_norm.clone()),
            reason: format!(
                "explicit user-requested scope '{req_norm}' validated against staged evidence"
            ),
            candidate_components: base.candidate_components,
        }
    } else {
        ResolvedScope {
            scope: base.scope,
            reason: format!(
                "{}; ignored ungrounded feedback scope request '{requested}'",
                base.reason
            ),
            candidate_components: base.candidate_components,
        }
    }
}

/// Enforce application ownership over a Conventional Commit header's `scope`.
///
/// Unconditionally replaces or removes any model-emitted `(scope)` with `resolved_scope`.
/// Leaves `CommitConvention::Custom` subjects and non-Conventional strings untouched.
pub fn apply_deterministic_scope(
    subject: &str,
    resolved_scope: Option<&str>,
    rules: &CommitConventionRules,
) -> String {
    if rules.convention != CommitConvention::ConventionalCommits || !rules.allow_scope {
        return subject.to_string();
    }
    let Some((prefix, rest)) = subject.split_once(':') else {
        return subject.to_string();
    };
    let description = rest.trim_start();
    let (prefix_no_bang, breaking_bang) = match prefix.strip_suffix('!') {
        Some(p) => (p.trim(), true),
        None => (prefix.trim(), false),
    };
    let commit_type = if let Some((t, after)) = prefix_no_bang.split_once('(') {
        if !after.ends_with(')') {
            return subject.to_string();
        }
        t.trim()
    } else {
        prefix_no_bang
    };
    if commit_type.is_empty()
        || !commit_type
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return subject.to_string();
    }
    let scope_part = resolved_scope.map(|s| format!("({s})")).unwrap_or_default();
    let bang_part = if breaking_bang { "!" } else { "" };
    format!("{commit_type}{scope_part}{bang_part}: {description}")
}

enum PathComponent {
    Primary(String),
    Auxiliary(String),
    RootOrUnscoped,
}

fn match_configured_alias(
    norm_path: &str,
    aliases: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    if aliases.is_empty() {
        return None;
    }
    let lower_path = norm_path.to_ascii_lowercase();
    let mut best: Option<(usize, String)> = None;
    for (raw_key, raw_val) in aliases {
        let key = raw_key
            .trim()
            .trim_matches('/')
            .replace('\\', "/")
            .to_ascii_lowercase();
        let val = raw_val.trim().to_ascii_lowercase();
        if key.is_empty() || !is_valid_scope_identifier(&val) {
            continue;
        }
        let matched = lower_path == key
            || lower_path.starts_with(&format!("{key}/"))
            || lower_path.split('/').any(|seg| seg == key);
        if matched && best.as_ref().is_none_or(|(len, _)| key.len() > *len) {
            best = Some((key.len(), val));
        }
    }
    best.map(|(_, v)| v)
}

fn extract_path_component(norm_path: &str) -> PathComponent {
    let lower = norm_path.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return PathComponent::RootOrUnscoped;
    }

    // Well-known auxiliary paths (docs, tests, CI, deps).
    let file_name = *parts.last().expect("non-empty");
    if parts.len() == 1 {
        if file_name.ends_with(".md") || file_name.ends_with(".txt") || file_name == "license" {
            return PathComponent::Auxiliary("docs".to_string());
        }
        if matches!(
            file_name,
            "cargo.toml"
                | "cargo.lock"
                | "package.json"
                | "package-lock.json"
                | "pyproject.toml"
                | "requirements.txt"
        ) {
            return PathComponent::Primary("deps".to_string());
        }
        return PathComponent::RootOrUnscoped;
    }

    let first = parts[0];
    if first == ".github" {
        return PathComponent::Primary("ci".to_string());
    }
    if first == "docs" || first == "doc" {
        return PathComponent::Auxiliary("docs".to_string());
    }
    if first == "tests" || first == "test" || first == "spec" {
        return PathComponent::Auxiliary("tests".to_string());
    }

    // Common repo roots (e.g. `src/`, `lib/`, `crates/`): descend one level!
    if COMMON_REPO_ROOTS.contains(&first) {
        if parts.len() == 2 {
            // File directly under `src/` (e.g. `src/main.rs`, `src/lib.rs`, `src/config.py`).
            let stem = file_name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(file_name);
            if matches!(
                stem,
                "main" | "lib" | "mod" | "index" | "init" | "__init__" | "app"
            ) {
                return PathComponent::RootOrUnscoped;
            }
            if is_valid_inferred_scope(stem) {
                return PathComponent::Primary(stem.to_string());
            }
            return PathComponent::RootOrUnscoped;
        }
        let comp = parts[1];
        return if is_valid_inferred_scope(comp) {
            PathComponent::Primary(comp.to_string())
        } else {
            PathComponent::RootOrUnscoped
        };
    }

    // Non-root top directory (e.g. `legacy/pkg_0/mod_0.py` -> `legacy`).
    if is_valid_inferred_scope(first) {
        PathComponent::Primary(first.to_string())
    } else {
        PathComponent::RootOrUnscoped
    }
}

fn is_valid_inferred_scope(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    is_valid_scope_identifier(&lower) && !GENERIC_NON_SCOPES.contains(&lower.as_str())
}

fn is_valid_scope_identifier(s: &str) -> bool {
    if s.is_empty() || s.chars().count() > MAX_CONVENTIONAL_SCOPE_CHARS {
        return false;
    }
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_requested_scope_from_feedback(feedback: &str) -> Option<String> {
    let lower = feedback.to_ascii_lowercase();
    for needle in ["use scope ", "scope: ", "scope="] {
        if let Some(pos) = lower.find(needle) {
            let rest = feedback[pos + needle.len()..].trim_start();
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    // Also recognize explicit `feat(auth)` / `fix(parser)` hints in user feedback.
    if let Some(open) = feedback.find('(')
        && let Some(close_rel) = feedback[open + 1..].find(')')
    {
        let inner = feedback[open + 1..open + 1 + close_rel].trim();
        let before = feedback[..open].split_whitespace().last().unwrap_or("");
        if matches!(
            before.to_ascii_lowercase().as_str(),
            "feat"
                | "fix"
                | "refactor"
                | "docs"
                | "style"
                | "perf"
                | "test"
                | "build"
                | "ci"
                | "chore"
                | "revert"
        ) && !inner.is_empty()
            && !inner.contains(char::is_whitespace)
        {
            return Some(inner.to_string());
        }
    }
    None
}
