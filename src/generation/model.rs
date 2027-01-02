//! Typed domain models for commit-message generation, conventions, validation, and results.
//!
//! Keeps the generated commit message strictly separated from execution metadata,
//! provider metrics, validation verdicts, and evidence references. Commit only
//! generates reviewable candidates and never performs Git commits automatically.

use crate::analysis::EvidenceCategory;
use crate::provider::{ProviderMetrics, ProviderUsage};
use crate::routing::TaskRequirements;
use crate::supervisor::{ExecutionFailureKind, OperationState};
use serde::{Deserialize, Serialize};

/// Supported commit convention styles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommitConvention {
    #[default]
    ConventionalCommits,
    Custom,
}

/// Output detail style for generated commit messages.
///
/// Kept strictly separate from commit convention (`ConventionalCommits`/`Custom`)
/// and resource profiles (`Simple`/`Balanced`/`Quality`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageStyle {
    /// Default: Conventional Commit subject, blank line, short overview paragraph,
    /// blank line, and bulleted implementation summary.
    #[default]
    Detailed,
    /// Optional shorter style for users who explicitly prefer compact messages.
    Concise,
}

use std::collections::BTreeMap;

/// Configurable project commit convention rules (distinguishes hard errors from warnings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitConventionRules {
    pub convention: CommitConvention,
    pub allowed_types: Vec<String>,
    pub allow_scope: bool,
    pub require_scope: bool,
    /// Optional deterministic path-prefix/segment → scope alias mappings
    /// (e.g. `{"src/git_workflow": "workflow", "src/context": "pipeline"}`).
    #[serde(default)]
    pub scope_aliases: BTreeMap<String, String>,
    pub allow_breaking_change_marker: bool,
    pub require_breaking_footer_for_bang: bool,
    pub required_footer_tokens: Vec<String>,
    pub allowed_footer_tokens: Option<Vec<String>>,
    pub custom_subject_prefix_required: Option<String>,
    pub max_subject_chars: Option<usize>,
    pub enforce_subject_length_as_error: bool,
    pub max_body_line_chars: Option<usize>,
    pub enforce_body_wrap_as_error: bool,
}

impl Default for CommitConventionRules {
    fn default() -> Self {
        Self {
            convention: CommitConvention::ConventionalCommits,
            allowed_types: vec![
                "feat", "fix", "docs", "style", "refactor", "perf", "test", "build", "ci", "chore",
                "revert",
            ]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect(),
            allow_scope: true,
            require_scope: false,
            scope_aliases: BTreeMap::new(),
            allow_breaking_change_marker: true,
            require_breaking_footer_for_bang: false,
            required_footer_tokens: Vec::new(),
            allowed_footer_tokens: None,
            custom_subject_prefix_required: None,
            max_subject_chars: Some(72),
            enforce_subject_length_as_error: false,
            max_body_line_chars: Some(72),
            enforce_body_wrap_as_error: false,
        }
    }
}

/// Optional multi-paragraph body of a commit message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMessageBody {
    pub paragraphs: Vec<String>,
}

impl CommitMessageBody {
    pub fn from_raw_text(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        let paragraphs: Vec<String> = trimmed
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if paragraphs.is_empty() {
            None
        } else {
            Some(Self { paragraphs })
        }
    }

    pub fn as_text(&self) -> String {
        self.paragraphs.join("\n\n")
    }

    /// Word-wrap long prose and bullet lines to `max_width` characters without
    /// breaking individual words or URLs, preserving hanging indent on bullets.
    pub fn wrap_lines(&mut self, max_width: usize) {
        if max_width == 0 {
            return;
        }
        for para in &mut self.paragraphs {
            let mut out_lines = Vec::new();
            for line in para.lines() {
                if line.chars().count() <= max_width {
                    out_lines.push(line.to_string());
                    continue;
                }
                let trimmed = line.trim_start();
                let leading_len = line.len() - trimmed.len();
                let leading = &line[..leading_len];
                let (first_prefix, cont_prefix, rest) = if let Some(r) = trimmed.strip_prefix("- ")
                {
                    (format!("{leading}- "), format!("{leading}  "), r)
                } else if let Some(r) = trimmed.strip_prefix("* ") {
                    (format!("{leading}* "), format!("{leading}  "), r)
                } else {
                    (leading.to_string(), leading.to_string(), trimmed)
                };

                let mut current = first_prefix;
                let mut has_word = false;
                for word in rest.split_whitespace() {
                    let word_len = word.chars().count();
                    let cur_len = current.chars().count();
                    if !has_word {
                        current.push_str(word);
                        has_word = true;
                    } else if cur_len + 1 + word_len <= max_width {
                        current.push(' ');
                        current.push_str(word);
                    } else {
                        out_lines.push(current);
                        current = format!("{cont_prefix}{word}");
                    }
                }
                if !current.trim_end().is_empty() {
                    out_lines.push(current);
                }
            }
            *para = out_lines.join("\n");
        }
    }
}

/// Structured Git trailer / footer entry (e.g. `BREAKING CHANGE: ...` or `Closes #42`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMessageFooter {
    pub token: String,
    pub separator: String,
    pub value: String,
}

impl CommitMessageFooter {
    pub fn format_line(&self) -> String {
        format!("{}{}{}", self.token, self.separator, self.value)
    }
}

/// Pure commit message value separated from metrics, validation, and evidence metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMessage {
    pub subject: String,
    pub body: Option<CommitMessageBody>,
    pub footers: Vec<CommitMessageFooter>,
}

impl CommitMessage {
    /// Render the commit message in standard Git plain-text layout.
    pub fn format_plain(&self) -> String {
        let mut out = self.subject.clone();
        if let Some(body) = &self.body
            && !body.paragraphs.is_empty()
        {
            out.push_str("\n\n");
            out.push_str(&body.as_text());
        }
        if !self.footers.is_empty() {
            out.push_str("\n\n");
            let lines: Vec<String> = self
                .footers
                .iter()
                .map(CommitMessageFooter::format_line)
                .collect();
            out.push_str(&lines.join("\n"));
        }
        out
    }
}

/// Traceable reference to an evidence unit in the compiled `ContextPackage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceReference {
    pub id: String,
    pub verified: bool,
    pub category: Option<EvidenceCategory>,
}

/// Severity distinguishing hard validation errors from advisory warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ValidationSeverity {
    Error,
    Warning,
}

/// Hard structural, convention, or traceability error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    pub code: &'static str,
    pub severity: ValidationSeverity,
    pub field: &'static str,
    pub message: String,
}

/// Advisory quality, style, or unsupported-claim warning requiring human review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationWarning {
    pub code: &'static str,
    pub field: &'static str,
    pub message: String,
}

/// Overall deterministic validation verdict for a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ValidationStatus {
    Valid,
    ValidWithWarnings,
    Invalid,
}

/// Result of deterministic structural, convention, and evidence validation.
///
/// NOTE: `verified_evidence_count` reports how many cited IDs resolved in the
/// compiled catalogue. It does NOT prove the model's prose is factually correct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CandidateValidation {
    pub status: ValidationStatus,
    pub convention_compliant: bool,
    pub issues: Vec<ValidationIssue>,
    pub warnings: Vec<ValidationWarning>,
    pub review_required: bool,
    pub verified_evidence_count: usize,
    pub direct_diff_evidence_count: usize,
    pub partial_diff_evidence_count: usize,
    pub manifest_summary_only_evidence_count: usize,
    pub hierarchical_summary_evidence_count: usize,
    pub unknown_evidence_ids: Vec<String>,
}

/// Authorship/provenance of the current candidate message text.
///
/// LLM-generated and LLM-revised messages are evaluated against the generated-message
/// quality gate before presentation. User-edited messages are authoritative: their exact
/// text is preserved verbatim and AI stylistic warnings remain informational only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CandidateProvenance {
    #[default]
    LlmGenerated,
    LlmRevised,
    UserEdited,
}

/// Candidate review readiness separated strictly from Git execution preconditions.
///
/// Only [`CandidateReviewState::Invalid`] indicates a structural or integrity failure that
/// prevents safe acceptance. Quality warnings and revision suggestions remain advisory so
/// the developer retains final authority over the commit message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateReviewState {
    /// Valid candidate with no significant warnings.
    Ready,
    /// Valid candidate with advisory formatting or minor warnings; acceptable as-is.
    ReadyWithWarnings,
    /// Valid candidate where quality improvements are recommended; still manually acceptable.
    RevisionSuggested,
    /// Genuine structural or integrity failure preventing safe acceptance.
    Invalid,
}

/// Warning codes where revision is recommended (advisory only — NEVER blocks human acceptance).
pub const REVISION_RECOMMENDED_WARNING_CODES: &[&str] = &[
    "duplicate_type_prefix",
    "filename_only_body",
    "type_behavior_mismatch",
    "type_file_mismatch",
    "ungrounded_scope",
    "bullet_repeats_overview",
    "breaking_footer_repeats_overview",
    "overview_repeats_subject",
    "overview_concatenates_bullets",
    "subject_repeats_type",
    "generic_bullet",
    "cross_slot_anchor_mismatch",
    "copied_generic_purpose",
    "relationship_noise_in_body",
    "internal_metadata_leak",
    "duplicate_subject_in_body",
    "unsupported_test_claim",
    "unsupported_compiler_claim",
    "unsupported_quality_claim",
    "missing_overview_paragraph",
    "missing_bullet_list",
    "vague_subject",
    "subject_lists_multiple_symbols",
];

/// Compatibility alias for [`REVISION_RECOMMENDED_WARNING_CODES`].
/// These warnings suggest revision but do **not** block explicit human acceptance.
pub const QUALITY_GATE_BLOCKING_WARNING_CODES: &[&str] = REVISION_RECOMMENDED_WARNING_CODES;

impl CandidateValidation {
    /// Warnings that indicate a substantive quality/grounding issue where revision is suggested.
    /// These remain advisory and never prevent explicit human acceptance.
    pub fn quality_gate_blocking_warnings(&self) -> Vec<&ValidationWarning> {
        self.warnings
            .iter()
            .filter(|w| REVISION_RECOMMENDED_WARNING_CODES.contains(&w.code))
            .collect()
    }

    /// True when the candidate passed the generated-message quality gate with zero fatal
    /// errors and zero revision-recommended quality defects.
    pub fn is_quality_approved(&self) -> bool {
        self.status != ValidationStatus::Invalid && self.quality_gate_blocking_warnings().is_empty()
    }

    /// True when the candidate is structurally valid and safe for explicit human acceptance
    /// (even if stylistic or quality warnings are present).
    pub fn is_acceptable(&self) -> bool {
        self.status != ValidationStatus::Invalid
    }

    /// Distinct review readiness classification separated from Git execution preconditions.
    pub fn review_state(&self) -> CandidateReviewState {
        if self.status == ValidationStatus::Invalid {
            CandidateReviewState::Invalid
        } else if !self.quality_gate_blocking_warnings().is_empty() {
            CandidateReviewState::RevisionSuggested
        } else if !self.warnings.is_empty() {
            CandidateReviewState::ReadyWithWarnings
        } else {
            CandidateReviewState::Ready
        }
    }

    /// True when the candidate has fatal integrity errors or revision-recommended warnings.
    ///
    /// NOTE: A `true` return does **not** by itself prevent human acceptance — check
    /// [`Self::is_acceptable`] to distinguish fatal invalidity from advisory suggestions.
    pub fn needs_revision(&self) -> bool {
        self.status == ValidationStatus::Invalid
            || !self.quality_gate_blocking_warnings().is_empty()
    }

    /// Concise review-state label shared across CLI and TUI output.
    pub fn quality_gate_status(&self) -> &'static str {
        match self.review_state() {
            CandidateReviewState::Invalid => "Invalid",
            CandidateReviewState::RevisionSuggested => "RevisionSuggested",
            CandidateReviewState::ReadyWithWarnings => "ReadyWithWarnings",
            CandidateReviewState::Ready => "Ready",
        }
    }
}

/// One generated commit-message candidate with full validation and execution provenance.
///
/// Contains NO invented quality score or arbitrary ranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitMessageCandidate {
    pub candidate_id: String,
    pub message: CommitMessage,
    pub evidence_references: Vec<EvidenceReference>,
    pub validation: CandidateValidation,
    pub provider_model_id: String,
    pub stage_id: usize,
    pub usage: Option<ProviderUsage>,
    pub metrics: Option<ProviderMetrics>,
    /// Set when identical message text appeared in an earlier candidate (never hidden or ranked).
    pub is_duplicate_of: Option<String>,
    /// Candidate ID that this candidate was revised from during feedback-guided regeneration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_candidate_id: Option<String>,
    /// Optional user feedback that guided this revision (None for initial candidates or blank feedback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_feedback: Option<String>,
    /// Authorship/provenance separating LLM output from authoritative user edits.
    #[serde(default)]
    pub provenance: CandidateProvenance,
    /// True only when an LLM-generated/revised candidate passed the generated-message quality gate.
    /// Always `false` for [`CandidateProvenance::UserEdited`] candidates.
    #[serde(default)]
    pub quality_approved: bool,
    /// Exact verbatim text entered by the user when `provenance == CandidateProvenance::UserEdited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_edited_text: Option<String>,
    pub review_required: bool,
}

impl CommitMessageCandidate {
    /// Return the exact message text to display, copy, or pass to Git commit planning.
    /// For [`CandidateProvenance::UserEdited`] candidates this preserves the user's text verbatim.
    pub fn effective_message_text(&self) -> String {
        self.user_edited_text
            .clone()
            .unwrap_or_else(|| self.message.format_plain())
    }

    /// Ownership-aware review status label shared across CLI and TUI.
    pub fn effective_review_label(&self) -> &'static str {
        if self.provenance == CandidateProvenance::UserEdited {
            return "USER EDITED";
        }
        match self.validation.review_state() {
            CandidateReviewState::Ready => "READY FOR REVIEW",
            CandidateReviewState::ReadyWithWarnings => "READY WITH WARNINGS",
            CandidateReviewState::RevisionSuggested => "NOT QUALITY-APPROVED",
            CandidateReviewState::Invalid => "INVALID",
        }
    }
}

/// Rank a candidate validation result so lower tuples are strictly better without
/// rewarding verbosity, length, or bullet count.
pub fn candidate_quality_rank(validation: &CandidateValidation) -> (u8, usize, usize, usize) {
    let status_rank = match validation.status {
        ValidationStatus::Valid => 0,
        ValidationStatus::ValidWithWarnings => 1,
        ValidationStatus::Invalid => 2,
    };
    (
        status_rank,
        validation.issues.len(),
        validation.quality_gate_blocking_warnings().len(),
        validation.warnings.len(),
    )
}

/// Ownership-aware candidate acceptance check shared by CLI and TUI.
///
/// - [`CandidateProvenance::UserEdited`]: rejects only empty/unusable text; stylistic and
///   quality warnings are purely informational and never block the user.
/// - [`CandidateProvenance::LlmGenerated`] / [`CandidateProvenance::LlmRevised`]: rejects
///   structural/integrity failures (`Invalid`); valid drafts remain explicitly labeled so
///   the user retains final authority without misrepresenting unapproved output.
pub fn check_candidate_acceptance(cand: &CommitMessageCandidate) -> Result<(), String> {
    let plain = cand.effective_message_text();
    if plain.trim().is_empty() || cand.message.subject.trim().is_empty() {
        return Err(
            "Cannot accept an empty commit message — edit or regenerate first.".to_string(),
        );
    }
    match cand.provenance {
        CandidateProvenance::UserEdited => Ok(()),
        CandidateProvenance::LlmGenerated | CandidateProvenance::LlmRevised => {
            if !cand.validation.is_acceptable() {
                return Err(
                    "Cannot accept an invalid LLM candidate — press r to revise with feedback or e to edit manually."
                        .to_string(),
                );
            }
            Ok(())
        }
    }
}

/// Focused revision context referencing a single previous candidate and optional user feedback.
///
/// The previous candidate is a revision target only — never a substitute for staged Git evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionContext {
    pub previous_candidate_id: String,
    pub previous_message: String,
    pub user_feedback: Option<String>,
}

impl RevisionContext {
    /// Construct a revision context trimming blank feedback to `None`.
    pub fn new(
        previous_candidate_id: impl Into<String>,
        previous_message: impl Into<String>,
        user_feedback: Option<String>,
    ) -> Self {
        let normalized_feedback = user_feedback
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            previous_candidate_id: previous_candidate_id.into(),
            previous_message: previous_message.into(),
            user_feedback: normalized_feedback,
        }
    }
}

/// Bounded options controlling generation behavior.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationOptions {
    /// Number of sequential candidates requested (default: `1`).
    pub candidate_count: usize,
    /// Message detail style (`Detailed` by default; independent of resource profiles).
    pub message_style: MessageStyle,
    /// Whether to request a commit body (always true for `Detailed` style).
    pub include_body: bool,
    /// Optional generic sampling temperature.
    pub temperature: Option<f32>,
    /// Optional developer-supplied context (explicitly isolated from untrusted repo content).
    pub developer_context: Option<String>,
    /// Optional single-candidate revision target and feedback for feedback-guided regeneration.
    pub revision: Option<RevisionContext>,
}

impl Default for GenerationOptions {
    fn default() -> Self {
        Self {
            candidate_count: 1,
            message_style: MessageStyle::Detailed,
            include_body: true,
            temperature: Some(0.1),
            developer_context: None,
            revision: None,
        }
    }
}

/// Caller request describing what commit-message candidates to generate.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationRequest {
    pub operation_id: String,
    pub convention_rules: CommitConventionRules,
    pub options: GenerationOptions,
    pub task_requirements: TaskRequirements,
}

/// Structured failure record preserving partial output and provider metrics where available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationFailure {
    pub candidate_id: Option<String>,
    pub kind: ExecutionFailureKind,
    pub message: String,
    pub raw_partial_output: Option<String>,
    pub usage: Option<ProviderUsage>,
    pub metrics: Option<ProviderMetrics>,
}

/// Compact coverage summary exposed in diagnostics and the TUI alongside cited evidence.
///
/// Clearly distinguishes what was **present in the context** from which IDs the model
/// chose to cite in `evidence_ids`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCoverageSummary {
    pub total_files: usize,
    pub full_files: usize,
    pub partial_files: usize,
    pub omitted_files: usize,
    pub included_hunks: usize,
    pub omitted_hunks: usize,
    pub strategy: String,
    pub source_files_present: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omission_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_count: Option<usize>,
    /// Primary (non-test, non-doc, non-lockfile) file counts distinguishing substantive
    /// implementation coverage from total file/hunk counts.
    #[serde(default)]
    pub primary_files_total: usize,
    #[serde(default)]
    pub primary_files_full: usize,
    #[serde(default)]
    pub primary_files_partial: usize,
    #[serde(default)]
    pub primary_files_omitted: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_primary_files: Vec<String>,
    /// Sub-file partition diagnostics for hierarchical runs (0 when no sub-file partitioning occurred).
    #[serde(default)]
    pub planned_partitions: usize,
    #[serde(default)]
    pub analyzed_partitions: usize,
    #[serde(default)]
    pub failed_partitions: usize,
    #[serde(default)]
    pub aggregated_file_summaries: usize,
    /// Multi-batch sequential execution diagnostics (0/1 for single-batch).
    #[serde(default)]
    pub batch_count: usize,
    #[serde(default)]
    pub completed_batches: usize,
    #[serde(default)]
    pub failed_batches: usize,
}

impl ContextCoverageSummary {
    /// Build a coverage summary directly from a compiled [`crate::context::ContextPackage`].
    pub fn from_context_package(
        package: &crate::context::ContextPackage,
        strategy: impl Into<String>,
    ) -> Self {
        let mut full_files = 0usize;
        let mut partial_files = 0usize;
        let mut selected_primary_state: std::collections::BTreeMap<String, bool> =
            std::collections::BTreeMap::new();
        for f in &package.selected_files {
            let has_partial = f.hunks.iter().any(|h| h.is_partial)
                || (f.total_hunks_in_file > 0 && f.hunks.len() < f.total_hunks_in_file);
            if has_partial {
                partial_files += 1;
            } else {
                full_files += 1;
            }
            let p_str = f.file_path.display_lossy();
            if crate::context::renderer::path_evidence_selection_tier(&p_str) == 0 {
                selected_primary_state.insert(p_str, has_partial);
            }
        }
        let mut primary_files_total = 0usize;
        let mut primary_files_full = 0usize;
        let mut primary_files_partial = 0usize;
        let mut primary_files_omitted = 0usize;
        let mut omitted_primary_files = Vec::new();
        for e in &package.manifest_summary.entries {
            let p_str = e.path.display_lossy();
            if crate::context::renderer::path_evidence_selection_tier(&p_str) != 0 {
                continue;
            }
            primary_files_total += 1;
            match selected_primary_state.get(&p_str).copied() {
                Some(false) => primary_files_full += 1,
                Some(true) => primary_files_partial += 1,
                None => {
                    primary_files_omitted += 1;
                    if omitted_primary_files.len() < 8 {
                        omitted_primary_files.push(p_str);
                    }
                }
            }
        }
        let mut reasons_set = std::collections::BTreeSet::new();
        for d in &package.evidence_decisions {
            if d.outcome == crate::context::DecisionOutcome::Omitted
                && matches!(
                    d.unit_kind,
                    crate::context::EvidenceUnitKind::DiffHunk
                        | crate::context::EvidenceUnitKind::FileDirectMetadata
                )
                && let Some(r) = d.exclusion_reason
            {
                reasons_set.insert(format!("{r:?}"));
            }
        }
        let source_files_present = package
            .manifest_summary
            .entries
            .iter()
            .any(|e| crate::context::file_content_rank(&e.path) == 0);
        Self {
            total_files: package.stats.total_manifest_files,
            full_files,
            partial_files,
            omitted_files: package.stats.omitted_file_count,
            included_hunks: package.stats.complete_hunks + package.stats.partial_hunks,
            omitted_hunks: package.stats.omitted_hunks,
            strategy: strategy.into(),
            source_files_present,
            omission_reasons: reasons_set.into_iter().collect(),
            unit_count: None,
            request_count: None,
            primary_files_total,
            primary_files_full,
            primary_files_partial,
            primary_files_omitted,
            omitted_primary_files,
            planned_partitions: 0,
            analyzed_partitions: 0,
            failed_partitions: 0,
            aggregated_file_summaries: 0,
            batch_count: 0,
            completed_batches: 0,
            failed_batches: 0,
        }
    }
}

/// One compatible alternative profile returned when the current profile cannot
/// satisfy the planned number of hierarchical analysis units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileAlternative {
    pub profile: crate::policy::ResourceProfile,
    pub max_analysis_units: usize,
    pub estimated_request_count: usize,
    pub estimated_operation_input_tokens: u64,
}

/// Per-profile compatibility evaluation row for preflight/rejection diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCompatibilityEntry {
    pub profile: crate::policy::ResourceProfile,
    pub effective_input_budget: u64,
    pub estimated_input_tokens: u64,
    pub effective_output_budget: u64,
    pub estimated_output_tokens: u64,
    pub required_units: usize,
    pub max_analysis_units: usize,
    pub fits: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limiting_reason: Option<String>,
    pub verdict: String,
}

/// Actionable profile-limit recovery payload attached to diagnostics when the
/// current profile cannot complete the planned hierarchical workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecoveryInfo {
    pub current_profile: crate::policy::ResourceProfile,
    pub required_units: usize,
    pub current_max_units: usize,
    pub alternatives: Vec<ProfileAlternative>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limiting_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_input_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_output_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profile_matrix: Vec<ProfileCompatibilityEntry>,
    /// Optional explicit `Extended` approval preview surfaced when `Standard` cannot fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extended_approval_preview: Option<crate::policy::WorkloadApprovalPreview>,
}

/// Non-sensitive operational diagnostics for a generation run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationDiagnostics {
    pub operation_id: String,
    pub snapshot_fingerprint: String,
    pub estimation_method: String,
    pub estimated_input_tokens: u64,
    pub valid_evidence_id_count: usize,
    pub candidates_requested: usize,
    pub candidates_generated: usize,
    pub candidates_failed: usize,
    pub duplicate_candidates: usize,
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_coverage: Option<Box<ContextCoverageSummary>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_recovery: Option<Box<ProfileRecoveryInfo>>,
}

/// Final reviewable output produced by M5.5 (never triggers `git commit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GenerationResult {
    pub operation_id: String,
    pub snapshot_fingerprint: String,
    pub final_state: OperationState,
    /// Preserves exact generation order (no invented ranking or scoring).
    pub candidates: Vec<CommitMessageCandidate>,
    pub failures: Vec<GenerationFailure>,
    pub diagnostics: GenerationDiagnostics,
    /// Human review is always required before committing generated messages.
    pub human_review_required: bool,
    pub checkpoint_retained: bool,
}
