//! Typed structural analysis, provenance, and heuristic grouping models.

use crate::git::{FileStatus, ObjectId, RepoPath, SnapshotFingerprint, StagedObjectType};

/// Explicit provenance categories distinguishing what evidence actually reached the model.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum EvidenceCategory {
    /// Complete direct staged diff hunk or non-hunk direct staged metadata.
    DirectDiff,
    /// Bounded partial slice of a direct staged diff hunk (retains omitted ranges).
    PartialDiff,
    /// Compact inventory/manifest summary entry only (no diff hunks supplied).
    ManifestSummary,
    /// Tree-sitter syntactic declarations or imports (not runtime behavior proof).
    SyntacticAst,
    /// Heuristic cross-file relationship or group (NOT compiler-verified).
    HeuristicGrouping,
    /// Model-generated hierarchical group summary backed by underlying evidence IDs.
    HierarchicalSummary,
    ExternalSemantic,
}

/// Which staged snapshot blob an extracted item originated from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceSide {
    Old,
    New,
}

/// Supported programming languages detected from path/extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Unsupported,
}

impl Language {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::Python => "python",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Outcome status of structural parsing for one staged file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParserStatus {
    Parsed,
    PartialWithErrors,
    Empty,
    UnsupportedLanguage,
    SkippedNonText(StagedObjectType),
    Failed,
}

/// 1-based line range plus byte span inside a staged blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRange {
    pub start_line: u64,
    pub end_line: u64,
    pub start_byte: usize,
    pub end_byte: usize,
}

impl SourceRange {
    pub fn overlaps_line(self, line: u64) -> bool {
        line >= self.start_line && line <= self.end_line
    }
}

/// Kind of syntactic declaration extracted by Tree-sitter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Enum,
    Trait,
    Interface,
    TypeAlias,
    Module,
    Constant,
    Variable,
}

/// Extracted syntactic symbol with full staged-blob provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedSymbol {
    pub file_path: RepoPath,
    pub side: SourceSide,
    pub blob_oid: ObjectId,
    pub kind: SymbolKind,
    pub name: String,
    pub signature: String,
    pub parent: Option<String>,
    pub range: SourceRange,
    pub evidence_category: EvidenceCategory,
}

/// Extracted import or module declaration with staged-blob provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportDeclaration {
    pub file_path: RepoPath,
    pub side: SourceSide,
    pub blob_oid: ObjectId,
    pub module_path: String,
    pub imported_names: Vec<String>,
    pub raw_statement: String,
    pub range: SourceRange,
    pub evidence_category: EvidenceCategory,
}

/// Link between a diff hunk and a syntactic symbol whose range overlaps changed lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkSymbolAssociation {
    pub file_path: RepoPath,
    pub hunk_index: usize,
    pub side: SourceSide,
    pub blob_oid: ObjectId,
    pub symbol_name: String,
    pub symbol_kind: SymbolKind,
    pub parent: Option<String>,
    pub symbol_range: SourceRange,
    pub matched_lines: Vec<u64>,
    pub evidence_category: EvidenceCategory,
}

/// Diagnostic emitted during language parsing or blob retrieval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseDiagnostic {
    pub file_path: RepoPath,
    pub side: Option<SourceSide>,
    pub blob_oid: Option<ObjectId>,
    pub range: Option<SourceRange>,
    pub message: String,
}

/// Per-file structural analysis result (does not retain full source contents).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStructuralAnalysis {
    pub file_path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub status: FileStatus,
    pub object_type: StagedObjectType,
    pub language: Language,
    pub parser_status: ParserStatus,
    pub old_blob_oid: Option<ObjectId>,
    pub new_blob_oid: Option<ObjectId>,
    pub symbols: Vec<ExtractedSymbol>,
    pub imports: Vec<ImportDeclaration>,
    pub hunk_associations: Vec<HunkSymbolAssociation>,
    pub diagnostics: Vec<ParseDiagnostic>,
    pub hunk_count: usize,
}

/// Reason why two staged files were heuristically related.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelationshipReason {
    ImportDependency,
    TestImplementationPair,
    SharedChangedSymbol,
    SharedModuleDirectory,
}

/// Qualitative confidence of a heuristic grouping relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// Explainable heuristic relationship between two staged files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRelationship {
    pub file_a: RepoPath,
    pub file_b: RepoPath,
    pub reason: RelationshipReason,
    pub evidence: Vec<String>,
    pub confidence: Confidence,
    pub evidence_category: EvidenceCategory,
}

/// Deterministic group of related staged files and their heuristic relationships.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeGroup {
    pub group_id: usize,
    pub files: Vec<RepoPath>,
    pub hunk_refs: Vec<(RepoPath, usize)>,
    pub relationships: Vec<FileRelationship>,
    pub evidence_category: EvidenceCategory,
}

/// Complete structural analysis and grouping output for one staged snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralAnalysis {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub files: Vec<FileStructuralAnalysis>,
    pub groups: Vec<ChangeGroup>,
    pub all_relationships: Vec<FileRelationship>,
    pub direct_diff_file_count: usize,
    pub ast_parsed_file_count: usize,
    pub unsupported_file_count: usize,
}
