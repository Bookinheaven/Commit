//! Typed diff evidence and provenance models.

use crate::git::{FileChange, FileStatus, RepoPath, SnapshotFingerprint};

/// Classification of the evidence represented for a staged file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffEvidenceKind {
    TextHunks,
    BinaryMetadata,
    ModeOnlyChange,
    SubmoduleGitlink,
    SymlinkChange,
    EmptyFileChange,
}

/// Traceable provenance linking parsed diff evidence back to its snapshot and staged file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffProvenance {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_path: RepoPath,
    pub file_status: FileStatus,
    pub evidence_kind: DiffEvidenceKind,
}

/// Zero-based or 1-based line range from a unified diff hunk header (`start,count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    pub start: u64,
    pub count: u64,
}

/// Classification of a single line inside a unified diff hunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    NoNewlineMarker,
}

/// Raw byte line inside a unified diff hunk (preserves CRLF/LF and non-UTF-8 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub bytes: Vec<u8>,
}

/// Provenance for an individual hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkProvenance {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub file_path: RepoPath,
    pub hunk_index: usize,
    pub old_range: LineRange,
    pub new_range: LineRange,
}

/// Single parsed unified diff hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: Vec<u8>,
    pub old_range: LineRange,
    pub new_range: LineRange,
    pub lines: Vec<DiffLine>,
    pub provenance: HunkProvenance,
}

/// Parsed diff representation for one staged file in the authoritative manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFileDiff {
    pub change: FileChange,
    pub provenance: DiffProvenance,
    pub raw_header: Vec<u8>,
    pub hunks: Vec<DiffHunk>,
    pub has_no_newline_marker: bool,
}

/// Complete structured representation of a staged repository diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStagedDiff {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub files: Vec<ParsedFileDiff>,
    pub total_hunks: usize,
    pub is_spooled: bool,
    pub raw_byte_len: u64,
}
