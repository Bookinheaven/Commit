//! Explicit error types for human-approved Git workflow operations.

use std::path::PathBuf;
use thiserror::Error;

/// Typed failures for planning, validating, approving, and executing Git operations.
#[derive(Debug, Clone, Error)]
pub enum GitOperationError {
    #[error("not a Git repository: {0}")]
    NotAGitRepository(PathBuf),

    #[error("bare repositories are not supported for working-tree operations: {0}")]
    BareRepository(PathBuf),

    #[error("detached HEAD state is not allowed for this operation")]
    DetachedHead,

    #[error("unborn HEAD (repository has no commits yet) is not supported for this operation")]
    UnbornHead,

    #[error("index contains unmerged entries; resolve conflicts before proceeding")]
    UnmergedIndex,

    #[error("working tree or index has uncommitted changes; clean state required for merge")]
    DirtyWorkingTree,

    #[error("repository has an unfinished {0} operation; finish or abort it first")]
    UnfinishedOperation(String),

    #[error("explicit commit message is required")]
    MissingCommitMessage,

    #[error("commit message must not be empty")]
    EmptyCommitMessage,

    #[error("no staged changes in the Git index; stage files explicitly before committing")]
    NothingStaged,

    #[error("Git author identity (user.name / user.email) is not configured")]
    MissingAuthorIdentity,

    #[error("repository state changed after planning or approval: {0}")]
    SnapshotChanged(String),

    #[error("approval does not match the current operation plan or repository state")]
    StaleApproval,

    #[error("explicit human approval is required before executing '{0}'")]
    ApprovalRequired(String),

    #[error("branch or ref could not be resolved unambiguously: {0}")]
    InvalidBranch(String),

    #[error("remote is not configured: {0}")]
    MissingRemote(String),

    #[error("remote or upstream configuration is ambiguous: {0}")]
    AmbiguousUpstream(String),

    #[error("remote rejected push (local commits preserved): {0}")]
    PushRejected(String),

    #[error("Git authentication failed (credentials are not stored by Commit): {0}")]
    AuthenticationFailed(String),

    #[error("merge preflight detected conflicts in {} path(s): {detail}", paths.len())]
    MergeConflicts { paths: Vec<String>, detail: String },

    #[error("cannot merge unrelated histories by default")]
    UnrelatedHistories,

    #[error("merge failed (unfinished_merge={unfinished_merge}): {detail}")]
    UnexpectedMergeFailure {
        detail: String,
        unfinished_merge: bool,
    },

    #[error("another Commit Git operation is currently running on this repository")]
    RepositoryLocked,

    #[error("Git hook rejected the operation: {detail}")]
    HookFailed { detail: String },

    #[error("Git command `{command}` failed (status={status:?}): {stderr}")]
    CommandFailed {
        command: String,
        status: Option<i32>,
        stderr: String,
    },

    #[error("I/O error: {0}")]
    Io(String),

    #[error("operation cancelled before execution")]
    Cancelled,
}
