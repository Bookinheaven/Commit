//! Bounded-memory diff ingestion and byte-safe unified diff parsing.

pub mod model;
pub mod parser;
pub mod storage;

pub use model::{
    DiffEvidenceKind, DiffHunk, DiffLine, DiffLineKind, DiffProvenance, HunkProvenance, LineRange,
    ParsedFileDiff, ParsedStagedDiff,
};
pub use parser::{parse_diff_from_reader, parse_hunk_header, parse_snapshot_diff};
pub use storage::{DEFAULT_DIFF_SPOOL_THRESHOLD_BYTES, DiffStorage, SpooledTempFile};

use thiserror::Error;

/// Errors produced during diff storage or unified diff parsing.
#[derive(Debug, Error)]
pub enum DiffError {
    #[error("I/O error while reading staged diff: {0}")]
    Io(#[from] std::io::Error),

    #[error("malformed unified diff patch: {0}")]
    MalformedPatch(String),

    #[error("malformed unified diff hunk header: {0}")]
    MalformedHunkHeader(String),

    #[error("malformed unified diff hunk line: {0}")]
    MalformedHunkLine(String),

    #[error(
        "truncated hunk: expected -{expected_old}/+{expected_new} lines, got -{actual_old}/+{actual_new}"
    )]
    TruncatedHunk {
        expected_old: u64,
        actual_old: u64,
        expected_new: u64,
        actual_new: u64,
    },

    #[error("diff section did not match any staged manifest entry: {0}")]
    UnmatchedDiffSection(String),

    #[error("diff section matched multiple staged manifest entries ambiguously: {0}")]
    AmbiguousFileAssociation(String),
}
