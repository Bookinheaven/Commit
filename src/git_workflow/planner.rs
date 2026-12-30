//! Read-only Git inspection, merge preflight, and typed operation planning.

use crate::git::parser::has_unmerged_index_entries;
use crate::git::runner::{run_git_checked, run_git_raw};
use crate::git_workflow::errors::GitOperationError;
use crate::git_workflow::model::{
    CommitRequest, GitBranchInfo, GitOperationIntent, GitOperationKind, GitOperationPlan,
    GitOperationPreview, GitRemoteInfo, GitStatusReport, MergePreflightResult, MergeRequest,
    PushRequest, RecentCommitInfo, RepositoryStateFingerprint,
};
use crate::git_workflow::validation::{
    detect_unfinished_operation, parse_merge_tree_output, sanitize_git_output,
};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Resolve the repository root and absolute `.git` directory, rejecting bare repositories.
pub fn resolve_repo_paths(cwd: &Path) -> Result<(PathBuf, PathBuf), GitOperationError> {
    let bare_out = run_git_raw(&["rev-parse", "--is-bare-repository"], cwd).map_err(|e| {
        GitOperationError::CommandFailed {
            command: "git rev-parse --is-bare-repository".to_string(),
            status: None,
            stderr: e.to_string(),
        }
    })?;
    if !bare_out.status.success() {
        let stderr = sanitize_git_output(&String::from_utf8_lossy(&bare_out.stderr));
        if stderr.contains("not a git repository") {
            return Err(GitOperationError::NotAGitRepository(cwd.to_path_buf()));
        }
        return Err(GitOperationError::CommandFailed {
            command: "git rev-parse --is-bare-repository".to_string(),
            status: bare_out.status.code(),
            stderr,
        });
    }
    let is_bare = String::from_utf8_lossy(&bare_out.stdout).trim() == "true";

    let git_dir_bytes = run_git_checked(&["rev-parse", "--path-format=absolute", "--git-dir"], cwd)
        .map_err(map_git_err)?;
    let git_dir = bytes_to_pathbuf(&git_dir_bytes);
    if is_bare {
        return Err(GitOperationError::BareRepository(git_dir));
    }

    let root_bytes = run_git_checked(
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        cwd,
    )
    .map_err(map_git_err)?;
    let repo_root = bytes_to_pathbuf(&root_bytes);
    Ok((repo_root, git_dir))
}

/// Capture a deterministic fingerprint of HEAD, branch ref, index, working tree, and unfinished ops.
pub fn compute_state_fingerprint(
    cwd: &Path,
) -> Result<RepositoryStateFingerprint, GitOperationError> {
    let (repo_root, git_dir) = resolve_repo_paths(cwd)?;

    let head_out =
        run_git_raw(&["rev-parse", "--verify", "-q", "HEAD"], &repo_root).map_err(map_git_err)?;
    let head_oid = if head_out.status.success() {
        let s = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    } else {
        None
    };

    let ref_out = run_git_raw(&["symbolic-ref", "-q", "HEAD"], &repo_root).map_err(map_git_err)?;
    let branch_ref = if ref_out.status.success() {
        let s = String::from_utf8_lossy(&ref_out.stdout).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    } else {
        None
    };

    let index_bytes =
        run_git_checked(&["ls-files", "--stage", "-z"], &repo_root).map_err(map_git_err)?;
    let has_unmerged = has_unmerged_index_entries(&index_bytes);
    let index_fingerprint = blake3::hash(&index_bytes).to_hex().to_string();

    let status_z = run_git_checked(
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        &repo_root,
    )
    .map_err(map_git_err)?;
    let working_tree_clean = status_z.is_empty();
    let unfinished_operation = detect_unfinished_operation(&git_dir);

    let mut hasher = blake3::Hasher::new();
    hasher.update(repo_root.as_os_str().as_encoded_bytes());
    hasher.update(b"\0head:");
    hasher.update(head_oid.as_deref().unwrap_or("").as_bytes());
    hasher.update(b"\0ref:");
    hasher.update(branch_ref.as_deref().unwrap_or("").as_bytes());
    hasher.update(b"\0idx:");
    hasher.update(index_fingerprint.as_bytes());
    hasher.update(b"\0wt:");
    hasher.update(&status_z);
    hasher.update(b"\0op:");
    hasher.update(
        unfinished_operation
            .map(|o| o.as_label())
            .unwrap_or("")
            .as_bytes(),
    );

    Ok(RepositoryStateFingerprint {
        repo_root,
        head_oid,
        branch_ref,
        index_fingerprint,
        working_tree_clean,
        has_unmerged,
        unfinished_operation,
        combined_hash: hasher.finalize().to_hex().to_string(),
    })
}

/// Produce a sanitized read-only status report using NUL-delimited Git plumbing.
pub fn inspect_repo_status(cwd: &Path) -> Result<GitStatusReport, GitOperationError> {
    let fp = compute_state_fingerprint(cwd)?;
    let status_z = run_git_checked(
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        &fp.repo_root,
    )
    .map_err(map_git_err)?;
    let (staged_count, unstaged_count, untracked_count, unmerged_count) =
        count_porcelain_z(&status_z);

    let (upstream, ahead, behind) = if fp.branch_ref.is_some() {
        resolve_upstream_and_divergence(&fp.repo_root)
    } else {
        (None, None, None)
    };
    let remotes = list_remotes(&fp.repo_root)?;
    let recent_commits = recent_commits(&fp.repo_root, 5)?;

    Ok(GitStatusReport {
        repo_root: fp.repo_root.clone(),
        branch: fp.branch_label(),
        head_oid: fp.head_oid,
        staged_count,
        unstaged_count,
        untracked_count,
        unmerged_count,
        working_tree_clean: fp.working_tree_clean,
        upstream,
        ahead,
        behind,
        unfinished_operation: fp.unfinished_operation,
        remotes,
        recent_commits,
    })
}

/// List local branches with current flag, HEAD OID, upstream, and ahead/behind counts.
pub fn list_local_branches(cwd: &Path) -> Result<Vec<GitBranchInfo>, GitOperationError> {
    let (repo_root, _) = resolve_repo_paths(cwd)?;
    let out = run_git_checked(
        &[
            "for-each-ref",
            "--format=%(refname:short)%00%(objectname)%00%(HEAD)%00%(upstream:short)%00%(upstream:track)",
            "refs/heads",
        ],
        &repo_root,
    )
    .map_err(map_git_err)?;
    let mut branches = Vec::new();
    for line in String::from_utf8_lossy(&out).lines() {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\0').collect();
        if parts.len() < 5 {
            continue;
        }
        let (ahead, behind) = parse_track_counts(parts[4]);
        branches.push(GitBranchInfo {
            name: parts[0].to_string(),
            head_oid: parts[1].to_string(),
            is_current: parts[2].trim() == "*",
            upstream: if parts[3].is_empty() {
                None
            } else {
                Some(parts[3].to_string())
            },
            ahead,
            behind,
        });
    }
    Ok(branches)
}

/// List configured remote names without leaking raw URLs or embedded credentials.
pub fn list_remotes(repo_root: &Path) -> Result<Vec<GitRemoteInfo>, GitOperationError> {
    let out = run_git_checked(&["remote"], repo_root).map_err(map_git_err)?;
    let mut remotes = Vec::new();
    for line in String::from_utf8_lossy(&out).lines() {
        let name = line.trim();
        if name.is_empty() {
            continue;
        }
        let fetch_ok = run_git_raw(&["remote", "get-url", name], repo_root)
            .map(|o| o.status.success())
            .unwrap_or(false);
        let push_ok = run_git_raw(&["remote", "get-url", "--push", name], repo_root)
            .map(|o| o.status.success())
            .unwrap_or(false);
        remotes.push(GitRemoteInfo {
            name: name.to_string(),
            has_fetch_url: fetch_ok,
            has_push_url: push_ok,
        });
    }
    Ok(remotes)
}

/// Read recent commit OIDs and subjects (empty list on unborn HEAD).
pub fn recent_commits(
    repo_root: &Path,
    limit: usize,
) -> Result<Vec<RecentCommitInfo>, GitOperationError> {
    let max_arg = format!("-n{limit}");
    let out =
        run_git_raw(&["log", &max_arg, "--format=%h%x00%s"], repo_root).map_err(map_git_err)?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let mut commits = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((oid, subject)) = line.split_once('\0') {
            commits.push(RecentCommitInfo {
                oid: oid.to_string(),
                subject: subject.to_string(),
            });
        }
    }
    Ok(commits)
}

/// Build a validated commit plan using ONLY the existing Git index (never stages/unstages).
pub fn plan_commit(cwd: &Path, req: CommitRequest) -> Result<GitOperationPlan, GitOperationError> {
    let fp = compute_state_fingerprint(cwd)?;
    let (_, git_dir) = resolve_repo_paths(&fp.repo_root)?;

    if fp.has_unmerged {
        return Err(GitOperationError::UnmergedIndex);
    }
    if let Some(op) = fp.unfinished_operation {
        return Err(GitOperationError::UnfinishedOperation(
            op.as_label().to_string(),
        ));
    }
    if req.message.trim().is_empty() {
        return Err(GitOperationError::EmptyCommitMessage);
    }
    verify_author_identity(&fp.repo_root)?;

    let staged_z = run_git_checked(
        &[
            "diff",
            "--cached",
            "--no-relative",
            "--ignore-submodules=dirty",
            "--name-only",
            "-z",
        ],
        &fp.repo_root,
    )
    .map_err(map_git_err)?;
    let fp_after = compute_state_fingerprint(&fp.repo_root)?;
    if fp_after.index_fingerprint != fp.index_fingerprint {
        return Err(GitOperationError::SnapshotChanged(
            "staged index changed while building commit plan".to_string(),
        ));
    }
    let staged_paths: Vec<String> = staged_z
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if staged_paths.is_empty() {
        return Err(GitOperationError::NothingStaged);
    }

    let mut warnings = Vec::new();
    if req.validate_conventional {
        let first_line = req.message.lines().next().unwrap_or("").trim();
        if !first_line.contains(':') {
            warnings.push(
                "commit subject does not appear to follow Conventional Commit syntax".to_string(),
            );
        }
    }

    let preview_paths: Vec<String> = staged_paths.iter().take(12).cloned().collect();
    Ok(GitOperationPlan {
        plan_id: new_plan_id("commit"),
        kind: GitOperationKind::Commit,
        intent: GitOperationIntent::Commit(req.clone()),
        repo_root: fp.repo_root.clone(),
        git_dir,
        expected_branch: fp.branch_ref.clone(),
        expected_head_oid: fp.head_oid.clone(),
        staged_file_count: staged_paths.len(),
        staged_paths_preview: preview_paths,
        commit_message: Some(req.message),
        remote: None,
        destination_branch: None,
        remote_expected_oid: None,
        push_expected_fast_forward: None,
        source_branch: None,
        source_oid: None,
        merge_preflight: None,
        warnings,
        before_state: fp,
    })
}

/// Build a validated non-force push plan bound to current HEAD, remote, and destination branch.
pub fn plan_push(cwd: &Path, req: PushRequest) -> Result<GitOperationPlan, GitOperationError> {
    let fp = compute_state_fingerprint(cwd)?;
    let (_, git_dir) = resolve_repo_paths(&fp.repo_root)?;

    let Some(head_oid) = fp.head_oid.clone() else {
        return Err(GitOperationError::UnbornHead);
    };
    let current_branch = fp
        .branch_ref
        .as_deref()
        .and_then(|r| r.strip_prefix("refs/heads/"))
        .map(str::to_string);

    let (remote, dest_branch) = resolve_push_target(
        &fp.repo_root,
        current_branch.as_deref(),
        req.remote.as_deref(),
        req.destination_branch.as_deref(),
    )?;

    // Verify remote exists.
    let remote_check =
        run_git_raw(&["remote", "get-url", &remote], &fp.repo_root).map_err(map_git_err)?;
    if !remote_check.status.success() {
        return Err(GitOperationError::MissingRemote(remote));
    }

    // Read-only remote-tracking / ls-remote check for expected OID & fast-forward status.
    let (remote_oid, warnings) = inspect_remote_ref(&fp.repo_root, &remote, &dest_branch)?;
    let push_ff = match &remote_oid {
        None => Some(true), // new remote branch
        Some(r_oid) if r_oid == &head_oid => Some(true),
        Some(r_oid) => Some(is_ancestor(&fp.repo_root, r_oid, &head_oid)),
    };

    let mut all_warnings = warnings;
    if push_ff == Some(false) {
        all_warnings.push(
            "remote branch has commits not present locally; non-force push will likely be rejected"
                .to_string(),
        );
    }

    Ok(GitOperationPlan {
        plan_id: new_plan_id("push"),
        kind: GitOperationKind::Push,
        intent: GitOperationIntent::Push(req),
        repo_root: fp.repo_root.clone(),
        git_dir,
        expected_branch: fp.branch_ref.clone(),
        expected_head_oid: Some(head_oid),
        staged_file_count: 0,
        staged_paths_preview: Vec::new(),
        commit_message: None,
        remote: Some(remote),
        destination_branch: Some(dest_branch),
        remote_expected_oid: remote_oid,
        push_expected_fast_forward: push_ff,
        source_branch: None,
        source_oid: None,
        merge_preflight: None,
        warnings: all_warnings,
        before_state: fp,
    })
}

/// Non-mutating merge preflight using `git merge-tree --write-tree`.
pub fn preflight_merge(
    cwd: &Path,
    source_branch: &str,
) -> Result<MergePreflightResult, GitOperationError> {
    let fp = compute_state_fingerprint(cwd)?;
    preflight_merge_with_fingerprint(&fp, source_branch)
}

fn preflight_merge_with_fingerprint(
    fp: &RepositoryStateFingerprint,
    source_branch: &str,
) -> Result<MergePreflightResult, GitOperationError> {
    if let Some(op) = fp.unfinished_operation {
        return Err(GitOperationError::UnfinishedOperation(
            op.as_label().to_string(),
        ));
    }
    let Some(dest_oid) = fp.head_oid.clone() else {
        return Err(GitOperationError::UnbornHead);
    };
    let Some(dest_ref) = fp.branch_ref.clone() else {
        return Err(GitOperationError::DetachedHead);
    };
    let dest_branch = dest_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&dest_ref)
        .to_string();

    let source_oid = resolve_source_commit(&fp.repo_root, source_branch)?;

    // Reject unrelated histories by default.
    let mb =
        run_git_raw(&["merge-base", &dest_oid, &source_oid], &fp.repo_root).map_err(map_git_err)?;
    if mb.status.code() == Some(1) {
        return Err(GitOperationError::UnrelatedHistories);
    } else if !mb.status.success() {
        return Err(GitOperationError::CommandFailed {
            command: "git merge-base".to_string(),
            status: mb.status.code(),
            stderr: sanitize_git_output(&String::from_utf8_lossy(&mb.stderr)),
        });
    }

    let fast_forward = is_ancestor(&fp.repo_root, &dest_oid, &source_oid);

    let mt = run_git_raw(
        &["merge-tree", "--write-tree", &dest_oid, &source_oid],
        &fp.repo_root,
    )
    .map_err(map_git_err)?;

    parse_merge_tree_output(
        mt.status.code(),
        &mt.stdout,
        &mt.stderr,
        (source_branch, &source_oid),
        (&dest_branch, &dest_oid),
        fast_forward,
    )
}

/// Build a validated merge plan pinned to exact destination HEAD and source commit OID.
pub fn plan_merge(cwd: &Path, req: MergeRequest) -> Result<GitOperationPlan, GitOperationError> {
    let fp = compute_state_fingerprint(cwd)?;
    let (_, git_dir) = resolve_repo_paths(&fp.repo_root)?;

    if fp.has_unmerged {
        return Err(GitOperationError::UnmergedIndex);
    }
    if let Some(op) = fp.unfinished_operation {
        return Err(GitOperationError::UnfinishedOperation(
            op.as_label().to_string(),
        ));
    }
    if fp.head_oid.is_none() {
        return Err(GitOperationError::UnbornHead);
    }
    if fp.branch_ref.is_none() {
        return Err(GitOperationError::DetachedHead);
    }
    if !fp.working_tree_clean {
        return Err(GitOperationError::DirtyWorkingTree);
    }

    let preflight = preflight_merge_with_fingerprint(&fp, &req.source_branch)?;
    if !preflight.clean {
        return Err(GitOperationError::MergeConflicts {
            paths: preflight.conflict_paths,
            detail: preflight.diagnostics,
        });
    }

    Ok(GitOperationPlan {
        plan_id: new_plan_id("merge"),
        kind: GitOperationKind::Merge,
        intent: GitOperationIntent::Merge(req.clone()),
        repo_root: fp.repo_root.clone(),
        git_dir,
        expected_branch: fp.branch_ref.clone(),
        expected_head_oid: Some(preflight.destination_oid.clone()),
        staged_file_count: 0,
        staged_paths_preview: Vec::new(),
        commit_message: None,
        remote: None,
        destination_branch: Some(preflight.destination_branch.clone()),
        remote_expected_oid: None,
        push_expected_fast_forward: Some(preflight.fast_forward),
        source_branch: Some(req.source_branch),
        source_oid: Some(preflight.source_oid.clone()),
        merge_preflight: Some(preflight),
        warnings: vec![
            "conflict-free preflight does not guarantee conflict-free execution if the repository changes concurrently".to_string(),
        ],
        before_state: fp,
    })
}

/// Render a sanitized, human-readable preview for any validated [`GitOperationPlan`].
pub fn build_preview(plan: &GitOperationPlan) -> GitOperationPreview {
    let mut details = Vec::new();
    let branch = plan.before_state.branch_label();
    let head_short = plan
        .expected_head_oid
        .as_deref()
        .map(|o| &o[..o.len().min(8)])
        .unwrap_or("unborn");

    let summary = match plan.kind {
        GitOperationKind::Commit => {
            details.push(format!("Branch: {branch} (HEAD={head_short})"));
            details.push(format!(
                "Staged files: {} (only existing index; no auto-stage)",
                plan.staged_file_count
            ));
            for p in &plan.staged_paths_preview {
                details.push(format!("  - {p}"));
            }
            if plan.staged_file_count > plan.staged_paths_preview.len() {
                details.push(format!(
                    "  ... +{} more",
                    plan.staged_file_count - plan.staged_paths_preview.len()
                ));
            }
            if let Some(msg) = &plan.commit_message {
                let first = msg.lines().next().unwrap_or("");
                details.push(format!("Subject: {first}"));
            }
            format!(
                "Commit {} staged file(s) on '{branch}'",
                plan.staged_file_count
            )
        }
        GitOperationKind::Push => {
            let remote = plan.remote.as_deref().unwrap_or("?");
            let dest = plan.destination_branch.as_deref().unwrap_or("?");
            let ff = match plan.push_expected_fast_forward {
                Some(true) => "yes (fast-forward)",
                Some(false) => "NO (likely rejected; no force push)",
                None => "unknown",
            };
            details.push(format!("Branch: {branch} (commit={head_short})"));
            details.push(format!("Destination: {remote}/{dest}"));
            details.push(format!("Expected fast-forward: {ff}"));
            if let Some(roid) = &plan.remote_expected_oid {
                details.push(format!("Remote tip: {}", &roid[..roid.len().min(8)]));
            } else {
                details.push("Remote tip: (branch does not exist on remote yet)".to_string());
            }
            format!("Push {head_short} -> {remote}/{dest} (non-force)")
        }
        GitOperationKind::CommitPush => {
            format!(
                "Commit {} staged file(s) on '{branch}', then separately approve push",
                plan.staged_file_count
            )
        }
        GitOperationKind::Merge => {
            let src = plan.source_branch.as_deref().unwrap_or("?");
            let src_short = plan
                .source_oid
                .as_deref()
                .map(|o| &o[..o.len().min(8)])
                .unwrap_or("?");
            let dest = plan.destination_branch.as_deref().unwrap_or(&branch);
            let mode = if plan.push_expected_fast_forward == Some(true) {
                "fast-forward"
            } else {
                "standard merge (no-edit)"
            };
            details.push(format!("Source: {src} ({src_short})"));
            details.push(format!("Destination: {dest} ({head_short})"));
            details.push(format!("Strategy: {mode}"));
            details.push("Preflight: clean (git merge-tree --write-tree exit 0)".to_string());
            format!("Merge '{src}' ({src_short}) into '{dest}'")
        }
    };

    GitOperationPreview {
        plan_id: plan.plan_id.clone(),
        kind: plan.kind,
        summary,
        details,
        warnings: plan.warnings.clone(),
        requires_explicit_approval: true,
        destructive_flags_used: false,
    }
}

fn verify_author_identity(repo_root: &Path) -> Result<(), GitOperationError> {
    let name_ok = run_git_raw(&["var", "GIT_AUTHOR_IDENT"], repo_root)
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false);
    if !name_ok {
        return Err(GitOperationError::MissingAuthorIdentity);
    }
    Ok(())
}

fn resolve_push_target(
    repo_root: &Path,
    current_branch: Option<&str>,
    explicit_remote: Option<&str>,
    explicit_branch: Option<&str>,
) -> Result<(String, String), GitOperationError> {
    let upstream = current_branch.and_then(|b| {
        let spec = format!("{b}@{{upstream}}");
        run_git_raw(
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &spec],
            repo_root,
        )
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
    });

    if let (Some(r), Some(b)) = (explicit_remote, explicit_branch) {
        return Ok((r.to_string(), b.to_string()));
    }

    if let Some(up) = upstream
        && let Some((up_remote, up_branch)) = up.split_once('/')
    {
        let r = explicit_remote.unwrap_or(up_remote).to_string();
        let b = explicit_branch.unwrap_or(up_branch).to_string();
        return Ok((r, b));
    }

    let remotes = list_remotes(repo_root)?;
    if remotes.is_empty() {
        return Err(GitOperationError::MissingRemote(
            explicit_remote.unwrap_or("(none configured)").to_string(),
        ));
    }

    let remote = match explicit_remote {
        Some(r) => r.to_string(),
        None if remotes.len() == 1 => remotes[0].name.clone(),
        None => {
            return Err(GitOperationError::AmbiguousUpstream(format!(
                "multiple remotes ({}) and no upstream configured; pass --remote and --branch",
                remotes
                    .iter()
                    .map(|r| r.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    };

    let branch = match explicit_branch.or(current_branch) {
        Some(b) => b.to_string(),
        None => {
            return Err(GitOperationError::AmbiguousUpstream(
                "detached HEAD with no upstream; pass explicit --branch".to_string(),
            ));
        }
    };

    Ok((remote, branch))
}

pub(crate) fn inspect_remote_ref_public(
    repo_root: &Path,
    remote: &str,
    branch: &str,
) -> Result<(Option<String>, Vec<String>), GitOperationError> {
    inspect_remote_ref(repo_root, remote, branch)
}

fn inspect_remote_ref(
    repo_root: &Path,
    remote: &str,
    branch: &str,
) -> Result<(Option<String>, Vec<String>), GitOperationError> {
    let mut warnings = Vec::new();
    let ref_name = format!("refs/heads/{branch}");
    // Prefer non-mutating `ls-remote` when reachable (works seamlessly for local bare remotes and SSH/HTTPS).
    let ls = run_git_raw(&["ls-remote", "--heads", remote, &ref_name], repo_root)
        .map_err(map_git_err)?;
    if ls.status.success() {
        let txt = String::from_utf8_lossy(&ls.stdout);
        let oid = txt
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().next())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Ok((oid, warnings));
    }

    // Fall back to local remote-tracking ref (without storing or exposing credentials).
    let err_txt = sanitize_git_output(&String::from_utf8_lossy(&ls.stderr));
    let err_low = err_txt.to_ascii_lowercase();
    if err_low.contains("authentication")
        || err_low.contains("could not read username")
        || err_low.contains("permission denied")
    {
        return Err(GitOperationError::AuthenticationFailed(err_txt));
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let tr =
        run_git_raw(&["rev-parse", "--verify", "-q", &tracking], repo_root).map_err(map_git_err)?;
    if tr.status.success() {
        warnings.push(
            "remote unreachable during preflight; using local remote-tracking ref".to_string(),
        );
        let oid = String::from_utf8_lossy(&tr.stdout).trim().to_string();
        Ok((if oid.is_empty() { None } else { Some(oid) }, warnings))
    } else {
        warnings.push(format!("could not verify remote tip: {err_txt}"));
        Ok((None, warnings))
    }
}

fn resolve_source_commit(repo_root: &Path, branch: &str) -> Result<String, GitOperationError> {
    let full = format!("{branch}^{{commit}}");
    let out = run_git_raw(&["rev-parse", "--verify", "--quiet", &full], repo_root)
        .map_err(map_git_err)?;
    if !out.status.success() {
        return Err(GitOperationError::InvalidBranch(branch.to_string()));
    }
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() != 1 {
        return Err(GitOperationError::InvalidBranch(format!(
            "ambiguous branch/ref '{branch}'"
        )));
    }
    Ok(lines[0].trim().to_string())
}

fn is_ancestor(repo_root: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git_raw(
        &["merge-base", "--is-ancestor", ancestor, descendant],
        repo_root,
    )
    .map(|o| o.status.code() == Some(0))
    .unwrap_or(false)
}

fn resolve_upstream_and_divergence(repo_root: &Path) -> (Option<String>, Option<u64>, Option<u64>) {
    let up = run_git_raw(
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        repo_root,
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .filter(|s| !s.is_empty());

    let Some(upstream) = up else {
        return (None, None, None);
    };

    let counts = run_git_raw(
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("HEAD...{upstream}"),
        ],
        repo_root,
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    let (ahead, behind) = counts
        .and_then(|s| {
            let mut it = s.split_whitespace();
            let a = it.next()?.parse::<u64>().ok()?;
            let b = it.next()?.parse::<u64>().ok()?;
            Some((Some(a), Some(b)))
        })
        .unwrap_or((None, None));

    (Some(upstream), ahead, behind)
}

fn parse_track_counts(track: &str) -> (Option<u64>, Option<u64>) {
    let mut ahead = None;
    let mut behind = None;
    let trimmed = track.trim().trim_start_matches('[').trim_end_matches(']');
    for part in trimmed.split(',') {
        let p = part.trim();
        if let Some(n) = p.strip_prefix("ahead ") {
            ahead = n.parse().ok();
        } else if let Some(n) = p.strip_prefix("behind ") {
            behind = n.parse().ok();
        }
    }
    (ahead, behind)
}

fn count_porcelain_z(raw: &[u8]) -> (usize, usize, usize, usize) {
    let mut staged = 0usize;
    let mut unstaged = 0usize;
    let mut untracked = 0usize;
    let mut unmerged = 0usize;

    let mut it = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    while let Some(rec) = it.next() {
        if rec.len() < 3 {
            continue;
        }
        let x = rec[0];
        let y = rec[1];
        if x == b'R' || x == b'C' {
            let _ = it.next(); // skip second path of NUL-delimited rename/copy entry
        }
        if x == b'?' && y == b'?' {
            untracked += 1;
        } else if matches!((x, y), (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D')) {
            unmerged += 1;
        } else {
            if x != b' ' {
                staged += 1;
            }
            if y != b' ' {
                unstaged += 1;
            }
        }
    }
    (staged, unstaged, untracked, unmerged)
}

fn new_plan_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos}")
}

fn map_git_err(err: crate::git::GitError) -> GitOperationError {
    GitOperationError::CommandFailed {
        command: "git".to_string(),
        status: None,
        stderr: sanitize_git_output(&err.to_string()),
    }
}

fn bytes_to_pathbuf(raw: &[u8]) -> PathBuf {
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(trimmed))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(trimmed).into_owned())
    }
}
