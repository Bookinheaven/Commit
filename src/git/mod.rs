//! Git snapshot engine for Commit.
//!
//! Captures staged changes exclusively from the Git index using NUL-delimited
//! Git plumbing and object-ID (OID) blob reads.

pub mod backend;
pub mod parser;
pub mod runner;
pub mod snapshot;

pub use backend::SubprocessGitBackend;
pub use snapshot::{
    FileChange, FileMode, FileStatus, HeadState, ObjectId, RepoPath, RepositorySnapshot,
    SnapshotFingerprint, StagedFileManifest, StagedObjectType,
};

use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors returned by the Git snapshot engine.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("not a git repository (or any of the parent directories): {0}")]
    NotAGitRepository(PathBuf),

    #[error("cannot inspect staged snapshot in a bare repository: {0}")]
    BareRepository(PathBuf),

    #[error("repository has unresolved merge conflicts (unmerged index entries)")]
    UnmergedPaths,

    #[error("invalid or inconsistent repository HEAD state: {0}")]
    InvalidRepositoryState(String),

    #[error("failed to execute git ({command}): {source}")]
    SpawnFailed {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("git command `{command}` failed with status {status:?}: {stderr}")]
    CommandFailed {
        command: String,
        status: Option<i32>,
        stderr: String,
    },

    #[error("cannot read blob for submodule gitlink `{0}` (mode 160000 is a commit reference)")]
    SubmoduleBlobUnsupported(String),

    #[error("failed to parse git output: {0}")]
    ParseError(String),
}

/// Abstraction over Git snapshot acquisition and object-ID blob reading.
pub trait GitBackend {
    /// Capture an immutable snapshot of staged changes for the repository containing `cwd`
    /// using the default diff spool threshold.
    fn capture_snapshot(&self, cwd: &Path) -> Result<RepositorySnapshot, GitError>;

    /// Capture an immutable snapshot with an explicit diff spool threshold in bytes.
    fn capture_snapshot_with_threshold(
        &self,
        cwd: &Path,
        spool_threshold_bytes: usize,
    ) -> Result<RepositorySnapshot, GitError>;

    /// Compute the current composite snapshot fingerprint for `repo_root`.
    fn compute_fingerprint(&self, repo_root: &Path) -> Result<SnapshotFingerprint, GitError>;

    /// Check whether the current staged snapshot still matches `snapshot.fingerprint`.
    fn verify_snapshot_unchanged(&self, snapshot: &RepositorySnapshot) -> Result<bool, GitError> {
        let current = self.compute_fingerprint(&snapshot.repo_root)?;
        Ok(current == snapshot.fingerprint)
    }

    /// Read raw blob bytes directly from Git object storage by object ID.
    fn read_blob(&self, repo_root: &Path, oid: &ObjectId) -> Result<Vec<u8>, GitError>;

    /// Read raw blob bytes for a staged `FileChange`, rejecting submodule gitlinks (mode `160000`).
    fn read_change_blob(
        &self,
        repo_root: &Path,
        change: &FileChange,
        oid: &ObjectId,
    ) -> Result<Vec<u8>, GitError> {
        if change.object_type == StagedObjectType::Submodule
            || change.new_mode.is_submodule()
            || change.old_mode.is_submodule()
        {
            return Err(GitError::SubmoduleBlobUnsupported(
                change.path.display_lossy(),
            ));
        }
        self.read_blob(repo_root, oid)
    }
}
