//! Comprehensive integration tests for M6.3 Human-Approved Git Workflow Operations.
//!
//! Uses isolated temporary Git repositories and local bare remotes only.
//! Never touches the user's real repository, network, or Ollama.

use commit::git_workflow::{
    ApprovalSource, CommitRequest, GitOperationApproval, GitOperationError, GitOperationKind,
    GitOperationState, GitWorkflowService, MergeRequest, PushRequest, RepoOperationLock,
    SecureMessageFile, build_preview, compute_state_fingerprint, detect_unfinished_operation,
    inspect_repo_status, list_local_branches, plan_commit, plan_merge, plan_push, preflight_merge,
    sanitize_git_output,
};
use commit::policy::ResourceProfile;
use commit::tui::components::git_workflow::{render_preview, render_push_confirm, render_result};
use commit::tui::input::{UiAction, map_key_event};
use commit::tui::state::{TuiRepoSummary, TuiScreen, TuiState};
use commit::tui::theme::TuiTheme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "commit-git-wf-test-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(repo: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {:?}:\nstdout: {}\nstderr: {}",
        args,
        repo,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn git_raw(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&git(repo, args).stdout)
        .trim()
        .to_string()
}

fn init_repo() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "-b", "main"]);
    git(&root, &["config", "user.name", "Test Developer"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    fs::write(root.join("README.md"), "initial\n").unwrap();
    git(&root, &["add", "README.md"]);
    git(&root, &["commit", "-m", "chore: initial commit"]);
    (tmp, root)
}

fn init_bare_remote(tmp: &TempDir, name: &str) -> PathBuf {
    let remote = tmp.path().join(name);
    fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]);
    remote
}

fn init_repo_with_remote() -> (TempDir, PathBuf, PathBuf) {
    let (tmp, repo) = init_repo();
    let remote = tmp.path().join("origin.git");
    fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "--bare", "-b", "main"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-u", "origin", "main"]);
    (tmp, repo, remote)
}

fn approve(plan: &commit::git_workflow::GitOperationPlan) -> GitOperationApproval {
    GitOperationApproval::for_plan(plan, ApprovalSource::InteractiveCli, 1_700_000_000_000)
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn commit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_commit")
}

// ---------------------------------------------------------------------------
// Commit scenarios (1-12)
// ---------------------------------------------------------------------------

#[test]
fn commit_staged_mod_add_del_excludes_unstaged_and_untracked() {
    let (_tmp, repo) = init_repo();
    fs::write(repo.join("keep.txt"), "base\n").unwrap();
    fs::write(repo.join("remove.txt"), "gone\n").unwrap();
    git(&repo, &["add", "keep.txt", "remove.txt"]);
    git(&repo, &["commit", "-m", "chore: seed files"]);
    let head_before = git_stdout(&repo, &["rev-parse", "HEAD"]);

    // Stage mod + add + del.
    fs::write(repo.join("keep.txt"), "staged\n").unwrap();
    fs::write(repo.join("added.txt"), "new\n").unwrap();
    fs::remove_file(repo.join("remove.txt")).unwrap();
    git(&repo, &["add", "-A", "keep.txt", "added.txt", "remove.txt"]);

    // Leave unstaged edit on README.md and untracked file untouched.
    fs::write(repo.join("README.md"), "unstaged edit\n").unwrap();
    fs::write(repo.join("scratch.tmp"), "untracked\n").unwrap();

    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: stage mod add del".to_string(),
            validate_conventional: true,
        },
    )
    .expect("plan_commit");
    assert_eq!(plan.staged_file_count, 3);

    let res = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .expect("execute_commit");
    assert_eq!(res.state, GitOperationState::Completed);
    assert!(!res.tree_discrepancy);
    assert_eq!(res.parent_oids, vec![head_before]);
    let head_after = git_stdout(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(res.commit_oid.as_deref(), Some(head_after.as_str()));

    let committed_files = git_stdout(
        &repo,
        &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"],
    );
    let mut names: Vec<&str> = committed_files.lines().collect();
    names.sort();
    assert_eq!(names, vec!["added.txt", "keep.txt", "remove.txt"]);

    // Unstaged and untracked changes must remain untouched.
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "unstaged edit\n"
    );
    assert!(repo.join("scratch.tmp").exists());
    let status = inspect_repo_status(&repo).expect("status");
    assert_eq!(status.staged_count, 0);
    assert_eq!(status.unstaged_count, 1);
    assert_eq!(status.untracked_count, 1);
}

#[test]
fn commit_rejects_unmerged_index_and_nothing_staged() {
    let (_tmp, repo) = init_repo();

    // Nothing staged.
    let err = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: empty".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap_err();
    assert!(matches!(err, GitOperationError::NothingStaged));

    // Create real merge conflict to leave unmerged index entries.
    git(&repo, &["checkout", "-b", "feat"]);
    fs::write(repo.join("README.md"), "feat line\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "feat: edit"]);
    git(&repo, &["checkout", "main"]);
    fs::write(repo.join("README.md"), "main line\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "fix: edit"]);
    let merge = git_raw(&repo, &["merge", "feat"]);
    assert!(!merge.status.success());

    let err = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: should reject".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap_err();
    assert!(matches!(err, GitOperationError::UnmergedIndex));
}

#[test]
fn commit_rejects_empty_message_and_missing_author_identity() {
    let (_tmp, repo) = init_repo();
    fs::write(repo.join("a.txt"), "hello\n").unwrap();
    git(&repo, &["add", "a.txt"]);

    let err = plan_commit(
        &repo,
        CommitRequest {
            message: "   \n  ".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap_err();
    assert!(matches!(err, GitOperationError::EmptyCommitMessage));

    // Isolated repo with no local/global author identity.
    let iso = TempDir::new().unwrap();
    let iso_root = iso.path();
    git(iso_root, &["init", "-b", "main"]);
    fs::write(iso_root.join("x.txt"), "x\n").unwrap();
    git(iso_root, &["add", "x.txt"]);

    let out = Command::new(commit_bin())
        .args([
            "git",
            "commit",
            "--path",
            iso_root.to_str().unwrap(),
            "--message",
            "feat: no author",
            "--dry-run",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", iso_root)
        .env("XDG_CONFIG_HOME", iso_root)
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("author identity"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn commit_rejects_snapshot_changed_after_approval() {
    let (_tmp, repo) = init_repo();
    fs::write(repo.join("a.txt"), "v1\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: v1".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let approval = approve(&plan);

    // Mutate staged index after approval.
    fs::write(repo.join("a.txt"), "v2\n").unwrap();
    git(&repo, &["add", "a.txt"]);

    let err = GitWorkflowService
        .execute_commit(&plan, &approval)
        .unwrap_err();
    assert!(matches!(err, GitOperationError::SnapshotChanged(_)));
}

#[cfg(unix)]
#[test]
fn commit_reports_hook_failure_and_hook_tree_discrepancy_without_reset() {
    let (_tmp, repo) = init_repo();
    let hooks_dir = repo.join(".git/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let hook = hooks_dir.join("pre-commit");

    // Case 1: failing pre-commit hook.
    write_executable(
        &hook,
        "#!/bin/sh\necho 'pre-commit hook rejected lint' >&2\nexit 1\n",
    );
    fs::write(repo.join("a.txt"), "data\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    let head_before = git_stdout(&repo, &["rev-parse", "HEAD"]);
    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: blocked by hook".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let err = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .unwrap_err();
    assert!(
        matches!(err, GitOperationError::HookFailed { .. }),
        "expected HookFailed, got {err:?}"
    );
    assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), head_before);

    // Case 2: pre-commit hook modifies and re-stages a file, causing tree discrepancy.
    write_executable(
        &hook,
        "#!/bin/sh\necho 'hook-injected' >> a.txt\ngit add a.txt\nexit 0\n",
    );
    let plan2 = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: hook mutates index".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let res = GitWorkflowService
        .execute_commit(&plan2, &approve(&plan2))
        .expect("commit completes with discrepancy warning");
    assert!(res.tree_discrepancy);
    assert_ne!(res.expected_tree_oid, res.committed_tree_oid);
    assert!(res.recovery_hint.is_some());
    assert!(
        git_stdout(&repo, &["show", "HEAD:a.txt"]).contains("hook-injected"),
        "commit must NOT be auto-reset"
    );
}

#[test]
fn commit_handles_unusual_filenames_spaces_quotes_and_unicode() {
    let (_tmp, repo) = init_repo();
    let unusual = "dir with spaces/file 'quoted' café.txt";
    fs::create_dir_all(repo.join("dir with spaces")).unwrap();
    fs::write(repo.join(unusual), "unicode ✓\n").unwrap();
    git(&repo, &["add", unusual]);

    let status = inspect_repo_status(&repo).unwrap();
    assert_eq!(status.staged_count, 1);

    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: add unusual filename".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    assert_eq!(plan.staged_file_count, 1);

    let res = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .unwrap();
    assert_eq!(res.state, GitOperationState::Completed);
    let committed = git_stdout(
        &repo,
        &[
            "-c",
            "core.quotePath=false",
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            "HEAD",
        ],
    );
    assert_eq!(committed, unusual);
}

#[test]
fn commit_on_unborn_head_succeeds_with_no_parents() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    git(repo, &["init", "-b", "main"]);
    git(repo, &["config", "user.name", "Test"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    fs::write(repo.join("first.txt"), "hello\n").unwrap();
    git(repo, &["add", "first.txt"]);

    let plan = plan_commit(
        repo,
        CommitRequest {
            message: "feat: initial commit".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let res = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .unwrap();
    assert!(res.parent_oids.is_empty());
    assert!(res.commit_oid.is_some());
}

// ---------------------------------------------------------------------------
// Push scenarios (13-20)
// ---------------------------------------------------------------------------

#[test]
fn push_explicit_remote_and_upstream_succeed_without_force() {
    let (tmp, repo, remote) = init_repo_with_remote();
    fs::write(repo.join("README.md"), "updated\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-m", "feat: update readme"]);
    let local_oid = git_stdout(&repo, &["rev-parse", "HEAD"]);

    // Push via upstream config.
    let plan = plan_push(&repo, PushRequest::default()).unwrap();
    assert_eq!(plan.remote.as_deref(), Some("origin"));
    assert_eq!(plan.destination_branch.as_deref(), Some("main"));
    assert_eq!(plan.push_expected_fast_forward, Some(true));
    let preview = build_preview(&plan);
    assert!(!preview.destructive_flags_used);
    assert!(preview.requires_explicit_approval);

    let res = GitWorkflowService
        .execute_push(&plan, &approve(&plan))
        .unwrap();
    assert_eq!(res.state, GitOperationState::Completed);
    assert_eq!(
        git_stdout(&remote, &["rev-parse", "refs/heads/main"]),
        local_oid
    );

    // Push to a second explicit remote.
    let second = init_bare_remote(&tmp, "backup.git");
    git(
        &repo,
        &["remote", "add", "backup", second.to_str().unwrap()],
    );
    let plan2 = plan_push(
        &repo,
        PushRequest {
            remote: Some("backup".to_string()),
            destination_branch: Some("main".to_string()),
        },
    )
    .unwrap();
    GitWorkflowService
        .execute_push(&plan2, &approve(&plan2))
        .unwrap();
    assert_eq!(
        git_stdout(&second, &["rev-parse", "refs/heads/main"]),
        local_oid
    );
}

#[test]
fn push_missing_remote_and_ambiguous_upstream_rejected() {
    let (tmp, repo) = init_repo();

    // No remotes configured.
    let err = plan_push(&repo, PushRequest::default()).unwrap_err();
    assert!(matches!(err, GitOperationError::MissingRemote(_)));

    // Explicit missing remote.
    let err = plan_push(
        &repo,
        PushRequest {
            remote: Some("ghost".to_string()),
            destination_branch: Some("main".to_string()),
        },
    )
    .unwrap_err();
    assert!(matches!(err, GitOperationError::MissingRemote(_)));

    // Two remotes and no upstream -> AmbiguousUpstream.
    let r1 = init_bare_remote(&tmp, "r1.git");
    let r2 = init_bare_remote(&tmp, "r2.git");
    git(&repo, &["remote", "add", "r1", r1.to_str().unwrap()]);
    git(&repo, &["remote", "add", "r2", r2.to_str().unwrap()]);
    let err = plan_push(&repo, PushRequest::default()).unwrap_err();
    assert!(matches!(err, GitOperationError::AmbiguousUpstream(_)));
}

#[test]
fn push_rejects_non_fast_forward_and_remote_drift_after_approval() {
    let (tmp, repo, remote) = init_repo_with_remote();

    // Create a second clone that pushes an advance commit to remote.
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    git(&other, &["config", "user.name", "Other"]);
    git(&other, &["config", "user.email", "other@example.com"]);

    // Local repo creates a divergent commit.
    fs::write(repo.join("local.txt"), "local\n").unwrap();
    git(&repo, &["add", "local.txt"]);
    git(&repo, &["commit", "-m", "feat: local commit"]);

    // First test: plan push before remote advances, then remote advances -> SnapshotChanged.
    let plan_before_drift = plan_push(&repo, PushRequest::default()).unwrap();
    let approval_before_drift = approve(&plan_before_drift);

    fs::write(other.join("remote.txt"), "remote\n").unwrap();
    git(&other, &["add", "remote.txt"]);
    git(&other, &["commit", "-m", "feat: remote advance"]);
    git(&other, &["push", "origin", "main"]);
    let remote_oid = git_stdout(&remote, &["rev-parse", "refs/heads/main"]);

    let err = GitWorkflowService
        .execute_push(&plan_before_drift, &approval_before_drift)
        .unwrap_err();
    assert!(matches!(err, GitOperationError::SnapshotChanged(_)));

    // Second test: re-plan push after remote advances -> non-fast-forward rejected, no force!
    let plan_div = plan_push(&repo, PushRequest::default()).unwrap();
    assert_eq!(plan_div.push_expected_fast_forward, Some(false));
    let err = GitWorkflowService
        .execute_push(&plan_div, &approve(&plan_div))
        .unwrap_err();
    assert!(
        matches!(err, GitOperationError::PushRejected(_)),
        "expected PushRejected, got {err:?}"
    );
    // Remote tip must be unchanged (no force push).
    assert_eq!(
        git_stdout(&remote, &["rev-parse", "refs/heads/main"]),
        remote_oid
    );
}

#[test]
fn sanitize_git_output_redacts_embedded_credentials_and_auth_error() {
    let raw = "fatal: unable to access 'https://alice:s3cr3t@example.com/org/repo.git/': Authentication failed";
    let clean = sanitize_git_output(raw);
    assert!(!clean.contains("s3cr3t"));
    assert!(!clean.contains("alice:"));
    assert!(clean.contains("https://***@example.com/org/repo.git/"));

    let ssh = "ssh://git:tok123@host.local/repo.git";
    assert_eq!(sanitize_git_output(ssh), "ssh://***@host.local/repo.git");

    let multi = "a=https://u1:p@1@host1/r b=https://u2:p2@host2/r c=https://example.com/@org/repo";
    assert_eq!(
        sanitize_git_output(multi),
        "a=https://***@host1/r b=https://***@host2/r c=https://example.com/@org/repo"
    );
}

#[cfg(unix)]
#[test]
fn push_reports_authentication_failure_cleanly() {
    let (tmp, repo) = init_repo();
    // Point remote at an askpass-requiring fake credential script by overriding git's helper.
    let fake_remote = tmp.path().join("fake.git");
    fs::create_dir_all(&fake_remote).unwrap();
    // Set up a mock HTTP URL with a local askpass that prints auth failure is unreliable without server;
    // instead verify plan_push / execute_push handle auth error stderr via a wrapper-free non-existent file/url
    // or a local sshCommand that emits Authentication failed.
    let ssh_fail = tmp.path().join("ssh-fail.sh");
    write_executable(
        &ssh_fail,
        "#!/bin/sh\necho 'Permission denied (publickey). Authentication failed for ssh://user:pw@example.com/repo.git' >&2\nexit 128\n",
    );
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "ssh://user:pw@example.com/repo.git",
        ],
    );
    git(
        &repo,
        &["config", "core.sshCommand", ssh_fail.to_str().unwrap()],
    );

    let err = plan_push(&repo, PushRequest::default()).unwrap_err();
    assert!(
        matches!(err, GitOperationError::AuthenticationFailed(_)),
        "expected AuthenticationFailed, got {err:?}"
    );
    let msg = err.to_string();
    assert!(!msg.contains("pw"), "password leaked in error: {msg}");
}

// ---------------------------------------------------------------------------
// Commit-push scenarios (21-24)
// ---------------------------------------------------------------------------

#[test]
fn commit_push_requires_separate_approvals_and_preserves_local_commit_on_push_failure() {
    let (tmp, repo, remote) = init_repo_with_remote();
    fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "a.txt"]);

    // Step 1: commit plan + approval.
    let c_plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: first part".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let c_approval = approve(&c_plan);
    let c_res = GitWorkflowService
        .execute_commit(&c_plan, &c_approval)
        .unwrap();
    let commit_oid = c_res.commit_oid.clone().unwrap();

    // Commit approval must NOT authorize push.
    let p_plan = plan_push(&repo, PushRequest::default()).unwrap();
    let wrong_err = GitWorkflowService
        .execute_push(&p_plan, &c_approval)
        .unwrap_err();
    assert!(matches!(wrong_err, GitOperationError::StaleApproval));

    // Separate push approval succeeds via CLI too, and we verify push failure preserves local commit.
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &["clone", remote.to_str().unwrap(), other.to_str().unwrap()],
    );
    git(&other, &["config", "user.name", "Other"]);
    git(&other, &["config", "user.email", "other@example.com"]);
    fs::write(other.join("remote.txt"), "conflict\n").unwrap();
    git(&other, &["add", "remote.txt"]);
    git(&other, &["commit", "-m", "feat: remote ahead"]);
    git(&other, &["push", "origin", "main"]);

    let p_plan_after = plan_push(&repo, PushRequest::default()).unwrap();
    let push_err = GitWorkflowService
        .execute_push(&p_plan_after, &approve(&p_plan_after))
        .unwrap_err();
    assert!(matches!(push_err, GitOperationError::PushRejected(_)));

    // Local commit is preserved!
    assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), commit_oid);
}

#[test]
fn cli_commit_push_yes_succeeds_end_to_end() {
    let (_tmp, repo, remote) = init_repo_with_remote();
    fs::write(repo.join("cp.txt"), "commit-push\n").unwrap();
    git(&repo, &["add", "cp.txt"]);

    let out = Command::new(commit_bin())
        .args([
            "git",
            "commit-push",
            "--path",
            repo.to_str().unwrap(),
            "--message",
            "feat: commit and push",
            "--yes",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("pure json");
    assert_eq!(parsed["commit"]["state"], "Completed");
    assert_eq!(parsed["push"]["state"], "Completed");
    let local_oid = git_stdout(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(
        git_stdout(&remote, &["rev-parse", "refs/heads/main"]),
        local_oid
    );
}

// ---------------------------------------------------------------------------
// Merge scenarios (25-36)
// ---------------------------------------------------------------------------

#[test]
fn merge_clean_fast_forward_and_non_fast_forward() {
    // Fast-forward merge.
    let (_tmp, repo) = init_repo();
    git(&repo, &["checkout", "-b", "ff"]);
    fs::write(repo.join("ff.txt"), "fast forward\n").unwrap();
    git(&repo, &["add", "ff.txt"]);
    git(&repo, &["commit", "-m", "feat: ff commit"]);
    let ff_oid = git_stdout(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "main"]);

    let fp_before = compute_state_fingerprint(&repo).unwrap();
    let pre = preflight_merge(&repo, "ff").unwrap();
    assert!(pre.clean && pre.fast_forward);
    assert_eq!(compute_state_fingerprint(&repo).unwrap(), fp_before);

    let plan = plan_merge(
        &repo,
        MergeRequest {
            source_branch: "ff".to_string(),
        },
    )
    .unwrap();
    let res = GitWorkflowService
        .execute_merge(&plan, &approve(&plan))
        .unwrap();
    assert_eq!(res.state, GitOperationState::Completed);
    assert_eq!(res.commit_oid.as_deref(), Some(ff_oid.as_str()));

    // Non-fast-forward clean merge.
    let (_tmp2, repo2) = init_repo();
    git(&repo2, &["checkout", "-b", "side"]);
    fs::write(repo2.join("side.txt"), "side\n").unwrap();
    git(&repo2, &["add", "side.txt"]);
    git(&repo2, &["commit", "-m", "feat: side"]);
    let side_oid = git_stdout(&repo2, &["rev-parse", "HEAD"]);
    git(&repo2, &["checkout", "main"]);
    fs::write(repo2.join("main.txt"), "main\n").unwrap();
    git(&repo2, &["add", "main.txt"]);
    git(&repo2, &["commit", "-m", "feat: main"]);
    let main_oid = git_stdout(&repo2, &["rev-parse", "HEAD"]);

    let plan2 = plan_merge(
        &repo2,
        MergeRequest {
            source_branch: "side".to_string(),
        },
    )
    .unwrap();
    assert_eq!(plan2.push_expected_fast_forward, Some(false));
    let res2 = GitWorkflowService
        .execute_merge(&plan2, &approve(&plan2))
        .unwrap();
    assert_eq!(res2.parent_oids.len(), 2);
    assert!(res2.parent_oids.contains(&main_oid));
    assert!(res2.parent_oids.contains(&side_oid));
}

#[test]
fn merge_preflight_detects_text_modify_delete_and_rename_conflicts_without_mutation() {
    // 1. Text conflict.
    let (_t1, r1) = init_repo();
    git(&r1, &["checkout", "-b", "topic"]);
    fs::write(r1.join("README.md"), "topic\n").unwrap();
    git(&r1, &["add", "README.md"]);
    git(&r1, &["commit", "-m", "feat: topic"]);
    git(&r1, &["checkout", "main"]);
    fs::write(r1.join("README.md"), "main\n").unwrap();
    git(&r1, &["add", "README.md"]);
    git(&r1, &["commit", "-m", "feat: main"]);
    let before1 = compute_state_fingerprint(&r1).unwrap();
    let pre1 = preflight_merge(&r1, "topic").unwrap();
    assert!(!pre1.clean);
    assert!(pre1.conflict_paths.contains(&"README.md".to_string()));
    assert_eq!(compute_state_fingerprint(&r1).unwrap(), before1);
    assert!(matches!(
        plan_merge(
            &r1,
            MergeRequest {
                source_branch: "topic".to_string()
            }
        )
        .unwrap_err(),
        GitOperationError::MergeConflicts { .. }
    ));

    // 2. Modify/delete conflict.
    let (_t2, r2) = init_repo();
    fs::write(r2.join("shared.txt"), "base\n").unwrap();
    git(&r2, &["add", "shared.txt"]);
    git(&r2, &["commit", "-m", "feat: seed"]);
    git(&r2, &["checkout", "-b", "del-branch"]);
    fs::remove_file(r2.join("shared.txt")).unwrap();
    git(&r2, &["add", "-A", "shared.txt"]);
    git(&r2, &["commit", "-m", "refactor: delete shared"]);
    git(&r2, &["checkout", "main"]);
    fs::write(r2.join("shared.txt"), "modified on main\n").unwrap();
    git(&r2, &["add", "shared.txt"]);
    git(&r2, &["commit", "-m", "fix: modify shared"]);
    let before2 = compute_state_fingerprint(&r2).unwrap();
    let pre2 = preflight_merge(&r2, "del-branch").unwrap();
    assert!(!pre2.clean);
    assert!(pre2.conflict_paths.contains(&"shared.txt".to_string()));
    assert_eq!(compute_state_fingerprint(&r2).unwrap(), before2);

    // 3. Rename/rename conflict (both branches rename same file differently).
    let (_t3, r3) = init_repo();
    fs::write(r3.join("orig.txt"), "line1\nline2\n").unwrap();
    git(&r3, &["add", "orig.txt"]);
    git(&r3, &["commit", "-m", "feat: orig"]);
    git(&r3, &["checkout", "-b", "ren-branch"]);
    git(&r3, &["mv", "orig.txt", "renamed_side.txt"]);
    git(&r3, &["commit", "-m", "refactor: rename side"]);
    git(&r3, &["checkout", "main"]);
    git(&r3, &["mv", "orig.txt", "renamed_main.txt"]);
    git(&r3, &["commit", "-m", "refactor: rename main"]);
    let before3 = compute_state_fingerprint(&r3).unwrap();
    let pre3 = preflight_merge(&r3, "ren-branch").unwrap();
    assert!(!pre3.clean);
    assert!(!pre3.conflict_paths.is_empty());
    assert_eq!(compute_state_fingerprint(&r3).unwrap(), before3);
}

#[test]
fn merge_rejects_unrelated_histories_dirty_wt_unfinished_op_and_drift() {
    let (_tmp, repo) = init_repo();

    // Unrelated history branch.
    git(&repo, &["checkout", "--orphan", "orphan-br"]);
    git(&repo, &["rm", "-rf", "."]);
    fs::write(repo.join("orphan.txt"), "orphan\n").unwrap();
    git(&repo, &["add", "orphan.txt"]);
    git(&repo, &["commit", "-m", "chore: orphan root"]);
    git(&repo, &["checkout", "main"]);
    assert!(matches!(
        preflight_merge(&repo, "orphan-br").unwrap_err(),
        GitOperationError::UnrelatedHistories
    ));

    // Clean topic branch for drift & dirty checks.
    git(&repo, &["checkout", "-b", "clean-br"]);
    fs::write(repo.join("c1.txt"), "1\n").unwrap();
    git(&repo, &["add", "c1.txt"]);
    git(&repo, &["commit", "-m", "feat: c1"]);
    git(&repo, &["checkout", "main"]);

    // Dirty working tree rejected.
    fs::write(repo.join("README.md"), "dirty\n").unwrap();
    assert!(matches!(
        plan_merge(
            &repo,
            MergeRequest {
                source_branch: "clean-br".to_string()
            }
        )
        .unwrap_err(),
        GitOperationError::DirtyWorkingTree
    ));
    git(&repo, &["checkout", "--", "README.md"]);

    // Source branch drift after approval rejected.
    let plan_src = plan_merge(
        &repo,
        MergeRequest {
            source_branch: "clean-br".to_string(),
        },
    )
    .unwrap();
    let app_src = approve(&plan_src);
    git(&repo, &["checkout", "clean-br"]);
    fs::write(repo.join("c2.txt"), "2\n").unwrap();
    git(&repo, &["add", "c2.txt"]);
    git(&repo, &["commit", "-m", "feat: c2"]);
    git(&repo, &["checkout", "main"]);
    assert!(matches!(
        GitWorkflowService
            .execute_merge(&plan_src, &app_src)
            .unwrap_err(),
        GitOperationError::SnapshotChanged(_)
    ));

    // Destination HEAD drift after approval rejected.
    let plan_dest = plan_merge(
        &repo,
        MergeRequest {
            source_branch: "clean-br".to_string(),
        },
    )
    .unwrap();
    let app_dest = approve(&plan_dest);
    fs::write(repo.join("d.txt"), "dest\n").unwrap();
    git(&repo, &["add", "d.txt"]);
    git(&repo, &["commit", "-m", "feat: dest move"]);
    assert!(matches!(
        GitWorkflowService
            .execute_merge(&plan_dest, &app_dest)
            .unwrap_err(),
        GitOperationError::SnapshotChanged(_)
    ));

    // Existing rebase/merge marker detected and rejected.
    fs::create_dir_all(repo.join(".git/rebase-merge")).unwrap();
    assert!(detect_unfinished_operation(&repo.join(".git")).is_some());
    assert!(matches!(
        plan_merge(
            &repo,
            MergeRequest {
                source_branch: "clean-br".to_string()
            }
        )
        .unwrap_err(),
        GitOperationError::UnfinishedOperation(_)
    ));
    fs::remove_dir_all(repo.join(".git/rebase-merge")).unwrap();
}

// ---------------------------------------------------------------------------
// Approval, lock, CLI purity, and TUI scenarios (37-44)
// ---------------------------------------------------------------------------

#[test]
fn stale_approval_lock_and_secure_message_file_enforced() {
    let (_tmp, repo) = init_repo();
    fs::write(repo.join("f.txt"), "f\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: locked".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();

    // Wrong kind approval rejected.
    let bad = GitOperationApproval {
        plan_id: plan.plan_id.clone(),
        approved_kind: GitOperationKind::Push,
        approved_state_hash: plan.before_state.combined_hash.clone(),
        source: ApprovalSource::ExplicitYesFlag,
        approved_at_epoch_ms: 0,
    };
    assert!(matches!(
        GitWorkflowService.execute_commit(&plan, &bad).unwrap_err(),
        GitOperationError::StaleApproval
    ));

    // Exclusive repo lock prevents concurrent operations.
    let _lock = RepoOperationLock::acquire(&repo.join(".git")).unwrap();
    let locked_err = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .unwrap_err();
    assert!(matches!(locked_err, GitOperationError::RepositoryLocked));
    drop(_lock);

    // SecureMessageFile permissions and RAII cleanup.
    let mf = SecureMessageFile::write("secret commit draft").unwrap();
    let mf_path = mf.path().to_path_buf();
    assert!(mf_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&mf_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    drop(mf);
    assert!(!mf_path.exists());
}

#[test]
fn cli_non_interactive_refusal_dry_run_json_purity_and_branches() {
    let (_tmp, repo, _remote) = init_repo_with_remote();
    fs::write(repo.join("x.txt"), "x\n").unwrap();
    git(&repo, &["add", "x.txt"]);
    let head_before = git_stdout(&repo, &["rev-parse", "HEAD"]);

    // Non-interactive without --yes is refused and makes zero mutations.
    let refused = Command::new(commit_bin())
        .args([
            "git",
            "commit",
            "--path",
            repo.to_str().unwrap(),
            "--message",
            "feat: should refuse",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--yes"),
        "expected refusal hint in stderr"
    );
    assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), head_before);

    // --dry-run --format json outputs pure JSON and makes zero mutations.
    let dry = Command::new(commit_bin())
        .args([
            "git",
            "commit",
            "--path",
            repo.to_str().unwrap(),
            "--message",
            "feat: dry run",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success());
    assert!(dry.stderr.is_empty());
    let prev: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("valid json preview");
    assert_eq!(prev["destructive_flags_used"], false);
    assert_eq!(prev["requires_explicit_approval"], true);
    assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), head_before);

    // status --format json outputs pure JSON.
    let st = Command::new(commit_bin())
        .args([
            "git",
            "status",
            "--path",
            repo.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(st.status.success());
    assert!(st.stderr.is_empty());
    let st_json: serde_json::Value = serde_json::from_slice(&st.stdout).expect("valid json status");
    assert_eq!(st_json["branch"], "main");
    assert_eq!(st_json["staged_count"], 1);

    // list_local_branches sees main with origin/main upstream.
    let branches = list_local_branches(&repo).unwrap();
    assert_eq!(branches.len(), 1);
    assert!(branches[0].is_current);
    assert_eq!(branches[0].upstream.as_deref(), Some("origin/main"));

    // Existing `commit snapshot` command continues to work cleanly.
    let snap = Command::new(commit_bin())
        .args([
            "snapshot",
            "--path",
            repo.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(snap.status.success());
    let snap_json: serde_json::Value = serde_json::from_slice(&snap.stdout).expect("snapshot json");
    assert_eq!(snap_json["staged_file_count"], 1);

    // --yes commits cleanly.
    let ok = Command::new(commit_bin())
        .args([
            "git",
            "commit",
            "--path",
            repo.to_str().unwrap(),
            "--message",
            "feat: approved via yes",
            "--yes",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(ok.status.success());
    let res_json: serde_json::Value = serde_json::from_slice(&ok.stdout).expect("result json");
    assert_eq!(res_json["state"], "Completed");
    assert_ne!(git_stdout(&repo, &["rev-parse", "HEAD"]), head_before);
}

#[test]
fn tui_keybindings_and_git_workflow_screens_render_cleanly() {
    let (_tmp, repo) = init_repo();
    fs::write(repo.join("t.txt"), "tui\n").unwrap();
    git(&repo, &["add", "t.txt"]);

    // Key mappings on Review, GitPreview, GitPushConfirm, GitResult.
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT)
        ),
        UiAction::RequestGitCommit
    );
    assert_eq!(
        map_key_event(
            TuiScreen::Review,
            KeyEvent::new(KeyCode::Char('U'), KeyModifiers::SHIFT)
        ),
        UiAction::RequestGitCommitPush
    );
    assert_eq!(
        map_key_event(
            TuiScreen::GitPreview,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)
        ),
        UiAction::ConfirmGitOperationYes
    );
    assert_eq!(
        map_key_event(
            TuiScreen::GitPreview,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)
        ),
        UiAction::ConfirmGitOperationNo
    );
    assert_eq!(
        map_key_event(
            TuiScreen::GitPushConfirm,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
        ),
        UiAction::ConfirmGitOperationNo
    );
    assert_eq!(
        map_key_event(
            TuiScreen::GitResult,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
        ),
        UiAction::Back
    );

    // Render all three Git workflow screens through TestBackend.
    let plan = plan_commit(
        &repo,
        CommitRequest {
            message: "feat: tui preview".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let preview = build_preview(&plan);
    let mut state = TuiState::new(
        TuiRepoSummary {
            repo_label: "tmp".to_string(),
            head_label: "main".to_string(),
            staged_files: 1,
            additions: 1,
            deletions: 0,
            hunks: 1,
            storage_mode: "in-memory".to_string(),
            is_git_repo: true,
            repo_identity_fingerprint: Some("fp".to_string()),
            snapshot_fingerprint: Some("snap".to_string()),
            file_previews: vec!["A  t.txt".to_string()],
        },
        ResourceProfile::Balanced,
        "Conventional".to_string(),
        1,
        None,
    );
    state.git_push_after_commit = true;
    state.git_pending_plan = Some(plan.clone());
    state.git_preview = Some(preview);

    let theme = TuiTheme::default();
    let backend = TestBackend::new(90, 24);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal
        .draw(|f| render_preview(f, f.area(), &state, &theme))
        .unwrap();
    let buf_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(buf_text.contains("Step 1 of 2"));
    assert!(buf_text.contains("feat: tui preview"));

    // Push confirmation screen.
    let res = GitWorkflowService
        .execute_commit(&plan, &approve(&plan))
        .unwrap();
    state.git_last_result = Some(res);
    terminal
        .draw(|f| render_push_confirm(f, f.area(), &state, &theme))
        .unwrap();
    let push_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(push_text.contains("Confirm Push (Step 2 of 2)"));
    assert!(push_text.contains("Local commit created and verified"));

    // Result screen.
    terminal
        .draw(|f| render_result(f, f.area(), &state, &theme))
        .unwrap();
    let res_text: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(res_text.contains("Git Operation Result"));
    assert!(res_text.contains("created commit"));
}

#[test]
fn sanitize_git_output_redacts_query_string_and_bearer_secrets() {
    use commit::git_workflow::sanitize_git_output;

    let raw = concat!(
        "fatal: unable to access 'https://user:ghp_secret@example.com/org/repo.git?ACCESS_TOKEN=tok123&ref=main#h': 403\n",
        "warning: proxy https://api.example.com/hook?api_key=k999&page=2&Sig=s888 failed\n",
        "error: header Authorization: Bearer sk_live_abc123 rejected\n",
        "note: src/auth/token_store.rs updated with token validator",
    );
    let cleaned = sanitize_git_output(raw);

    assert!(!cleaned.contains("ghp_secret"));
    assert!(!cleaned.contains("tok123"));
    assert!(!cleaned.contains("k999"));
    assert!(!cleaned.contains("s888"));
    assert!(!cleaned.contains("sk_live_abc123"));
    assert!(cleaned.contains("https://***@example.com/org/repo.git?ACCESS_TOKEN=***&ref=main#h"));
    assert!(cleaned.contains("api_key=***&page=2&Sig=***"));
    assert!(cleaned.contains("Bearer ***"));
    // Ordinary paths and commit prose must not be corrupted.
    assert!(cleaned.contains("note: src/auth/token_store.rs updated with token validator"));
}
