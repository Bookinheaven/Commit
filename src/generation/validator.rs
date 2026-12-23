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

    // 1. Validate evidence references against the actual compiled ContextPackage catalogue.
    for id in raw_evidence_ids {
        match catalog.lookup(id) {
            Some(category) => {
                verified_evidence_count += 1;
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

    // Subject type vs staged files consistency warning.
    if let Some(cc_type) = parsed_cc_type {
        let paths: Vec<String> = context_package
            .manifest_summary
            .entries
            .iter()
            .map(|e| e.path.display_lossy().to_ascii_lowercase())
            .collect();
        if !paths.is_empty() {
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
