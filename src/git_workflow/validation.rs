//! Safety checks, credential redaction, lockfile guarding, and temp message handling.

use crate::git_workflow::errors::GitOperationError;
use crate::git_workflow::model::{
    GitOperationApproval, GitOperationPlan, MergePreflightResult, RepositoryStateFingerprint,
    UnfinishedOperationKind,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Detect any unfinished multi-step Git state inside `git_dir`.
pub fn detect_unfinished_operation(git_dir: &Path) -> Option<UnfinishedOperationKind> {
    if git_dir.join("MERGE_HEAD").exists() {
        return Some(UnfinishedOperationKind::Merge);
    }
    if git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists() {
        return Some(UnfinishedOperationKind::Rebase);
    }
    if git_dir.join("CHERRY_PICK_HEAD").exists() {
        return Some(UnfinishedOperationKind::CherryPick);
    }
    if git_dir.join("REVERT_HEAD").exists() {
        return Some(UnfinishedOperationKind::Revert);
    }
    if git_dir.join("BISECT_LOG").exists() {
        return Some(UnfinishedOperationKind::Bisect);
    }
    None
}

/// Strictly verify an explicit approval matches `plan` and the current repository state.
pub fn validate_approval_for_plan(
    plan: &GitOperationPlan,
    approval: &GitOperationApproval,
    current_state: &RepositoryStateFingerprint,
) -> Result<(), GitOperationError> {
    if approval.plan_id != plan.plan_id
        || approval.approved_kind != plan.kind
        || approval.approved_state_hash != plan.before_state.combined_hash
    {
        return Err(GitOperationError::StaleApproval);
    }
    if current_state.combined_hash != plan.before_state.combined_hash {
        return Err(GitOperationError::SnapshotChanged(format!(
            "expected state hash {}, found {}",
            &plan.before_state.combined_hash[..12.min(plan.before_state.combined_hash.len())],
            &current_state.combined_hash[..12.min(current_state.combined_hash.len())]
        )));
    }
    Ok(())
}

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "token",
    "access_token",
    "auth_token",
    "private_token",
    "refresh_token",
    "id_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "auth",
    "authorization",
    "sig",
    "signature",
    "x-amz-signature",
    "x-amz-security-token",
    "x-amz-credential",
    "sas",
];

fn redact_url_query_secrets(url: &str) -> String {
    let Some(q_idx) = url.find('?') else {
        return url.to_string();
    };
    let (base, rest) = url.split_at(q_idx + 1);
    let (query, frag) = match rest.find('#') {
        Some(fi) => (&rest[..fi], &rest[fi..]),
        None => (rest, ""),
    };
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    for (i, part) in query.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        if let Some((k, _v)) = part.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if SENSITIVE_QUERY_KEYS.contains(&kl.as_str()) {
                out.push_str(k);
                out.push_str("=***");
                continue;
            }
        }
        out.push_str(part);
    }
    out.push_str(frag);
    out
}

fn redact_bearer_tokens(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut out = String::with_capacity(line.len());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("bearer ") {
        let idx = pos + rel;
        let after = idx + "bearer ".len();
        out.push_str(&line[pos..after]);
        let tok_end = line[after..]
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ',' | ';'))
            .map(|e| after + e)
            .unwrap_or(line.len());
        if tok_end > after {
            out.push_str("***");
            pos = tok_end;
        } else {
            pos = after;
        }
    }
    out.push_str(&line[pos..]);
    out
}

/// Redact URLs with embedded credentials, sensitive query parameters, and Bearer tokens
/// from Git diagnostics without corrupting ordinary paths or commit messages.
pub fn sanitize_git_output(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.lines() {
        let mut cleaned = line.to_string();
        for scheme in ["https://", "http://", "ssh://"] {
            let mut search_from = 0;
            while let Some(rel_start) = cleaned[search_from..].find(scheme) {
                let start = search_from + rel_start;
                let after_scheme = start + scheme.len();
                let tail = &cleaned[after_scheme..];
                let end_delim = tail
                    .find(|c: char| c.is_whitespace() || c == '\'' || c == '"')
                    .unwrap_or(tail.len());
                let authority_and_rest = &tail[..end_delim];
                let slash_pos = authority_and_rest.find('/').unwrap_or(end_delim);
                let url_end = after_scheme + end_delim;
                let full_url = &cleaned[start..url_end];
                let query_redacted = redact_url_query_secrets(full_url);
                let (before_url, after_url) =
                    (cleaned[..start].to_string(), cleaned[url_end..].to_string());
                let final_url = if let Some(at_pos) = authority_and_rest[..slash_pos].rfind('@') {
                    let after_at_in_orig = scheme.len() + at_pos + 1;
                    // Re-apply query redaction on the portion after '@'.
                    let tail_after_at = redact_url_query_secrets(&full_url[after_at_in_orig..]);
                    format!("{scheme}***@{tail_after_at}")
                } else {
                    query_redacted
                };
                cleaned = format!("{before_url}{final_url}{after_url}");
                search_from = start + final_url.len();
            }
        }
        cleaned = redact_bearer_tokens(&cleaned);
        out.push_str(&cleaned);
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// RAII temporary commit message file created with restrictive permissions (`0600` on Unix).
pub struct SecureMessageFile {
    path: PathBuf,
}

impl SecureMessageFile {
    pub fn write(message: &str) -> Result<Self, GitOperationError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("commit-msg-{pid}-{nanos}.txt"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|e| GitOperationError::Io(format!("create temp message file: {e}")))?;
        file.write_all(message.as_bytes())
            .map_err(|e| GitOperationError::Io(format!("write temp message file: {e}")))?;
        file.flush()
            .map_err(|e| GitOperationError::Io(format!("flush temp message file: {e}")))?;

        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SecureMessageFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// RAII exclusive repository lock preventing two simultaneous Commit mutations on one repo.
pub struct RepoOperationLock {
    path: PathBuf,
}

impl RepoOperationLock {
    pub fn acquire(git_dir: &Path) -> Result<Self, GitOperationError> {
        let path = git_dir.join(".commit-workflow.lock");
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut f) => {
                let _ = writeln!(f, "pid={}", std::process::id());
                Ok(Self { path })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(GitOperationError::RepositoryLocked)
            }
            Err(e) => Err(GitOperationError::Io(format!(
                "acquire repository workflow lock: {e}"
            ))),
        }
    }
}

impl Drop for RepoOperationLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Interpret `git merge-tree --write-tree <dest> <src>` exit status and diagnostics accurately.
pub fn parse_merge_tree_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    source: (&str, &str),
    destination: (&str, &str),
    fast_forward: bool,
) -> Result<MergePreflightResult, GitOperationError> {
    let (source_branch, source_oid) = source;
    let (destination_branch, destination_oid) = destination;
    let out_str = String::from_utf8_lossy(stdout);
    let err_str = sanitize_git_output(&String::from_utf8_lossy(stderr));

    match exit_code {
        Some(0) => Ok(MergePreflightResult {
            clean: true,
            fast_forward,
            source_branch: source_branch.to_string(),
            source_oid: source_oid.to_string(),
            destination_branch: destination_branch.to_string(),
            destination_oid: destination_oid.to_string(),
            conflict_paths: Vec::new(),
            diagnostics: "clean merge calculation (no working-tree or index modifications)"
                .to_string(),
        }),
        Some(1) => {
            // `git merge-tree --write-tree` prints:
            //   <tree-oid>
            //   <mode> <oid> <stage>\t<path>   (conflicting index entries, stage 1..3)
            //   (blank line)
            //   <CONFLICT (...) informational messages>
            let mut paths = Vec::new();
            for line in out_str.lines().skip(1) {
                if line.is_empty() {
                    break;
                }
                if let Some((_, path_part)) = line.split_once('\t') {
                    let p = path_part.trim().to_string();
                    if !p.is_empty() && !paths.contains(&p) {
                        paths.push(p);
                    }
                }
            }
            // Fallback: extract conflict messages after blank line if path table empty.
            let mut detail_lines: Vec<String> = out_str
                .lines()
                .filter(|l| l.starts_with("CONFLICT ") || l.starts_with("Auto-merging "))
                .map(str::to_string)
                .collect();
            if detail_lines.is_empty() && !err_str.is_empty() {
                detail_lines.push(err_str);
            }
            Ok(MergePreflightResult {
                clean: false,
                fast_forward: false,
                source_branch: source_branch.to_string(),
                source_oid: source_oid.to_string(),
                destination_branch: destination_branch.to_string(),
                destination_oid: destination_oid.to_string(),
                conflict_paths: paths,
                diagnostics: detail_lines.join("\n"),
            })
        }
        other => {
            if err_str.to_ascii_lowercase().contains("unrelated histories") {
                return Err(GitOperationError::UnrelatedHistories);
            }
            Err(GitOperationError::CommandFailed {
                command: "git merge-tree --write-tree".to_string(),
                status: other,
                stderr: err_str,
            })
        }
    }
}
