//! Pure NUL-delimited Git plumbing output parsers.

use crate::git::GitError;
use crate::git::snapshot::{
    FileChange, FileMode, FileStatus, ObjectId, RepoPath, StagedFileManifest, StagedObjectType,
};
use std::collections::HashMap;

/// Parsed `--numstat -z` line statistics keyed by destination path bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumstatEntry {
    pub is_binary: bool,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

/// Parse `git diff --cached --numstat -z` raw bytes.
pub fn parse_numstat_z(raw: &[u8]) -> HashMap<Vec<u8>, NumstatEntry> {
    let mut map = HashMap::new();
    let tokens: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    let mut idx = 0;

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok.is_empty() {
            idx += 1;
            continue;
        }
        let mut parts = tok.splitn(3, |&b| b == b'\t');
        let (Some(add_b), Some(del_b), Some(path_b)) = (parts.next(), parts.next(), parts.next())
        else {
            idx += 1;
            continue;
        };

        let resolved_path = if path_b.is_empty() && idx + 2 < tokens.len() {
            // Rename/copy format in `-z`: `<adds>\t<dels>\t\0<old_path>\0<new_path>\0`
            idx += 2;
            tokens[idx].to_vec()
        } else {
            path_b.to_vec()
        };

        let is_binary = add_b == b"-" && del_b == b"-";
        let additions = if is_binary {
            None
        } else {
            std::str::from_utf8(add_b).ok().and_then(|s| s.parse().ok())
        };
        let deletions = if is_binary {
            None
        } else {
            std::str::from_utf8(del_b).ok().and_then(|s| s.parse().ok())
        };

        map.insert(
            resolved_path,
            NumstatEntry {
                is_binary,
                additions,
                deletions,
            },
        );
        idx += 1;
    }

    map
}

/// Parse `git diff --cached --raw -z` combined with `--numstat -z` into `StagedFileManifest`.
pub fn parse_staged_manifest(
    raw_z: &[u8],
    numstat_z: &[u8],
) -> Result<StagedFileManifest, GitError> {
    if raw_z.is_empty() {
        return Ok(StagedFileManifest::default());
    }

    let numstat_map = parse_numstat_z(numstat_z);
    let tokens: Vec<&[u8]> = raw_z.split(|&b| b == 0).collect();
    let mut entries = Vec::new();
    let mut total_additions = 0u64;
    let mut total_deletions = 0u64;
    let mut idx = 0;

    while idx < tokens.len() {
        let item = tokens[idx];
        if item.is_empty() || !item.starts_with(b":") {
            idx += 1;
            continue;
        }

        let header = std::str::from_utf8(&item[1..])
            .map_err(|e| GitError::ParseError(format!("non-UTF8 raw header metadata: {e}")))?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() < 5 {
            idx += 1;
            continue;
        }

        let old_mode = FileMode::from_octal_str(parts[0]);
        let new_mode = FileMode::from_octal_str(parts[1]);
        let old_oid = ObjectId::from_raw(parts[2]);
        let new_oid = ObjectId::from_raw(parts[3]);
        let status_byte = parts[4].as_bytes().first().copied().unwrap_or(b'?');
        let status = FileStatus::from_git_char(status_byte).ok_or_else(|| {
            GitError::ParseError(format!("unsupported git status code '{}'", parts[4]))
        })?;

        idx += 1;
        if idx >= tokens.len() {
            break;
        }

        let (old_path, path_bytes) = if matches!(status, FileStatus::Renamed | FileStatus::Copied) {
            let old_b = tokens[idx].to_vec();
            idx += 1;
            let new_b = if idx < tokens.len() {
                tokens[idx].to_vec()
            } else {
                old_b.clone()
            };
            (Some(RepoPath::from_bytes(old_b)), new_b)
        } else {
            (None, tokens[idx].to_vec())
        };

        let num = numstat_map.get(&path_bytes).copied();
        let is_binary = num.map(|n| n.is_binary).unwrap_or(false);
        let additions = num.and_then(|n| n.additions);
        let deletions = num.and_then(|n| n.deletions);

        if let Some(a) = additions {
            total_additions += a;
        }
        if let Some(d) = deletions {
            total_deletions += d;
        }

        let object_type = if new_mode.is_submodule() || old_mode.is_submodule() {
            StagedObjectType::Submodule
        } else if new_mode.is_symlink() || old_mode.is_symlink() {
            StagedObjectType::Symlink
        } else if is_binary {
            StagedObjectType::BinaryFile
        } else {
            StagedObjectType::RegularFile
        };

        entries.push(FileChange {
            path: RepoPath::from_bytes(path_bytes),
            old_path,
            status,
            old_mode,
            new_mode,
            old_oid,
            new_oid,
            object_type,
            additions,
            deletions,
        });

        idx += 1;
    }

    Ok(StagedFileManifest {
        entries,
        total_additions,
        total_deletions,
    })
}

/// Check whether `git ls-files --stage -z` contains any unmerged conflict stages (stage != 0).
pub fn has_unmerged_index_entries(ls_files_stage_z: &[u8]) -> bool {
    for record in ls_files_stage_z.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        if let Some(tab_pos) = record.iter().position(|&b| b == b'\t') {
            let meta = &record[..tab_pos];
            if let Ok(meta_str) = std::str::from_utf8(meta)
                && let Some(stage) = meta_str.split_whitespace().nth(2)
                && stage != "0"
            {
                return true;
            }
        }
    }
    false
}
