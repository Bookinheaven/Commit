//! Deterministic commit-message validation separated from generation.
//!
//! Never mutates or silently rewrites a candidate. Distinguishes hard validation
//! errors from advisory warnings and explicitly notes that deterministic checks
//! cannot prove semantic truth (human review remains required).

use crate::context::ContextPackage;
use crate::generation::model::{
    CandidateValidation, CommitConvention, CommitConventionRules, CommitMessage, EvidenceReference,
    MessageStyle, ValidationIssue, ValidationSeverity, ValidationStatus, ValidationWarning,
};
use crate::generation::prompt::EvidenceCatalog;

const VAGUE_SUBJECTS: &[&str] = &[
    "update",
    "updates",
    "change",
    "changes",
    "fix",
    "fix bug",
    "bug fix",
    "wip",
    "misc",
    "stuff",
    "minor changes",
    "various changes",
    "temp",
    "cleanup",
];

/// Validate a parsed candidate message using the default [`MessageStyle::Detailed`] rules.
pub fn validate_candidate(
    message: &CommitMessage,
    raw_evidence_ids: &[String],
    catalog: &EvidenceCatalog,
    rules: &CommitConventionRules,
    context_package: &ContextPackage,
) -> (Vec<EvidenceReference>, CandidateValidation) {
    validate_candidate_with_style(
        message,
        raw_evidence_ids,
        catalog,
        rules,
        context_package,
        MessageStyle::Detailed,
    )
}

/// Validate a parsed candidate message and its claimed evidence IDs with explicit `style`.
///
/// Never mutates or silently rewrites candidates. Deterministic checks cannot prove
/// semantic truth; `review_required` is always `true`.
pub fn validate_candidate_with_style(
    message: &CommitMessage,
    raw_evidence_ids: &[String],
    catalog: &EvidenceCatalog,
    rules: &CommitConventionRules,
    context_package: &ContextPackage,
    style: MessageStyle,
) -> (Vec<EvidenceReference>, CandidateValidation) {
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    let mut unknown_evidence_ids = Vec::new();
    let mut evidence_refs = Vec::with_capacity(raw_evidence_ids.len());
    let mut verified_evidence_count = 0usize;
    let mut direct_diff_evidence_count = 0usize;
    let mut partial_diff_evidence_count = 0usize;
    let mut manifest_summary_only_evidence_count = 0usize;
    let mut hierarchical_summary_evidence_count = 0usize;

    // 1. Validate evidence references against the actual compiled ContextPackage catalogue.
    for id in raw_evidence_ids {
        match catalog.lookup(id) {
            Some(category) => {
                verified_evidence_count += 1;
                match category {
                    crate::analysis::EvidenceCategory::DirectDiff => {
                        direct_diff_evidence_count += 1;
                    }
                    crate::analysis::EvidenceCategory::PartialDiff => {
                        partial_diff_evidence_count += 1;
                    }
                    crate::analysis::EvidenceCategory::ManifestSummary => {
                        manifest_summary_only_evidence_count += 1;
                    }
                    crate::analysis::EvidenceCategory::HierarchicalSummary => {
                        hierarchical_summary_evidence_count += 1;
                    }
                    _ => {}
                }
                evidence_refs.push(EvidenceReference {
                    id: id.clone(),
                    verified: true,
                    category: Some(category),
                });
            }
            None => {
                unknown_evidence_ids.push(id.clone());
                evidence_refs.push(EvidenceReference {
                    id: id.clone(),
                    verified: false,
                    category: None,
                });
                issues.push(ValidationIssue {
                    code: "unknown_evidence_id",
                    severity: ValidationSeverity::Error,
                    field: "evidence_ids",
                    message: format!("evidence reference '{id}' does not exist in context package"),
                });
            }
        }
    }

    if evidence_refs.is_empty() && !catalog.is_empty() {
        warnings.push(ValidationWarning {
            code: "missing_evidence_references",
            field: "evidence_ids",
            message: "candidate did not cite any supporting evidence IDs from context".to_string(),
        });
    } else if manifest_summary_only_evidence_count > 0
        && direct_diff_evidence_count == 0
        && partial_diff_evidence_count == 0
        && hierarchical_summary_evidence_count == 0
    {
        warnings.push(ValidationWarning {
            code: "manifest_summary_only_evidence",
            field: "evidence_ids",
            message: "cited evidence references point only to compact manifest summaries (no direct diff or hierarchical summary evidence); human verification required".to_string(),
        });
    }

    // 2. Structural checks.
    if message.subject.trim().is_empty() {
        issues.push(ValidationIssue {
            code: "empty_subject",
            severity: ValidationSeverity::Error,
            field: "subject",
            message: "commit subject must not be empty".to_string(),
        });
    }
    if message.subject.contains('\n') || message.subject.contains('\r') {
        issues.push(ValidationIssue {
            code: "multiline_subject",
            severity: ValidationSeverity::Error,
            field: "subject",
            message: "commit subject must be a single line".to_string(),
        });
    }
    if has_malformed_control_char(&message.subject, false) {
        issues.push(ValidationIssue {
            code: "control_character",
            severity: ValidationSeverity::Error,
            field: "subject",
            message: "commit subject contains disallowed control characters".to_string(),
        });
    }
    if let Some(body) = &message.body {
        for p in &body.paragraphs {
            if has_malformed_control_char(p, true) {
                issues.push(ValidationIssue {
                    code: "control_character",
                    severity: ValidationSeverity::Error,
                    field: "body",
                    message: "commit body contains disallowed control characters".to_string(),
                });
                break;
            }
        }
    }

    // 3. Footer/trailer checks.
    let mut has_breaking_footer = false;
    for footer in &message.footers {
        if footer.token.trim().is_empty()
            || footer.value.trim().is_empty()
            || footer.token.chars().any(char::is_whitespace) && footer.token != "BREAKING CHANGE"
        {
            issues.push(ValidationIssue {
                code: "invalid_footer",
                severity: ValidationSeverity::Error,
                field: "footers",
                message: format!("malformed footer token/value: '{}'", footer.token),
            });
        }
        if footer.token == "BREAKING CHANGE" || footer.token == "BREAKING-CHANGE" {
            has_breaking_footer = true;
        }
        if let Some(allowed) = &rules.allowed_footer_tokens
            && !allowed.iter().any(|t| t == &footer.token)
        {
            issues.push(ValidationIssue {
                code: "disallowed_footer_token",
                severity: ValidationSeverity::Error,
                field: "footers",
                message: format!(
                    "footer token '{}' is not permitted by project rules",
                    footer.token
                ),
            });
        }
    }
    for req_tok in &rules.required_footer_tokens {
        if !message.footers.iter().any(|f| &f.token == req_tok) {
            issues.push(ValidationIssue {
                code: "missing_required_footer",
                severity: ValidationSeverity::Error,
                field: "footers",
                message: format!("missing required footer token '{req_tok}'"),
            });
        }
    }

    // 4. Convention checks.
    let mut convention_compliant = true;
    let mut parsed_cc_type: Option<String> = None;
    let mut description_for_quality = message.subject.trim().to_string();

    match rules.convention {
        CommitConvention::ConventionalCommits => {
            match parse_conventional_header(&message.subject) {
                None => {
                    convention_compliant = false;
                    issues.push(ValidationIssue {
                        code: "invalid_conventional_syntax",
                        severity: ValidationSeverity::Error,
                        field: "subject",
                        message: "subject does not match Conventional Commit syntax (<type>[(scope)][!]: <description>)".to_string(),
                    });
                }
                Some(header) => {
                    parsed_cc_type = Some(header.commit_type.clone());
                    description_for_quality = header.description.clone();
                    if !rules.allowed_types.iter().any(|t| t == &header.commit_type) {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "disallowed_type",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: format!(
                                "commit type '{}' is not in allowed types ({})",
                                header.commit_type,
                                rules.allowed_types.join(", ")
                            ),
                        });
                    }
                    if header.scope.is_some() && !rules.allow_scope {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "scope_not_allowed",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: "scopes are disallowed by project convention rules"
                                .to_string(),
                        });
                    }
                    if header.scope.is_none() && rules.require_scope {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "missing_required_scope",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: "a scope is required by project convention rules".to_string(),
                        });
                    }
                    if header.breaking_bang && !rules.allow_breaking_change_marker {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "breaking_marker_not_allowed",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: "breaking-change '!' marker is disallowed by project rules"
                                .to_string(),
                        });
                    }
                    if header.breaking_bang
                        && rules.require_breaking_footer_for_bang
                        && !has_breaking_footer
                    {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "missing_breaking_footer",
                            severity: ValidationSeverity::Error,
                            field: "footers",
                            message: "breaking '!' marker requires a BREAKING CHANGE footer"
                                .to_string(),
                        });
                    }
                    if header.description.trim().is_empty() {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "empty_conventional_description",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: "Conventional Commit description after ':' must not be empty"
                                .to_string(),
                        });
                    }
                    // Reject duplicated type prefixes such as `fix: fix(divide by zero)` or `fix: fix: ...`.
                    if has_duplicate_type_prefix(&header.description, &header.commit_type) {
                        convention_compliant = false;
                        issues.push(ValidationIssue {
                            code: "duplicate_type_prefix",
                            severity: ValidationSeverity::Error,
                            field: "subject",
                            message: format!(
                                "description repeats commit type prefix '{}' (e.g. '{}: {}(...)')",
                                header.commit_type, header.commit_type, header.commit_type
                            ),
                        });
                    }
                    // Reject malformed scopes (sentences, spaces, file paths, extensions, or prompt echoes).
                    if let Some(scope) = &header.scope {
                        if let Some(reason) = validate_conventional_scope(scope) {
                            convention_compliant = false;
                            issues.push(ValidationIssue {
                                code: "invalid_scope",
                                severity: ValidationSeverity::Error,
                                field: "subject",
                                message: format!("invalid scope '{scope}': {reason}"),
                            });
                        } else if is_prompt_leak_scope(scope, context_package) {
                            convention_compliant = false;
                            issues.push(ValidationIssue {
                                code: "invalid_scope",
                                severity: ValidationSeverity::Error,
                                field: "subject",
                                message: format!(
                                    "invalid scope '{scope}': looks like a multi-word prompt/meta phrase (prefer null or a staged component name)"
                                ),
                            });
                        } else if !is_scope_grounded(scope, context_package, rules) {
                            warnings.push(ValidationWarning {
                                code: "ungrounded_scope",
                                field: "subject",
                                message: format!(
                                    "scope '{scope}' does not match any staged directory, file stem, configured alias, or component category (prefer omitting scope)"
                                ),
                            });
                        }
                    }
                }
            }
        }
        CommitConvention::Custom => {
            if let Some(prefix) = &rules.custom_subject_prefix_required
                && !message.subject.starts_with(prefix)
            {
                convention_compliant = false;
                issues.push(ValidationIssue {
                    code: "missing_custom_prefix",
                    severity: ValidationSeverity::Error,
                    field: "subject",
                    message: format!("subject must start with required prefix '{prefix}'"),
                });
            }
        }
    }

    // 5. Configured length & body wrapping preferences (error vs advisory warning).
    if let Some(max_s) = rules.max_subject_chars {
        let len = message.subject.chars().count();
        if len > max_s {
            if rules.enforce_subject_length_as_error {
                convention_compliant = false;
                issues.push(ValidationIssue {
                    code: "subject_too_long",
                    severity: ValidationSeverity::Error,
                    field: "subject",
                    message: format!("subject length ({len}) exceeds configured limit ({max_s})"),
                });
            } else {
                warnings.push(ValidationWarning {
                    code: "subject_length_preference",
                    field: "subject",
                    message: format!("subject length ({len}) exceeds preferred limit ({max_s})"),
                });
            }
        }
    }
    if let Some(max_b) = rules.max_body_line_chars
        && let Some(body) = &message.body
    {
        let has_long_line = body
            .paragraphs
            .iter()
            .flat_map(|p| p.lines())
            .any(|line| line.chars().count() > max_b);
        if has_long_line {
            if rules.enforce_body_wrap_as_error {
                convention_compliant = false;
                issues.push(ValidationIssue {
                    code: "body_line_too_long",
                    severity: ValidationSeverity::Error,
                    field: "body",
                    message: format!("one or more body lines exceed {max_b} chars"),
                });
            } else {
                warnings.push(ValidationWarning {
                    code: "body_wrap_preference",
                    field: "body",
                    message: format!(
                        "one or more body lines exceed preferred wrap width ({max_b} chars)"
                    ),
                });
            }
        }
    }

    // 6. Content & consistency advisory warnings (never pretend to prove semantic truth).
    let desc_lower = description_for_quality.trim().to_ascii_lowercase();
    if desc_lower.len() < 4 || VAGUE_SUBJECTS.contains(&desc_lower.as_str()) {
        warnings.push(ValidationWarning {
            code: "vague_subject",
            field: "subject",
            message: format!(
                "commit description '{}' may be overly vague",
                description_for_quality
            ),
        });
    }

    // Detect subjects that cram multiple code identifiers (functions/enums/structs) into the header.
    if rules.convention == CommitConvention::ConventionalCommits
        && subject_lists_multiple_symbols(&description_for_quality)
    {
        warnings.push(ValidationWarning {
            code: "subject_lists_multiple_symbols",
            field: "subject",
            message: "subject lists multiple code identifiers; state one primary change in the subject and move symbol details to the body".to_string(),
        });
    }

    if let Some(body) = &message.body {
        let subj_norm = message.subject.trim().to_ascii_lowercase();
        let body_norm = body.as_text().to_ascii_lowercase();
        if body_norm.trim() == subj_norm {
            warnings.push(ValidationWarning {
                code: "duplicate_subject_in_body",
                field: "body",
                message: "commit body repeats the subject line verbatim".to_string(),
            });
        }
    }

    // 7. Style-aware structural validation (Detailed vs Concise).
    if style == MessageStyle::Detailed {
        match &message.body {
            None => {
                issues.push(ValidationIssue {
                    code: "missing_body",
                    severity: ValidationSeverity::Error,
                    field: "body",
                    message: "Detailed style requires a non-empty body with an overview paragraph and implementation bullets".to_string(),
                });
            }
            Some(body) if body.paragraphs.is_empty() => {
                issues.push(ValidationIssue {
                    code: "missing_body",
                    severity: ValidationSeverity::Error,
                    field: "body",
                    message: "Detailed style requires a non-empty body with an overview paragraph and implementation bullets".to_string(),
                });
            }
            Some(body) => {
                let all_lines: Vec<&str> = body
                    .paragraphs
                    .iter()
                    .flat_map(|p| p.lines())
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                let is_bullet = |line: &str| line.starts_with("- ") || line.starts_with("* ");
                let bullet_lines: Vec<&str> =
                    all_lines.iter().copied().filter(|l| is_bullet(l)).collect();
                let has_overview = body.paragraphs.first().is_some_and(|p| {
                    p.lines()
                        .map(str::trim)
                        .any(|l| !l.is_empty() && !is_bullet(l))
                });

                if !has_overview {
                    warnings.push(ValidationWarning {
                        code: "missing_overview_paragraph",
                        field: "body",
                        message: "Detailed style expects a short overview paragraph before implementation bullets".to_string(),
                    });
                } else if let Some(first_para) = body.paragraphs.first() {
                    let first_non_bullet = first_para
                        .lines()
                        .map(str::trim)
                        .take_while(|l| !is_bullet(l))
                        .collect::<Vec<&str>>()
                        .join(" ");
                    let subj_norm = message.subject.trim().to_ascii_lowercase();
                    let subj_desc_norm = description_for_quality.trim().to_ascii_lowercase();
                    let ov_norm = first_non_bullet.trim().to_ascii_lowercase();
                    if !ov_norm.is_empty() && (ov_norm == subj_norm || ov_norm == subj_desc_norm) {
                        warnings.push(ValidationWarning {
                            code: "overview_repeats_subject",
                            field: "body",
                            message: "overview paragraph repeats the commit subject verbatim"
                                .to_string(),
                        });
                    }
                }

                if bullet_lines.is_empty() {
                    warnings.push(ValidationWarning {
                        code: "missing_bullet_list",
                        field: "body",
                        message: "Detailed style expects a bulleted list ('- ...') describing significant implementation changes".to_string(),
                    });
                } else {
                    if let Some(first_para) = body.paragraphs.first() {
                        let ov_norm = normalize_sentence_for_cmp(
                            &first_para
                                .lines()
                                .map(str::trim)
                                .take_while(|l| !is_bullet(l))
                                .collect::<Vec<&str>>()
                                .join(" "),
                        );
                        if !ov_norm.is_empty()
                            && bullet_lines.iter().any(|b| {
                                let b_norm = normalize_sentence_for_cmp(
                                    b.trim_start_matches(['-', '*', ' ']),
                                );
                                b_norm == ov_norm
                            })
                        {
                            warnings.push(ValidationWarning {
                                code: "bullet_repeats_overview",
                                field: "body",
                                message:
                                    "one or more bullets repeat the overview sentence verbatim"
                                        .to_string(),
                            });
                        }
                    }
                    let all_filename_only = bullet_lines.iter().all(|b| {
                        let content = b[2..].trim().trim_matches('`');
                        !content.contains(' ') && (content.contains('/') || content.contains('.'))
                    });
                    if all_filename_only {
                        warnings.push(ValidationWarning {
                            code: "filename_only_body",
                            field: "body",
                            message: "bullet list contains only filenames without explaining implementation changes".to_string(),
                        });
                    }
                }
            }
        }
    }

    // Advise human verification whenever a breaking change is asserted.
    if has_breaking_footer {
        warnings.push(ValidationWarning {
            code: "breaking_change_requires_review",
            field: "footers",
            message: "BREAKING CHANGE footer asserted; verify staged changes genuinely break compatibility (human review required)".to_string(),
        });
    }

    // Detect obvious unsupported test-execution claims when no test evidence exists.
    let combined_lower = message.format_plain().to_ascii_lowercase();
    let claims_tests_ran = combined_lower.contains("all tests pass")
        || combined_lower.contains("tests passed")
        || combined_lower.contains("verified with tests");
    if claims_tests_ran {
        warnings.push(ValidationWarning {
            code: "unsupported_test_claim",
            field: "message",
            message: "message claims tests passed/ran; staged diff evidence cannot verify test execution (human review required)".to_string(),
        });
    }

    // Detect unsupported compiler-verification or generic quality filler claims.
    if combined_lower.contains("compiler verified")
        || combined_lower.contains("rust compiler has")
        || combined_lower.contains("rust compiler staged")
        || combined_lower.contains("syntactically correct")
    {
        warnings.push(ValidationWarning {
            code: "unsupported_compiler_claim",
            field: "message",
            message: "message implies compiler verification; Commit uses Tree-sitter/diff evidence, not compiler output".to_string(),
        });
    }
    if combined_lower.contains("improve security")
        || combined_lower.contains("improves security")
        || combined_lower.contains("improve performance")
        || combined_lower.contains("improves performance")
    {
        warnings.push(ValidationWarning {
            code: "unsupported_quality_claim",
            field: "message",
            message: "message asserts security/performance improvements; verify staged evidence directly supports the claim".to_string(),
        });
    }

    // Detect change-direction hallucinations on deletion-only / deletion-heavy commits (e.g. DS-09).
    let added_file_count = context_package
        .manifest_summary
        .entries
        .iter()
        .filter(|e| e.status == crate::git::FileStatus::Added)
        .count();
    let deleted_file_count = context_package
        .manifest_summary
        .entries
        .iter()
        .filter(|e| e.status == crate::git::FileStatus::Deleted)
        .count();
    if added_file_count == 0 && deleted_file_count >= 6 {
        let claims_addition = [
            "adding new functions",
            "added new functions",
            "add missing",
            "restore missing",
            "new function has been added",
            "functions added",
            "added to the legacy",
            "added to legacy",
            "has been added to the legacy",
        ]
        .iter()
        .any(|pat| combined_lower.contains(pat));
        if claims_addition {
            issues.push(ValidationIssue {
                code: "change_direction_mismatch",
                severity: ValidationSeverity::Error,
                field: "message",
                message: format!(
                    "staged manifest has 0 added files and {deleted_file_count} deleted files, but message claims files/functions were added or restored"
                ),
            });
        }
    }

    // Subject type vs staged files / intent consistency warnings.
    if let Some(cc_type) = parsed_cc_type {
        let paths: Vec<String> = context_package
            .manifest_summary
            .entries
            .iter()
            .map(|e| e.path.display_lossy().to_ascii_lowercase())
            .collect();
        if !paths.is_empty() {
            if cc_type == "style"
                && added_file_count + context_package.stats.total_changed_symbols > 0
            {
                warnings.push(ValidationWarning {
                    code: "type_behavior_mismatch",
                    field: "subject",
                    message: "commit type is 'style' but changed symbols or added files are present; consider 'feat', 'refactor', or 'fix'".to_string(),
                });
            }
            if cc_type == "feat"
                && added_file_count == 0
                && (combined_lower.contains("division by zero")
                    || combined_lower.contains("null pointer")
                    || combined_lower.contains("off-by-one")
                    || combined_lower.contains("error handling for"))
            {
                warnings.push(ValidationWarning {
                    code: "type_behavior_mismatch",
                    field: "subject",
                    message: "commit type is 'feat' for a bug-fix/error-guard change with no added files; consider 'fix'".to_string(),
                });
            }
            if cc_type == "docs"
                && !paths
                    .iter()
                    .any(|p| p.ends_with(".md") || p.ends_with(".txt") || p.contains("docs/"))
            {
                warnings.push(ValidationWarning {
                    code: "type_file_mismatch",
                    field: "subject",
                    message:
                        "commit type is 'docs' but no documentation files appear in staged manifest"
                            .to_string(),
                });
            }
            if cc_type == "test"
                && !paths
                    .iter()
                    .any(|p| p.contains("test") || p.contains("spec"))
            {
                warnings.push(ValidationWarning {
                    code: "type_file_mismatch",
                    field: "subject",
                    message:
                        "commit type is 'test' but no test/spec files appear in staged manifest"
                            .to_string(),
                });
            }
        }
    }

    let status = if !issues.is_empty() {
        ValidationStatus::Invalid
    } else if !warnings.is_empty() {
        ValidationStatus::ValidWithWarnings
    } else {
        ValidationStatus::Valid
    };

    // Human review is always required for semantic correctness; flag explicitly.
    let validation = CandidateValidation {
        status,
        convention_compliant: convention_compliant && issues.iter().all(|i| i.field != "subject"),
        issues,
        warnings,
        review_required: true,
        verified_evidence_count,
        direct_diff_evidence_count,
        partial_diff_evidence_count,
        manifest_summary_only_evidence_count,
        hierarchical_summary_evidence_count,
        unknown_evidence_ids,
    };

    (evidence_refs, validation)
}

#[derive(Debug, PartialEq, Eq)]
struct ConventionalHeader {
    commit_type: String,
    scope: Option<String>,
    breaking_bang: bool,
    description: String,
}

fn parse_conventional_header(subject: &str) -> Option<ConventionalHeader> {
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

fn has_malformed_control_char(s: &str, allow_newline: bool) -> bool {
    s.chars().any(|c| {
        if allow_newline && (c == '\n' || c == '\r' || c == '\t') {
            return false;
        }
        c.is_control()
    })
}

fn has_duplicate_type_prefix(description: &str, commit_type: &str) -> bool {
    let trimmed = description.trim_start();
    let lower_desc = trimmed.to_ascii_lowercase();
    let lower_type = commit_type.to_ascii_lowercase();
    if let Some(rest) = lower_desc.strip_prefix(&lower_type) {
        return rest.starts_with(':') || rest.starts_with('(') || rest.starts_with('!');
    }
    false
}

fn validate_conventional_scope(scope: &str) -> Option<&'static str> {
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

fn is_prompt_leak_scope(scope: &str, context_package: &ContextPackage) -> bool {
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

fn is_scope_in_manifest_paths(scope_lower: &str, context_package: &ContextPackage) -> bool {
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

fn is_scope_grounded(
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

fn subject_lists_multiple_symbols(description: &str) -> bool {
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

fn normalize_sentence_for_cmp(s: &str) -> String {
    s.trim()
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}
