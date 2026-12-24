//! Typed contracts for human-approved Git workflow operations.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Supported state-changing Git workflow operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitOperationKind {
    Commit,
    Push,
    CommitPush,
    Merge,
}

/// Lifecycle state of one Git workflow operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitOperationState {
    Planned,
    AwaitingApproval,
    Executing,
    Completed,
    Failed,
    Invalidated,
    Cancelled,
    ConflictDetected,
}

/// How explicit human approval was granted (never from model-generated text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalSource {
    InteractiveCli,
    ExplicitYesFlag,
    TuiConfirmation,
}

/// In-progress multi-step Git state detected in `.git/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnfinishedOperationKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
    Bisect,
}

impl UnfinishedOperationKind {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Bisect => "bisect",
        }
    }
}

/// Deterministic fingerprint of repository state captured at plan time and rechecked before mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryStateFingerprint {
    pub repo_root: PathBuf,
    pub head_oid: Option<String>,
    pub branch_ref: Option<String>,
    pub index_fingerprint: String,
    pub working_tree_clean: bool,
    pub has_unmerged: bool,
    pub unfinished_operation: Option<UnfinishedOperationKind>,
    pub combined_hash: String,
}

impl RepositoryStateFingerprint {
    /// Human-friendly current branch name (or `detached HEAD` / `unborn`).
    pub fn branch_label(&self) -> String {
        match (&self.branch_ref, &self.head_oid) {
            (Some(r), _) => r.strip_prefix("refs/heads/").unwrap_or(r).to_string(),
            (None, Some(oid)) => format!("detached@{}", &oid[..oid.len().min(8)]),
            (None, None) => "unborn".to_string(),
        }
    }
}

/// Typed input for creating a commit from the existing Git index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub message: String,
    pub validate_conventional: bool,
}

/// Typed input for fast-forward pushing existing commits without force flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRequest {
    pub remote: Option<String>,
    pub destination_branch: Option<String>,
}

/// Typed input for merging a source branch into the currently checked-out branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeRequest {
    pub source_branch: String,
}

/// Explicit typed intent for one Git workflow request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitOperationIntent {
    Commit(CommitRequest),
    Push(PushRequest),
    CommitPush {
        commit: CommitRequest,
        push: PushRequest,
    },
    Merge(MergeRequest),
}

/// Result of non-mutating `git merge-tree --write-tree` preflight calculation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePreflightResult {
    pub clean: bool,
    pub fast_forward: bool,
    pub source_branch: String,
    pub source_oid: String,
    pub destination_branch: String,
    pub destination_oid: String,
    pub conflict_paths: Vec<String>,
    pub diagnostics: String,
}

/// Immutable, validated operation plan bound to an exact repository state snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOperationPlan {
    pub plan_id: String,
    pub kind: GitOperationKind,
    pub intent: GitOperationIntent,
    pub repo_root: PathBuf,
    pub git_dir: PathBuf,
    pub before_state: RepositoryStateFingerprint,
    pub expected_branch: Option<String>,
    pub expected_head_oid: Option<String>,
    pub staged_file_count: usize,
    pub staged_paths_preview: Vec<String>,
    pub commit_message: Option<String>,
    pub remote: Option<String>,
    pub destination_branch: Option<String>,
    pub remote_expected_oid: Option<String>,
    pub push_expected_fast_forward: Option<bool>,
    pub source_branch: Option<String>,
    pub source_oid: Option<String>,
    pub merge_preflight: Option<MergePreflightResult>,
    pub warnings: Vec<String>,
}

/// Sanitized human-readable preview displayed before requesting explicit approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOperationPreview {
    pub plan_id: String,
    pub kind: GitOperationKind,
    pub summary: String,
    pub details: Vec<String>,
    pub warnings: Vec<String>,
    pub requires_explicit_approval: bool,
    pub destructive_flags_used: bool,
}

/// Explicit human approval bound strictly to one exact [`GitOperationPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOperationApproval {
    pub plan_id: String,
    pub approved_state_hash: String,
    pub approved_kind: GitOperationKind,
    pub approved_at_epoch_ms: u64,
    pub source: ApprovalSource,
}

impl GitOperationApproval {
    /// Construct an approval bound to `plan`'s exact ID, kind, and state fingerprint hash.
    pub fn for_plan(plan: &GitOperationPlan, source: ApprovalSource, now_epoch_ms: u64) -> Self {
        Self {
            plan_id: plan.plan_id.clone(),
            approved_state_hash: plan.before_state.combined_hash.clone(),
            approved_kind: plan.kind,
            approved_at_epoch_ms: now_epoch_ms,
            source,
        }
    }
}

/// Authoritative outcome of an executed (or refused/invalidated) Git workflow operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOperationResult {
    pub plan_id: String,
    pub kind: GitOperationKind,
    pub state: GitOperationState,
    pub branch: Option<String>,
    pub commit_oid: Option<String>,
    pub parent_oids: Vec<String>,
    pub expected_tree_oid: Option<String>,
    pub committed_tree_oid: Option<String>,
    pub tree_discrepancy: bool,
    pub remote: Option<String>,
    pub destination_branch: Option<String>,
    pub push_output_sanitized: Option<String>,
    pub merge_preflight: Option<MergePreflightResult>,
    pub unfinished_merge_left: bool,
    pub warnings: Vec<String>,
    pub message: String,
    pub recovery_hint: Option<String>,
}

/// Read-only local branch summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitBranchInfo {
    pub name: String,
    pub head_oid: String,
    pub is_current: bool,
    pub upstream: Option<String>,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
}

/// Read-only remote configuration summary (never includes credentials or raw URL tokens).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRemoteInfo {
    pub name: String,
    pub has_fetch_url: bool,
    pub has_push_url: bool,
}

/// Read-only recent commit entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentCommitInfo {
    pub oid: String,
    pub subject: String,
}

/// Read-only repository workflow diagnostics report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusReport {
    pub repo_root: PathBuf,
    pub branch: String,
    pub head_oid: Option<String>,
    pub staged_count: usize,
    pub unstaged_count: usize,
    pub untracked_count: usize,
    pub unmerged_count: usize,
    pub working_tree_clean: bool,
    pub upstream: Option<String>,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub unfinished_operation: Option<UnfinishedOperationKind>,
    pub remotes: Vec<GitRemoteInfo>,
    pub recent_commits: Vec<RecentCommitInfo>,
}
