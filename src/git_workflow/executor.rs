//! Human-approved Git operation executor with strict pre-execution revalidation.
//!
//! Never runs force push, hard reset, `git clean`, `--no-verify`, `--amend`,
//! automatic staging, automatic rebasing, or automatic conflict resolution.

use crate::git::runner::{run_git_checked, run_git_raw};
use crate::git_workflow::errors::GitOperationError;
use crate::git_workflow::model::{
    GitOperationApproval, GitOperationKind, GitOperationPlan, GitOperationResult, GitOperationState,
};
use crate::git_workflow::planner::{compute_state_fingerprint, inspect_remote_ref_public};
use crate::git_workflow::validation::{
    RepoOperationLock, SecureMessageFile, detect_unfinished_operation, sanitize_git_output,
    validate_approval_for_plan,
};

/// Stateless executor for explicitly approved [`GitOperationPlan`] values.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitWorkflowService;

impl GitWorkflowService {
    /// Execute an explicitly approved commit using ONLY the existing Git index.
    pub fn execute_commit(
        &self,
        plan: &GitOperationPlan,
        approval: &GitOperationApproval,
    ) -> Result<GitOperationResult, GitOperationError> {
        if plan.kind != GitOperationKind::Commit {
            return Err(GitOperationError::StaleApproval);
        }
        let msg = plan
            .commit_message
            .as_deref()
            .filter(|m| !m.trim().is_empty())
            .ok_or(GitOperationError::EmptyCommitMessage)?;

        let _lock = RepoOperationLock::acquire(&plan.git_dir)?;
        let current = compute_state_fingerprint(&plan.repo_root)?;
        validate_approval_for_plan(plan, approval, &current)?;

        if current.has_unmerged {
            return Err(GitOperationError::UnmergedIndex);
        }
        if let Some(op) = current.unfinished_operation {
            return Err(GitOperationError::UnfinishedOperation(
                op.as_label().to_string(),
            ));
        }

        // Record the exact tree corresponding to the approved index immediately before commit.
        let expected_tree = String::from_utf8_lossy(
            &run_git_checked(&["write-tree"], &plan.repo_root).map_err(map_git_err)?,
        )
        .trim()
        .to_string();

        let msg_file = SecureMessageFile::write(msg)?;
        let msg_path_str = msg_file.path().to_string_lossy().into_owned();

        // No `-a`, no `--amend`, no `--no-verify`.
        // Use `--cleanup=verbatim` so legitimate `#` lines (e.g. markdown/issue refs) are not silently stripped.
        let out = run_git_raw(
            &["commit", "--cleanup=verbatim", "-F", &msg_path_str],
            &plan.repo_root,
        )
        .map_err(map_git_err)?;
        drop(msg_file);

        if !out.status.success() {
            let err_txt = sanitize_git_output(&String::from_utf8_lossy(&out.stderr));
            let lower = err_txt.to_ascii_lowercase();
            if lower.contains("hook")
                || lower.contains("pre-commit")
                || lower.contains("commit-msg")
            {
                return Err(GitOperationError::HookFailed { detail: err_txt });
            }
            return Err(GitOperationError::CommandFailed {
                command: "git commit".to_string(),
                status: out.status.code(),
                stderr: err_txt,
            });
        }

        // Verify newly created commit, parent OID, and resulting tree vs approved staged tree.
        let commit_oid = String::from_utf8_lossy(
            &run_git_checked(&["rev-parse", "HEAD"], &plan.repo_root).map_err(map_git_err)?,
        )
        .trim()
        .to_string();
        let parents_raw = String::from_utf8_lossy(
            &run_git_checked(&["show", "-s", "--format=%P", &commit_oid], &plan.repo_root)
                .map_err(map_git_err)?,
        )
        .trim()
        .to_string();
        let parent_oids: Vec<String> = parents_raw.split_whitespace().map(str::to_string).collect();
        let committed_tree = String::from_utf8_lossy(
            &run_git_checked(
                &["rev-parse", &format!("{commit_oid}^{{tree}}")],
                &plan.repo_root,
            )
            .map_err(map_git_err)?,
        )
        .trim()
        .to_string();

        let mut warnings = Vec::new();
        let tree_discrepancy = committed_tree != expected_tree;
        if tree_discrepancy {
            warnings.push(format!(
                "committed tree ({committed_tree}) differs from approved staged tree ({expected_tree}); a Git hook may have modified staged files (commit NOT reset automatically)"
            ));
        }
        if let Some(exp_parent) = &plan.expected_head_oid
            && !parent_oids.iter().any(|p| p == exp_parent)
        {
            warnings.push(format!(
                "commit parent {parent_oids:?} does not match expected HEAD {exp_parent}"
            ));
        }

        Ok(GitOperationResult {
            plan_id: plan.plan_id.clone(),
            kind: GitOperationKind::Commit,
            state: GitOperationState::Completed,
            branch: Some(current.branch_label()),
            commit_oid: Some(commit_oid.clone()),
            parent_oids,
            expected_tree_oid: Some(expected_tree),
            committed_tree_oid: Some(committed_tree),
            tree_discrepancy,
            remote: None,
            destination_branch: None,
            push_output_sanitized: None,
            merge_preflight: None,
            unfinished_merge_left: false,
            warnings,
            message: format!("created commit {}", &commit_oid[..commit_oid.len().min(8)]),
            recovery_hint: if tree_discrepancy {
                Some("inspect the commit with `git show --stat HEAD` before pushing".to_string())
            } else {
                None
            },
        })
    }

    /// Execute an explicitly approved non-force push using Git's normal fast-forward protections.
    pub fn execute_push(
        &self,
        plan: &GitOperationPlan,
        approval: &GitOperationApproval,
    ) -> Result<GitOperationResult, GitOperationError> {
        if plan.kind != GitOperationKind::Push {
            return Err(GitOperationError::StaleApproval);
        }
        let remote = plan
            .remote
            .as_deref()
            .ok_or_else(|| GitOperationError::MissingRemote("(unspecified)".to_string()))?;
        let dest_branch = plan.destination_branch.as_deref().ok_or_else(|| {
            GitOperationError::AmbiguousUpstream("missing destination branch".to_string())
        })?;
        let expected_head = plan
            .expected_head_oid
            .as_deref()
            .ok_or(GitOperationError::UnbornHead)?;

        let _lock = RepoOperationLock::acquire(&plan.git_dir)?;
        let current = compute_state_fingerprint(&plan.repo_root)?;
        validate_approval_for_plan(plan, approval, &current)?;

        // Re-check remote destination tip right before pushing so stale approvals are caught.
        let (remote_now, ref_warnings) =
            inspect_remote_ref_public(&plan.repo_root, remote, dest_branch)?;
        if !ref_warnings.is_empty() && plan.remote_expected_oid.is_some() {
            return Err(GitOperationError::SnapshotChanged(format!(
                "could not freshly verify remote ref '{remote}/{dest_branch}' before push: {}",
                ref_warnings.join("; ")
            )));
        }
        if remote_now != plan.remote_expected_oid {
            return Err(GitOperationError::SnapshotChanged(format!(
                "remote ref '{remote}/{dest_branch}' changed after approval (expected {:?}, found {remote_now:?})",
                plan.remote_expected_oid
            )));
        }

        let refspec = format!("{expected_head}:refs/heads/{dest_branch}");
        // Strictly NO `--force` or `--force-with-lease`.
        let out = run_git_raw(&["push", remote, &refspec], &plan.repo_root).map_err(map_git_err)?;
        let combined_out = sanitize_git_output(&format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ));

        if !out.status.success() {
            let low = combined_out.to_ascii_lowercase();
            if low.contains("authentication")
                || low.contains("could not read username")
                || low.contains("permission denied")
            {
                return Err(GitOperationError::AuthenticationFailed(combined_out));
            }
            if low.contains("non-fast-forward")
                || low.contains("rejected")
                || low.contains("fetch first")
            {
                return Err(GitOperationError::PushRejected(combined_out));
            }
            return Err(GitOperationError::CommandFailed {
                command: format!("git push {remote}"),
                status: out.status.code(),
                stderr: combined_out,
            });
        }

        Ok(GitOperationResult {
            plan_id: plan.plan_id.clone(),
            kind: GitOperationKind::Push,
            state: GitOperationState::Completed,
            branch: Some(current.branch_label()),
            commit_oid: Some(expected_head.to_string()),
            parent_oids: Vec::new(),
            expected_tree_oid: None,
            committed_tree_oid: None,
            tree_discrepancy: false,
            remote: Some(remote.to_string()),
            destination_branch: Some(dest_branch.to_string()),
            push_output_sanitized: if combined_out.is_empty() {
                None
            } else {
                Some(combined_out)
            },
            merge_preflight: None,
            unfinished_merge_left: false,
            warnings: Vec::new(),
            message: format!(
                "pushed {} to {remote}/{dest_branch}",
                &expected_head[..expected_head.len().min(8)]
            ),
            recovery_hint: None,
        })
    }

    /// Execute an explicitly approved clean merge using the pinned source commit OID.
    pub fn execute_merge(
        &self,
        plan: &GitOperationPlan,
        approval: &GitOperationApproval,
    ) -> Result<GitOperationResult, GitOperationError> {
        if plan.kind != GitOperationKind::Merge {
            return Err(GitOperationError::StaleApproval);
        }
        let source_oid = plan.source_oid.as_deref().ok_or_else(|| {
            GitOperationError::InvalidBranch("missing pinned source OID".to_string())
        })?;
        let source_branch = plan.source_branch.as_deref().unwrap_or(source_oid);

        let _lock = RepoOperationLock::acquire(&plan.git_dir)?;
        let current = compute_state_fingerprint(&plan.repo_root)?;
        validate_approval_for_plan(plan, approval, &current)?;

        if !current.working_tree_clean {
            return Err(GitOperationError::DirtyWorkingTree);
        }
        if let Some(op) = current.unfinished_operation {
            return Err(GitOperationError::UnfinishedOperation(
                op.as_label().to_string(),
            ));
        }

        // Re-verify source branch still resolves to the approved pinned commit OID.
        let src_now_out = run_git_raw(
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{source_branch}^{{commit}}"),
            ],
            &plan.repo_root,
        )
        .map_err(map_git_err)?;
        let src_now = String::from_utf8_lossy(&src_now_out.stdout)
            .trim()
            .to_string();
        if !src_now_out.status.success() || src_now != source_oid {
            return Err(GitOperationError::SnapshotChanged(format!(
                "source branch '{source_branch}' changed after approval (expected {source_oid}, found {src_now})"
            )));
        }

        // Preserves Git's ordinary fast-forward behavior; never auto-resolves conflicts.
        let out = run_git_raw(&["merge", "--no-edit", source_oid], &plan.repo_root)
            .map_err(map_git_err)?;
        if !out.status.success() {
            let detail = sanitize_git_output(&format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ));
            let unfinished_merge = detect_unfinished_operation(&plan.git_dir).is_some();
            return Err(GitOperationError::UnexpectedMergeFailure {
                detail,
                unfinished_merge,
            });
        }

        let new_head = String::from_utf8_lossy(
            &run_git_checked(&["rev-parse", "HEAD"], &plan.repo_root).map_err(map_git_err)?,
        )
        .trim()
        .to_string();
        let parents_raw = String::from_utf8_lossy(
            &run_git_checked(&["show", "-s", "--format=%P", &new_head], &plan.repo_root)
                .map_err(map_git_err)?,
        )
        .trim()
        .to_string();
        let parent_oids: Vec<String> = parents_raw.split_whitespace().map(str::to_string).collect();

        Ok(GitOperationResult {
            plan_id: plan.plan_id.clone(),
            kind: GitOperationKind::Merge,
            state: GitOperationState::Completed,
            branch: Some(current.branch_label()),
            commit_oid: Some(new_head.clone()),
            parent_oids,
            expected_tree_oid: None,
            committed_tree_oid: None,
            tree_discrepancy: false,
            remote: None,
            destination_branch: plan.destination_branch.clone(),
            push_output_sanitized: None,
            merge_preflight: plan.merge_preflight.clone(),
            unfinished_merge_left: false,
            warnings: Vec::new(),
            message: format!(
                "merged '{source_branch}' into '{}' (HEAD={})",
                current.branch_label(),
                &new_head[..new_head.len().min(8)]
            ),
            recovery_hint: None,
        })
    }
}

fn map_git_err(err: crate::git::GitError) -> GitOperationError {
    GitOperationError::CommandFailed {
        command: "git".to_string(),
        status: None,
        stderr: sanitize_git_output(&err.to_string()),
    }
}
