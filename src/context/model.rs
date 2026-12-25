//! Typed context package, evidence ranking, omission records, and provenance models.

use crate::analysis::{
    Confidence, EvidenceCategory, Language, ParserStatus, RelationshipReason, SourceRange,
    SourceSide, SymbolKind,
};
use crate::context::budget::{ContextCost, PreliminaryBudget};
use crate::diff::{DiffEvidenceKind, DiffLineKind, LineRange};
use crate::git::{
    FileStatus, HeadState, ObjectId, RepoPath, SnapshotFingerprint, StagedObjectType,
};
use std::path::PathBuf;

/// Immutable repository and snapshot identity carried through the context package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotIdentity {
    pub repo_root: PathBuf,
    pub head_state: HeadState,
    pub fingerprint: SnapshotFingerprint,
}

/// Complete manifest entry retained independently of context selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSummaryEntry {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub status: FileStatus,
    pub object_type: StagedObjectType,
    pub language: Language,
    pub parser_status: ParserStatus,
    pub evidence_kind: DiffEvidenceKind,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub hunk_count: usize,
    pub has_non_utf8_path: bool,
    pub detailed_evidence_included: bool,
    /// True when any hunk-associated changed symbol marks a public/exported API.
    pub is_public_api_change: bool,
    /// Total count of changed (hunk-associated) AST symbols in this file.
    pub changed_symbol_count: usize,
    /// Up to 4 compact changed symbol descriptors (e.g. `fn run_snapshot`).
    pub top_changed_symbols: Vec<String>,
    /// Up to 2 compact import module names when helpful for summary-only context.
    pub key_imports: Vec<String>,
    /// Explicit note for files without textual diff hunks (binary, mode-only, symlink, etc.).
    pub change_note: String,
}

/// Summary of the entire staged manifest (never hides staged files).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestSummary {
    pub entries: Vec<ManifestSummaryEntry>,
    pub total_files: usize,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub added_count: usize,
    pub modified_count: usize,
    pub deleted_count: usize,
    pub renamed_count: usize,
    pub copied_count: usize,
    pub type_changed_count: usize,
    pub binary_count: usize,
    pub symlink_count: usize,
    pub submodule_count: usize,
    pub unsupported_language_count: usize,
}

/// Deterministic priority tiers aligned with M4.4 ranking rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EvidencePriority {
    /// Tier 1a: First direct diff hunk of a file or non-hunk direct file evidence.
    DirectStagedPrimary = 1,
    /// Tier 1b: Additional direct diff hunks of a file.
    DirectStagedAdditional = 2,
    /// Tier 2a: Changed AST symbols whose associated hunk was selected.
    ChangedSymbolSelectedHunk = 3,
    /// Tier 2b: Changed AST symbols whose associated hunk was omitted or partial.
    ChangedSymbolOther = 4,
    /// Tier 3a: Heuristic import relationships between changed files.
    ImportRelationship = 5,
    /// Tier 3b: Syntactic import declarations for changed files.
    ImportDeclaration = 6,
    /// Tier 4: Heuristic test-to-implementation relationships.
    TestRelationship = 7,
    /// Tier 5: Supporting heuristic group relationships (shared changed symbols).
    SupportingGroupRelationship = 8,
    /// Tier 6: Lower-priority contextual metadata (shared module directory).
    ContextualMetadata = 9,
}

/// Kind of evidence unit tracked in selection decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EvidenceUnitKind {
    FileDirectMetadata,
    DiffHunk,
    ChangedSymbol,
    ImportDeclaration,
    FileRelationship,
    ChangeGroup,
}

/// Selection outcome for a single considered evidence unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecisionOutcome {
    Included,
    IncludedPartial,
    Omitted,
}

/// Explicit reason why an evidence unit was omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExclusionReason {
    BudgetTokenLimit,
    BudgetByteLimit,
    MaxSelectedFilesLimit,
    MaxEvidenceUnitsLimit,
    DuplicateEvidence,
    UnrelatedLowSignal,
    UnsupportedEvidence,
}

/// Traceable explanation for why an individual evidence unit was included or omitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceDecision {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub unit_kind: EvidenceUnitKind,
    pub evidence_category: EvidenceCategory,
    pub priority: EvidencePriority,
    pub file_path: Option<RepoPath>,
    pub secondary_path: Option<RepoPath>,
    pub hunk_index: Option<usize>,
    pub symbol_name: Option<String>,
    pub group_id: Option<usize>,
    pub source_side: Option<SourceSide>,
    pub blob_oid: Option<ObjectId>,
    pub source_range: Option<SourceRange>,
    pub outcome: DecisionOutcome,
    pub exclusion_reason: Option<ExclusionReason>,
    pub estimated_tokens: u64,
    pub estimated_bytes: usize,
    pub detail: String,
}

/// Single line included inside a selected (complete or partial) diff hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedDiffLine {
    /// 0-based index in the original `DiffHunk::lines` vector.
    pub original_line_index: usize,
    pub kind: DiffLineKind,
    /// 1-based line number in the old file, when applicable.
    pub old_line_no: Option<u64>,
    /// 1-based line number in the new file, when applicable.
    pub new_line_no: Option<u64>,
    /// Raw line bytes preserved without lossy conversion.
    pub bytes: Vec<u8>,
    pub has_non_utf8: bool,
}

/// Explicit descriptor for a contiguous slice omitted from a partial hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OmittedLineSlice {
    /// Inclusive 0-based start index in the original `DiffHunk::lines`.
    pub start_line_index: usize,
    /// Exclusive 0-based end index in the original `DiffHunk::lines`.
    pub end_line_index: usize,
    pub line_count: usize,
    pub old_line_start: Option<u64>,
    pub old_line_end: Option<u64>,
    pub new_line_start: Option<u64>,
    pub new_line_end: Option<u64>,
}

/// Selected diff hunk with explicit completeness and range provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedHunk {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_path: RepoPath,
    pub hunk_index: usize,
    pub header: Vec<u8>,
    pub original_old_range: LineRange,
    pub original_new_range: LineRange,
    pub included_old_range: LineRange,
    pub included_new_range: LineRange,
    pub original_line_count: usize,
    pub included_line_count: usize,
    pub is_partial: bool,
    pub omitted_ranges: Vec<OmittedLineSlice>,
    pub lines: Vec<SelectedDiffLine>,
    pub evidence_category: EvidenceCategory,
}

/// Selected changed syntactic symbol with staged-blob provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedSymbol {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_path: RepoPath,
    pub side: SourceSide,
    pub blob_oid: ObjectId,
    pub kind: SymbolKind,
    pub name: String,
    pub signature: String,
    pub parent: Option<String>,
    pub range: SourceRange,
    pub matched_hunk_indices: Vec<usize>,
    pub evidence_category: EvidenceCategory,
}

/// Selected syntactic import declaration with staged-blob provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedImport {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_path: RepoPath,
    pub side: SourceSide,
    pub blob_oid: ObjectId,
    pub module_path: String,
    pub imported_names: Vec<String>,
    pub raw_statement: String,
    pub range: SourceRange,
    pub evidence_category: EvidenceCategory,
}

/// Selected heuristic cross-file relationship (never labeled `DirectDiff`/`SyntacticAst`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedRelationship {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_a: RepoPath,
    pub file_b: RepoPath,
    pub reason: RelationshipReason,
    pub confidence: Confidence,
    pub evidence: Vec<String>,
    pub evidence_category: EvidenceCategory,
}

/// Selected change group keeping unrelated changes distinguishable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedChangeGroup {
    pub group_id: usize,
    pub files: Vec<RepoPath>,
    pub relationships: Vec<SelectedRelationship>,
    pub evidence_category: EvidenceCategory,
}

/// Structured evidence selected for a single staged file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFileContext {
    pub file_path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub status: FileStatus,
    pub object_type: StagedObjectType,
    pub language: Language,
    pub parser_status: ParserStatus,
    pub evidence_kind: DiffEvidenceKind,
    pub old_blob_oid: Option<ObjectId>,
    pub new_blob_oid: Option<ObjectId>,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub total_hunks_in_file: usize,
    pub hunks: Vec<SelectedHunk>,
    pub symbols: Vec<SelectedSymbol>,
    pub imports: Vec<SelectedImport>,
    pub has_non_utf8_path: bool,
    pub selection_reason: String,
}

/// Aggregate inclusion and omission statistics across the compiled package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextStats {
    pub total_manifest_files: usize,
    pub selected_file_count: usize,
    pub omitted_file_count: usize,
    pub total_hunks: usize,
    pub complete_hunks: usize,
    pub partial_hunks: usize,
    pub omitted_hunks: usize,
    pub total_changed_symbols: usize,
    pub selected_symbols: usize,
    pub omitted_symbols: usize,
    pub total_imports: usize,
    pub selected_imports: usize,
    pub omitted_imports: usize,
    pub total_relationships: usize,
    pub selected_relationships: usize,
    pub omitted_relationships: usize,
    pub total_groups: usize,
    pub selected_groups: usize,
    pub omitted_groups: usize,
    pub duplicate_units_eliminated: usize,
}

/// Severity of a compilation diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiagnosticSeverity {
    Info,
    Warning,
}

/// Non-sensitive compilation diagnostic (never contains raw diff lines or secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextDiagnostic {
    pub severity: DiagnosticSeverity,
    pub code: &'static str,
    pub file_path: Option<RepoPath>,
    pub message: String,
}

/// Structured, deterministic, traceable context package ready for downstream model evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPackage {
    pub snapshot_identity: SnapshotIdentity,
    pub manifest_summary: ManifestSummary,
    pub selected_files: Vec<SelectedFileContext>,
    pub selected_groups: Vec<SelectedChangeGroup>,
    pub evidence_decisions: Vec<EvidenceDecision>,
    pub budget: PreliminaryBudget,
    pub cost: ContextCost,
    pub stats: ContextStats,
    pub diagnostics: Vec<ContextDiagnostic>,
}
