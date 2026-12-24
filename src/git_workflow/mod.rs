//! Human-approved Git workflow operations (commit, push, commit-push, safe merge).
//!
//! Keeps the read-only staged snapshot engine (`crate::git`) separate from explicit,
//! approval-gated Git mutations. Never executes arbitrary model-generated shell commands.

pub mod errors;
pub mod executor;
pub mod model;
pub mod planner;
pub mod validation;

pub use errors::GitOperationError;
pub use executor::GitWorkflowService;
pub use model::{
    ApprovalSource, CommitRequest, GitBranchInfo, GitOperationApproval, GitOperationIntent,
    GitOperationKind, GitOperationPlan, GitOperationPreview, GitOperationResult, GitOperationState,
    GitRemoteInfo, GitStatusReport, MergePreflightResult, MergeRequest, PushRequest,
    RecentCommitInfo, RepositoryStateFingerprint, UnfinishedOperationKind,
};
pub use planner::{
    build_preview, compute_state_fingerprint, inspect_repo_status, list_local_branches,
    list_remotes, plan_commit, plan_merge, plan_push, preflight_merge, recent_commits,
    resolve_repo_paths,
};
pub use validation::{
    RepoOperationLock, SecureMessageFile, detect_unfinished_operation, parse_merge_tree_output,
    sanitize_git_output, validate_approval_for_plan,
};
