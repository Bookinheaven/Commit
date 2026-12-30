//! Subprocess-based `GitBackend` implementation.

use crate::diff::{DEFAULT_DIFF_SPOOL_THRESHOLD_BYTES, DiffStorage};
use crate::git::parser::{has_unmerged_index_entries, parse_staged_manifest};
use crate::git::runner::{run_git_checked, run_git_raw, run_git_to_diff_storage};
use crate::git::snapshot::{HeadState, ObjectId, RepositorySnapshot, SnapshotFingerprint};
use crate::git::{GitBackend, GitError};
use std::path::{Path, PathBuf};

/// Subprocess `git` backend using NUL-delimited plumbing and OID blob reads.
#[derive(Debug, Default, Clone, Copy)]
pub struct SubprocessGitBackend;

impl SubprocessGitBackend {
    fn resolve_repo_paths(&self, cwd: &Path) -> Result<(PathBuf, PathBuf), GitError> {
        let bare_bytes = run_git_checked(&["rev-parse", "--is-bare-repository"], cwd)?;
        let is_bare = String::from_utf8_lossy(&bare_bytes).trim() == "true";

        let git_dir_bytes =
            run_git_checked(&["rev-parse", "--path-format=absolute", "--git-dir"], cwd)?;
        let git_dir = bytes_to_pathbuf(&git_dir_bytes);

        if is_bare {
            return Err(GitError::BareRepository(git_dir));
        }

        let root_bytes = run_git_checked(
            &["rev-parse", "--path-format=absolute", "--show-toplevel"],
            cwd,
        )?;
        let repo_root = bytes_to_pathbuf(&root_bytes);

        Ok((repo_root, git_dir))
    }

    fn resolve_head_state(&self, repo_root: &Path) -> Result<HeadState, GitError> {
        let head_out = run_git_raw(&["rev-parse", "--verify", "-q", "HEAD"], repo_root)?;
        let ref_out = run_git_raw(&["symbolic-ref", "-q", "HEAD"], repo_root)?;

        let head_code = head_out.status.code();
        let ref_code = ref_out.status.code();

        if !matches!(head_code, Some(0 | 1)) {
            return Err(GitError::CommandFailed {
                command: "git rev-parse --verify -q HEAD".to_string(),
                status: head_code,
                stderr: String::from_utf8_lossy(&head_out.stderr).trim().to_string(),
            });
        }
        if !matches!(ref_code, Some(0 | 1)) {
            return Err(GitError::CommandFailed {
                command: "git symbolic-ref -q HEAD".to_string(),
                status: ref_code,
                stderr: String::from_utf8_lossy(&ref_out.stderr).trim().to_string(),
            });
        }

        match (head_code, ref_code) {
            (Some(0), Some(0)) => {
                let oid_str = String::from_utf8_lossy(&head_out.stdout);
                let oid = ObjectId::from_raw(&oid_str).ok_or_else(|| {
                    GitError::InvalidRepositoryState("HEAD resolved to empty/zero OID".to_string())
                })?;
                let branch_ref = String::from_utf8_lossy(&ref_out.stdout).trim().to_string();
                Ok(HeadState::Normal { oid, branch_ref })
            }
            (Some(0), Some(1)) => {
                let oid_str = String::from_utf8_lossy(&head_out.stdout);
                let oid = ObjectId::from_raw(&oid_str).ok_or_else(|| {
                    GitError::InvalidRepositoryState(
                        "Detached HEAD resolved to empty/zero OID".to_string(),
                    )
                })?;
                Ok(HeadState::Detached { oid })
            }
            (Some(1), Some(0)) => {
                let branch_ref = String::from_utf8_lossy(&ref_out.stdout).trim().to_string();
                Ok(HeadState::Unborn { branch_ref })
            }
            _ => Err(GitError::InvalidRepositoryState(
                "neither HEAD commit nor symbolic ref could be resolved".to_string(),
            )),
        }
    }

    fn compute_fingerprint_with_index(
        &self,
        index_bytes: &[u8],
        head_state: &HeadState,
    ) -> SnapshotFingerprint {
        let mut hasher = blake3::Hasher::new();

        hasher.update(b"index:");
        hasher.update(&(index_bytes.len() as u64).to_le_bytes());
        hasher.update(index_bytes);

        let (head_oid, branch_ref) = match head_state {
            HeadState::Normal { oid, branch_ref } => {
                (oid.as_str().as_bytes(), branch_ref.as_bytes())
            }
            HeadState::Detached { oid } => (oid.as_str().as_bytes(), b"".as_slice()),
            HeadState::Unborn { branch_ref } => (b"".as_slice(), branch_ref.as_bytes()),
        };

        hasher.update(b"head:");
        hasher.update(&(head_oid.len() as u64).to_le_bytes());
        hasher.update(head_oid);

        hasher.update(b"ref:");
        hasher.update(&(branch_ref.len() as u64).to_le_bytes());
        hasher.update(branch_ref);

        SnapshotFingerprint::new(hasher.finalize().to_hex().to_string())
    }
}

impl GitBackend for SubprocessGitBackend {
    fn capture_snapshot(&self, cwd: &Path) -> Result<RepositorySnapshot, GitError> {
        self.capture_snapshot_with_threshold(cwd, DEFAULT_DIFF_SPOOL_THRESHOLD_BYTES)
    }

    fn capture_snapshot_with_threshold(
        &self,
        cwd: &Path,
        spool_threshold_bytes: usize,
    ) -> Result<RepositorySnapshot, GitError> {
        let (repo_root, git_dir) = self.resolve_repo_paths(cwd)?;
        let head_state = self.resolve_head_state(&repo_root)?;

        let index_before = run_git_checked(&["ls-files", "--stage", "-z"], &repo_root)?;
        if has_unmerged_index_entries(&index_before) {
            return Err(GitError::UnmergedPaths);
        }
        let fp_before = self.compute_fingerprint_with_index(&index_before, &head_state);

        let raw_z = run_git_checked(
            &[
                "diff",
                "--cached",
                "--no-relative",
                "--ignore-submodules=dirty",
                "--raw",
                "-z",
            ],
            &repo_root,
        )?;
        let numstat_z = run_git_checked(
            &[
                "diff",
                "--cached",
                "--no-relative",
                "--ignore-submodules=dirty",
                "--numstat",
                "-z",
            ],
            &repo_root,
        )?;
        let manifest = parse_staged_manifest(&raw_z, &numstat_z)?;

        let staged_diff = if manifest.entries.is_empty() {
            DiffStorage::InMemory(Vec::new())
        } else {
            run_git_to_diff_storage(
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--no-relative",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    "--submodule=short",
                    "--ignore-submodules=dirty",
                    "--unified=3",
                ],
                &repo_root,
                spool_threshold_bytes,
            )?
        };

        let head_after = self.resolve_head_state(&repo_root)?;
        let index_after = run_git_checked(&["ls-files", "--stage", "-z"], &repo_root)?;
        let fp_after = self.compute_fingerprint_with_index(&index_after, &head_after);

        if fp_before != fp_after {
            return Err(GitError::InvalidRepositoryState(
                "staged index or HEAD changed while capturing snapshot".to_string(),
            ));
        }

        Ok(RepositorySnapshot {
            repo_root,
            git_dir,
            head_state,
            manifest,
            staged_diff,
            fingerprint: fp_after,
        })
    }

    fn compute_fingerprint(&self, repo_root: &Path) -> Result<SnapshotFingerprint, GitError> {
        let head_state = self.resolve_head_state(repo_root)?;
        let index_bytes = run_git_checked(&["ls-files", "--stage", "-z"], repo_root)?;
        Ok(self.compute_fingerprint_with_index(&index_bytes, &head_state))
    }

    fn read_blob(&self, repo_root: &Path, oid: &ObjectId) -> Result<Vec<u8>, GitError> {
        const MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024;
        if let Ok(sz_out) = run_git_checked(&["cat-file", "-s", oid.as_str()], repo_root)
            && let Ok(sz) = String::from_utf8_lossy(&sz_out).trim().parse::<u64>()
            && sz > MAX_BLOB_BYTES
        {
            return Err(GitError::InvalidRepositoryState(format!(
                "blob '{}' exceeds maximum in-memory read size ({sz} > {MAX_BLOB_BYTES} bytes)",
                oid.as_str()
            )));
        }
        run_git_checked(&["cat-file", "blob", oid.as_str()], repo_root)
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
