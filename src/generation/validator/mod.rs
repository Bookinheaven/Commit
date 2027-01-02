//! Canonical commit-message validation facade shared by single-pass and hierarchical generation.
//!
//! Owns [`validate_candidate`] and [`validate_candidate_with_style`]; delegates pure
//! header, scope, specificity, generic-bullet, relationship-noise, and provenance-aware
//! internal metadata leak checks to [`quality_checks`].

mod quality_checks;

pub use quality_checks::{
    INTERNAL_METADATA_TOKENS, find_internal_metadata_leak, has_subject_repeats_type,
    is_generic_bullet_text, is_relationship_noise_line, overview_concatenates_bullets,
};

use quality_checks::{
    has_duplicate_type_prefix, has_malformed_control_char, is_prompt_leak_scope, is_scope_grounded,
    normalize_sentence_for_cmp, parse_conventional_header, subject_lists_multiple_symbols,
    validate_conventional_scope,
};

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
    } else if !evidence_refs.is_empty() {
        let has_source_in_manifest = context_package
            .manifest_summary
            .entries
            .iter()
            .any(|e| crate::context::file_content_rank(&e.path) == 0);
        if has_source_in_manifest {
            let cited_file_or_hunk: Vec<&str> = evidence_refs
                .iter()
                .filter(|r| r.verified)
                .filter_map(|r| {
                    if let Some(p) = r.id.strip_prefix("file:") {
                        Some(p)
                    } else {
                        r.id.strip_prefix("hunk:")
                            .map(|rest| rest.rsplit_once('#').map(|(p, _)| p).unwrap_or(rest))
                    }
                })
                .collect();
            let all_non_source = !cited_file_or_hunk.is_empty()
                && cited_file_or_hunk
                    .iter()
                    .all(|p| crate::context::path_str_content_rank(p) > 0);
            if all_non_source {
                warnings.push(ValidationWarning {
                    code: "cited_docs_only_with_source_changes",
                    field: "evidence_ids",
                    message: "cited evidence references cover only documentation/lockfiles while source changes are staged (note: source evidence may still have been included in the prompt)".to_string(),
                });
            }
        }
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
                    // Warn on duplicated type prefixes such as `fix: fix(divide by zero)` or `feat: feat: ...`.
                    // Stylistic duplication is advisory (revision suggested), never a fatal integrity failure.
                    if has_duplicate_type_prefix(&header.description, &header.commit_type) {
                        convention_compliant = false;
                        warnings.push(ValidationWarning {
                            code: "duplicate_type_prefix",
                            field: "subject",
                            message: format!(
                                "subject duplicates commit type prefix '{}' (e.g. '{}: {}(...)')",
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

    // Canonical subject-redundancy check shared across single-pass, hierarchical, and corrections.
    if rules.convention == CommitConvention::ConventionalCommits
        && let Some(msg) = has_subject_repeats_type(&message.subject)
    {
        warnings.push(ValidationWarning {
            code: "subject_repeats_type",
            field: "subject",
            message: msg,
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
                let is_bullet = |line: &str| line.starts_with("- ") || line.starts_with("* ");
                let mut bullet_lines: Vec<String> = Vec::new();
                for para in &body.paragraphs {
                    // Reset per paragraph (and on blank lines) so trailing prose paragraphs
                    // after a bullet list are never appended onto the preceding bullet.
                    let mut in_bullet = false;
                    for raw in para.lines() {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            in_bullet = false;
                            continue;
                        }
                        if is_bullet(trimmed) {
                            bullet_lines.push(trimmed.to_string());
                            in_bullet = true;
                        } else if in_bullet && let Some(last) = bullet_lines.last_mut() {
                            // Join wrapped continuation lines so verbatim repetition is detected.
                            last.push(' ');
                            last.push_str(trimmed);
                        }
                    }
                }
                let has_overview = body.paragraphs.first().is_some_and(|p| {
                    p.lines()
                        .map(str::trim)
                        .any(|l| !l.is_empty() && !is_bullet(l))
                });

                let overview_norm = if !has_overview {
                    warnings.push(ValidationWarning {
                        code: "missing_overview_paragraph",
                        field: "body",
                        message: "Detailed style expects a short overview paragraph before implementation bullets".to_string(),
                    });
                    String::new()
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
                    normalize_sentence_for_cmp(&first_non_bullet)
                } else {
                    String::new()
                };

                if !overview_norm.is_empty()
                    && message.footers.iter().any(|f| {
                        (f.token.eq_ignore_ascii_case("BREAKING CHANGE")
                            || f.token.eq_ignore_ascii_case("BREAKING-CHANGE"))
                            && normalize_sentence_for_cmp(&f.value) == overview_norm
                    })
                {
                    warnings.push(ValidationWarning {
                        code: "breaking_footer_repeats_overview",
                        field: "footers",
                        message: "BREAKING CHANGE footer duplicates the overview text; remove it unless staged evidence genuinely breaks compatibility".to_string(),
                    });
                }

                if bullet_lines.is_empty() {
                    warnings.push(ValidationWarning {
                        code: "missing_bullet_list",
                        field: "body",
                        message: "Detailed style expects a bulleted list ('- ...') describing significant implementation changes".to_string(),
                    });
                } else {
                    if !overview_norm.is_empty()
                        && bullet_lines.iter().any(|b| {
                            let b_norm =
                                normalize_sentence_for_cmp(b.trim_start_matches(['-', '*', ' ']));
                            b_norm == overview_norm
                        })
                    {
                        warnings.push(ValidationWarning {
                            code: "bullet_repeats_overview",
                            field: "body",
                            message: "one or more bullets repeat the overview sentence verbatim"
                                .to_string(),
                        });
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
                    let bullet_texts: Vec<String> = bullet_lines
                        .iter()
                        .map(|b| b.trim_start_matches(['-', '*']).trim_start().to_string())
                        .collect();
                    if !overview_norm.is_empty()
                        && overview_concatenates_bullets(&overview_norm, &bullet_texts)
                    {
                        warnings.push(ValidationWarning {
                            code: "overview_concatenates_bullets",
                            field: "body",
                            message: "overview concatenates implementation bullets instead of summarizing overall purpose".to_string(),
                        });
                    }
                    for bt in &bullet_texts {
                        if is_relationship_noise_line(bt) {
                            warnings.push(ValidationWarning {
                                code: "relationship_noise_in_body",
                                field: "body",
                                message: format!("bullet leaks heuristic relationship metadata instead of describing a change: '{bt}'"),
                            });
                            break;
                        }
                    }
                    for bt in &bullet_texts {
                        if is_generic_bullet_text(bt) {
                            warnings.push(ValidationWarning {
                                code: "generic_bullet",
                                field: "body",
                                message: format!("generic bullet detected: '{bt}'"),
                            });
                            break;
                        }
                    }
                }
            }
        }
    }

    // Provenance-aware internal metadata leak check: reject copied prompt/category labels
    // (e.g. `SYNTACTIC_AST`, `DIRECT_DIFF`, `sym:...`, `part:...`) unless grounded in staged evidence.
    let combined_for_leak = message.format_plain();
    if let Some(leaked) = find_internal_metadata_leak(&combined_for_leak, context_package) {
        warnings.push(ValidationWarning {
            code: "internal_metadata_leak",
            field: "message",
            message: format!(
                "generated message leaks internal analysis metadata token '{leaked}' not grounded in staged evidence"
            ),
        });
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
