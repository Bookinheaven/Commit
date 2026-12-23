//! Typed representation of a staged Git repository snapshot.

use crate::diff::DiffStorage;
use std::fmt;
use std::path::PathBuf;

/// Raw repository-relative path bytes preserved without lossy UTF-8 conversion.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoPath(Vec<u8>);

impl RepoPath {
    /// Construct a `RepoPath` from raw Git path bytes.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Return the underlying raw bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Lossy UTF-8 view suitable only for human-readable terminal display.
    pub fn display_lossy(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }

    /// Convert to a `PathBuf` on Unix without losing non-UTF-8 bytes.
    #[cfg(unix)]
    pub fn to_path_buf(&self) -> PathBuf {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(&self.0))
    }

    /// Convert to a `PathBuf` on non-Unix platforms (lossy fallback if invalid UTF-8).
    #[cfg(not(unix))]
    pub fn to_path_buf(&self) -> PathBuf {
        PathBuf::from(self.display_lossy())
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_lossy())
    }
}

/// Git object ID (40-char SHA-1 or 64-char SHA-256 hex string).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjectId(String);

impl ObjectId {
    /// Construct an `ObjectId` if it is a non-zero Git object hex string.
    pub fn from_raw(hex: &str) -> Option<Self> {
        let trimmed = hex.trim();
        if trimmed.is_empty() || trimmed.bytes().all(|b| b == b'0') {
            None
        } else {
            Some(Self(trimmed.to_string()))
        }
    }

    /// Return the hex object ID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Git file mode parsed from raw index/diff metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    Absent,
    Regular,
    Executable,
    Symlink,
    Submodule,
    Other(u32),
}

impl FileMode {
    /// Parse an octal Git mode string such as `100644`, `120000`, or `160000`.
    pub fn from_octal_str(s: &str) -> Self {
        match s.trim() {
            "000000" | "0" => Self::Absent,
            "100644" => Self::Regular,
            "100755" => Self::Executable,
            "120000" => Self::Symlink,
            "160000" => Self::Submodule,
            other => u32::from_str_radix(other, 8)
                .map(Self::Other)
                .unwrap_or(Self::Absent),
        }
    }

    pub fn is_symlink(self) -> bool {
        matches!(self, Self::Symlink)
    }

    pub fn is_submodule(self) -> bool {
        matches!(self, Self::Submodule)
    }
}

/// Git change status for a staged entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
}

impl FileStatus {
    pub fn from_git_char(ch: u8) -> Option<Self> {
        match ch {
            b'A' => Some(Self::Added),
            b'M' => Some(Self::Modified),
            b'D' => Some(Self::Deleted),
            b'R' => Some(Self::Renamed),
            b'C' => Some(Self::Copied),
            b'T' => Some(Self::TypeChanged),
            b'U' => Some(Self::Unmerged),
            _ => None,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
            Self::TypeChanged => "T",
            Self::Unmerged => "U",
        }
    }
}

/// Classification of the staged object type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedObjectType {
    RegularFile,
    BinaryFile,
    Symlink,
    Submodule,
}

/// State of repository `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadState {
    Normal { oid: ObjectId, branch_ref: String },
    Detached { oid: ObjectId },
    Unborn { branch_ref: String },
}

/// Single staged file entry in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub status: FileStatus,
    pub old_mode: FileMode,
    pub new_mode: FileMode,
    pub old_oid: Option<ObjectId>,
    pub new_oid: Option<ObjectId>,
    pub object_type: StagedObjectType,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
}

/// Complete inventory of staged changes independent of context selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StagedFileManifest {
    pub entries: Vec<FileChange>,
    pub total_additions: u64,
    pub total_deletions: u64,
}

/// Deterministic BLAKE3 fingerprint of staged index + HEAD + symbolic ref.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapshotFingerprint(String);

impl SnapshotFingerprint {
    pub fn new(hex: String) -> Self {
        Self(hex)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SnapshotFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Immutable snapshot of staged repository state.
#[derive(Debug, PartialEq, Eq)]
pub struct RepositorySnapshot {
    pub repo_root: PathBuf,
    pub git_dir: PathBuf,
    pub head_state: HeadState,
    pub manifest: StagedFileManifest,
    pub staged_diff: DiffStorage,
    pub fingerprint: SnapshotFingerprint,
}
