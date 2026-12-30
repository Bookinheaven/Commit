//! Subprocess execution helpers for Git commands without shell interpolation.

use crate::diff::DiffStorage;
use crate::git::GitError;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Execute `git` with explicit argument slices, `GIT_TERMINAL_PROMPT=0`, `LC_ALL=C`, and `GIT_PAGER=cat`.
pub fn run_git_raw(args: &[&str], cwd: &Path) -> Result<Output, GitError> {
    let command_desc = format!("git {}", args.join(" "));
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_PAGER", "cat")
        .output()
        .map_err(|source| GitError::SpawnFailed {
            command: command_desc.clone(),
            source,
        })?;

    Ok(output)
}

/// Execute `git` and require exit code 0, returning raw stdout bytes.
pub fn run_git_checked(args: &[&str], cwd: &Path) -> Result<Vec<u8>, GitError> {
    let output = run_git_raw(args, cwd)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.contains("not a git repository") {
            return Err(GitError::NotAGitRepository(cwd.to_path_buf()));
        }
        return Err(GitError::CommandFailed {
            command: format!("git {}", args.join(" ")),
            status: output.status.code(),
            stderr,
        });
    }
    Ok(output.stdout)
}

/// Stream `git` stdout into bounded `DiffStorage` without buffering >threshold payloads in RAM.
pub fn run_git_to_diff_storage(
    args: &[&str],
    cwd: &Path,
    spool_threshold_bytes: usize,
) -> Result<DiffStorage, GitError> {
    let command_desc = format!("git {}", args.join(" "));
    let mut child = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_PAGER", "cat")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| GitError::SpawnFailed {
            command: command_desc.clone(),
            source,
        })?;

    let stdout = child.stdout.take().ok_or_else(|| GitError::CommandFailed {
        command: command_desc.clone(),
        status: None,
        stderr: "missing piped stdout from git".to_string(),
    })?;
    let stderr = child.stderr.take();

    // Drain stderr concurrently so large diagnostics can never deadlock stdout pipe reading.
    let (storage_res, stderr_buf) = std::thread::scope(|s| {
        let err_handle = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(err_pipe) = stderr {
                let _ = err_pipe.take(64 * 1024).read_to_end(&mut buf);
            }
            buf
        });
        let st = DiffStorage::from_reader(stdout, spool_threshold_bytes);
        let eb = err_handle.join().unwrap_or_default();
        (st, eb)
    });

    let status = child.wait().map_err(|source| GitError::SpawnFailed {
        command: command_desc.clone(),
        source,
    })?;

    let storage = storage_res.map_err(|e| GitError::CommandFailed {
        command: command_desc.clone(),
        status: status.code(),
        stderr: e.to_string(),
    })?;

    if !status.success() {
        let err_msg = String::from_utf8_lossy(&stderr_buf).trim().to_string();
        if err_msg.contains("not a git repository") {
            return Err(GitError::NotAGitRepository(cwd.to_path_buf()));
        }
        return Err(GitError::CommandFailed {
            command: command_desc,
            status: status.code(),
            stderr: err_msg,
        });
    }

    Ok(storage)
}
