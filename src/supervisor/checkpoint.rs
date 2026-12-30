//! Atomic, schema-versioned local JSON checkpoints with BLAKE3 corruption detection.
//!
//! NOTE: Unkeyed BLAKE3 detects accidental file corruption or truncated writes.
//! It does NOT provide encryption or tamper authenticity against an actor who can
//! modify both the checkpoint and its checksum. Access control relies on Unix
//! `0600` owner-only file permissions.
//!
//! Raw staged diffs, full source blobs, rendered prompts, and exact repository
//! paths are NOT persisted in checkpoints.

use crate::policy::ResourceProfile;
use crate::routing::TaskPurpose;
use crate::supervisor::lifecycle::{StageOutput, StageState, SupervisorError};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Current checkpoint schema version.
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Persistent lifecycle status of a checkpoint record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CheckpointStatus {
    Active,
    Paused,
    Interrupted,
    Completed,
    Cancelled,
    Invalidated,
}

/// Minimal stage plan metadata persisted in a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointStagePlan {
    pub stage_id: usize,
    pub purpose: TaskPurpose,
    pub role_name: String,
    pub model_id: String,
    pub depends_on_stages: Vec<usize>,
}

/// Optional cumulative execution metadata stored in v1 checkpoints (backward-compatible).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointExecutionMetadata {
    #[serde(default)]
    pub cumulative_input_tokens: u64,
    #[serde(default)]
    pub cumulative_output_tokens: u64,
    #[serde(default)]
    pub cumulative_requests_executed: usize,
    #[serde(default)]
    pub cumulative_elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_label: Option<String>,
    #[serde(default)]
    pub batch_count: usize,
    #[serde(default)]
    pub completed_batches: usize,
    #[serde(default)]
    pub planned_partitions: usize,
    #[serde(default)]
    pub analyzed_partitions: usize,
    #[serde(default)]
    pub failed_partitions: usize,
    #[serde(default)]
    pub is_temporary_pause: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption_reason: Option<String>,
    /// Workload mode active when this checkpoint was persisted (`standard` / `extended` / `custom`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_mode: Option<String>,
    /// Explicit approved workload envelope bound to this checkpoint (survives restart/resume).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_envelope: Option<crate::policy::WorkloadEnvelope>,
    /// BLAKE3 fingerprint of the exact unit/partition plan (invalidates stale plans safely).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_plan_fingerprint: Option<String>,
    /// Persisted bounded group-synthesis slot bullets (`slot_index -> bullet_text`) for resume.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub completed_synthesis_slots: std::collections::BTreeMap<usize, String>,
    /// Persisted Stage-A slot-ID-keyed bullets (`slot_id -> bullet_text`) for strict resume.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub completed_synthesis_by_slot_id: std::collections::BTreeMap<String, String>,
    /// Persisted Stage-B final synthesis header JSON so resuming corrections never replays Stage B.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_stage_b_header: Option<String>,
    /// Persisted validated slot corrections (`slot_id -> corrected_bullet`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub completed_corrected_slots: std::collections::BTreeMap<String, String>,
    /// Stable slot IDs whose bounded correction chunk has already finished (prevents replay).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub attempted_correction_slot_ids: std::collections::BTreeSet<String>,
}

/// Minimal recoverable checkpoint payload (no raw diffs, prompts, or repo path).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub schema_version: u32,
    pub operation_id: String,
    /// BLAKE3 fingerprint of the repository identity (avoids storing exact personal paths).
    pub repo_identity_fingerprint: String,
    pub snapshot_fingerprint: String,
    pub resource_profile: ResourceProfile,
    pub route_stages: Vec<CheckpointStagePlan>,
    pub stage_states: Vec<(usize, StageState)>,
    pub completed_stages: Vec<StageOutput>,
    pub pending_stage_id: Option<usize>,
    pub interrupted_stage_id: Option<usize>,
    pub policy_notes: Vec<String>,
    pub created_at_epoch_ms: u64,
    pub updated_at_epoch_ms: u64,
    pub status: CheckpointStatus,
    /// Backward-compatible execution metadata (defaults cleanly when loading legacy v1 files).
    #[serde(default)]
    pub execution_metadata: CheckpointExecutionMetadata,
}

impl CheckpointRecord {
    pub fn is_expired(&self, now: SystemTime, ttl: Duration) -> bool {
        let now_ms = system_time_to_epoch_ms(now);
        let ttl_ms = ttl.as_millis().min(u128::from(u64::MAX)) as u64;
        now_ms.saturating_sub(self.updated_at_epoch_ms) > ttl_ms
    }

    pub fn is_resumable(&self) -> bool {
        matches!(
            self.status,
            CheckpointStatus::Paused | CheckpointStatus::Interrupted
        )
    }
}

/// Integrity envelope wrapping canonical JSON payload bytes with a BLAKE3 checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CheckpointEnvelope {
    schema_version: u32,
    payload_blake3: String,
    payload_json: String,
}

/// Summary of a recoverable checkpoint plus diagnostics for skipped files.
#[derive(Debug, Clone)]
pub struct CheckpointScanResult {
    pub recoverable: Vec<CheckpointRecord>,
    pub skipped_diagnostics: Vec<String>,
}

/// Explicit classification for a checkpoint discovered during recovery inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointInspectionIssue {
    RepositoryMismatch,
    SnapshotInvalidated,
    Expired,
    NotResumable(CheckpointStatus),
    UnsupportedSchema { found: u32, expected: u32 },
    Corrupt(String),
}

impl CheckpointInspectionIssue {
    pub fn label(&self) -> &'static str {
        match self {
            Self::RepositoryMismatch => "RepositoryMismatch",
            Self::SnapshotInvalidated => "SnapshotInvalidated",
            Self::Expired => "Expired",
            Self::NotResumable(_) => "NotResumable",
            Self::UnsupportedSchema { .. } => "UnsupportedSchema",
            Self::Corrupt(_) => "Corrupt",
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::RepositoryMismatch => "checkpoint belongs to a different repository".to_string(),
            Self::SnapshotInvalidated => {
                "staged snapshot has changed since checkpoint was saved".to_string()
            }
            Self::Expired => "checkpoint has expired past retention TTL".to_string(),
            Self::NotResumable(status) => {
                format!("checkpoint status {status:?} is not resumable")
            }
            Self::UnsupportedSchema { found, expected } => {
                format!("unsupported checkpoint schema v{found} (expected v{expected})")
            }
            Self::Corrupt(msg) => format!("corrupt checkpoint: {msg}"),
        }
    }
}

/// Non-sensitive inspection entry describing one checkpoint file in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInspection {
    pub operation_id: String,
    pub record: Option<CheckpointRecord>,
    pub issue: Option<CheckpointInspectionIssue>,
}

impl CheckpointInspection {
    pub fn is_eligible(&self) -> bool {
        self.record.is_some() && self.issue.is_none()
    }
}

/// Store strictly scoped to a single checkpoint directory.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    base_dir: PathBuf,
}

impl CheckpointStore {
    /// Construct a store rooted at `base_dir` (created on demand on save).
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Return the validated checkpoint file path inside `base_dir` for `operation_id`.
    pub fn path_for(&self, operation_id: &str) -> Result<PathBuf, SupervisorError> {
        validate_operation_id(operation_id)?;
        let file_name = format!("checkpoint-{operation_id}.json");
        let path = self.base_dir.join(file_name);
        if path.parent() != Some(self.base_dir.as_path()) {
            return Err(SupervisorError::InvalidOperationId(
                operation_id.to_string(),
            ));
        }
        Ok(path)
    }

    /// Atomically write and fsync `record` with restrictive Unix `0600` permissions.
    ///
    /// Never overwrites an existing valid checkpoint until the temporary sibling
    /// file has been completely written, flushed, and synchronized.
    pub fn save(&self, record: &CheckpointRecord) -> Result<PathBuf, SupervisorError> {
        if record.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(SupervisorError::UnsupportedSchemaVersion {
                found: record.schema_version,
                expected: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        let target_path = self.path_for(&record.operation_id)?;
        fs::create_dir_all(&self.base_dir).map_err(|e| {
            SupervisorError::Checkpoint(format!("failed to create checkpoint dir: {e}"))
        })?;

        let payload_json = serde_json::to_string(record)
            .map_err(|e| SupervisorError::Checkpoint(format!("failed to serialize record: {e}")))?;
        let payload_blake3 = blake3::hash(payload_json.as_bytes()).to_hex().to_string();
        let envelope = CheckpointEnvelope {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            payload_blake3,
            payload_json,
        };
        let encoded = serde_json::to_vec_pretty(&envelope).map_err(|e| {
            SupervisorError::Checkpoint(format!("failed to serialize envelope: {e}"))
        })?;

        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp-{}-{}-{seq}", record.operation_id, std::process::id());
        let tmp_path = self.base_dir.join(tmp_name);

        let write_result = write_atomic_temp_file(&tmp_path, &encoded);
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, &target_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(SupervisorError::Checkpoint(format!(
                "failed to atomically rename checkpoint: {err}"
            )));
        }

        #[cfg(unix)]
        if let Ok(dir_file) = std::fs::File::open(&self.base_dir) {
            let _ = dir_file.sync_all();
        }

        Ok(target_path)
    }

    /// Load, schema-check, and BLAKE3-verify one checkpoint by `operation_id`.
    pub fn load(&self, operation_id: &str) -> Result<CheckpointRecord, SupervisorError> {
        let path = self.path_for(operation_id)?;
        self.load_path(&path)
    }

    fn load_path(&self, path: &Path) -> Result<CheckpointRecord, SupervisorError> {
        if path.parent() != Some(self.base_dir.as_path()) {
            return Err(SupervisorError::Checkpoint(
                "refusing to read checkpoint outside configured store directory".to_string(),
            ));
        }

        let raw = fs::read(path)
            .map_err(|e| SupervisorError::Checkpoint(format!("failed to read checkpoint: {e}")))?;
        let envelope: CheckpointEnvelope = serde_json::from_slice(&raw).map_err(|e| {
            SupervisorError::Checkpoint(format!("corrupt checkpoint envelope: {e}"))
        })?;

        if envelope.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(SupervisorError::UnsupportedSchemaVersion {
                found: envelope.schema_version,
                expected: CHECKPOINT_SCHEMA_VERSION,
            });
        }

        let actual_hash = blake3::hash(envelope.payload_json.as_bytes())
            .to_hex()
            .to_string();
        if actual_hash != envelope.payload_blake3 {
            return Err(SupervisorError::CheckpointChecksumMismatch {
                operation_id: path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
                    .to_string(),
            });
        }

        let record: CheckpointRecord = serde_json::from_str(&envelope.payload_json)
            .map_err(|e| SupervisorError::Checkpoint(format!("corrupt checkpoint payload: {e}")))?;
        if record.schema_version != CHECKPOINT_SCHEMA_VERSION {
            return Err(SupervisorError::UnsupportedSchemaVersion {
                found: record.schema_version,
                expected: CHECKPOINT_SCHEMA_VERSION,
            });
        }
        validate_operation_id(&record.operation_id)?;
        Ok(record)
    }

    /// Delete one checkpoint file inside `base_dir` (idempotent if absent).
    pub fn delete(&self, operation_id: &str) -> Result<(), SupervisorError> {
        let path = self.path_for(operation_id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SupervisorError::Checkpoint(format!(
                "failed to remove checkpoint: {e}"
            ))),
        }
    }

    /// Remove expired Commit-owned checkpoint files and stale `.tmp-*` artifacts.
    ///
    /// Never deletes unrelated files inside `base_dir`.
    pub fn cleanup_expired(
        &self,
        now: SystemTime,
        ttl: Duration,
    ) -> Result<usize, SupervisorError> {
        if !self.base_dir.exists() {
            return Ok(0);
        }
        let entries = fs::read_dir(&self.base_dir).map_err(|e| {
            SupervisorError::Checkpoint(format!("failed to list checkpoint dir: {e}"))
        })?;

        let mut removed = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };

            if name.starts_with(".tmp-") {
                if let Ok(meta) = entry.metadata()
                    && let Ok(modified) = meta.modified()
                    && now
                        .duration_since(modified)
                        .map(|d| d > ttl)
                        .unwrap_or(false)
                    && fs::remove_file(&path).is_ok()
                {
                    removed += 1;
                }
                continue;
            }

            if name.starts_with("checkpoint-") && name.ends_with(".json") {
                match self.load_path(&path) {
                    Ok(rec) => {
                        if rec.is_expired(now, ttl) && fs::remove_file(&path).is_ok() {
                            removed += 1;
                        }
                    }
                    Err(_) => {
                        // Leave corrupt checkpoints untouched unless explicitly deleted, or check mtime?
                        // Preserve unrelated/corrupt files from silent data loss during TTL sweeps.
                    }
                }
            }
        }
        Ok(removed)
    }

    /// Recover eligible (Paused/Interrupted, non-expired, matching repo) checkpoints.
    pub fn discover_recoverable(
        &self,
        repo_identity_fingerprint: &str,
        now: SystemTime,
        ttl: Duration,
    ) -> CheckpointScanResult {
        let mut recoverable = Vec::new();
        let mut skipped_diagnostics = Vec::new();

        let Ok(entries) = fs::read_dir(&self.base_dir) else {
            return CheckpointScanResult {
                recoverable,
                skipped_diagnostics,
            };
        };

        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.starts_with("checkpoint-") && s.ends_with(".json"))
            })
            .collect();
        paths.sort();

        for path in paths {
            match self.load_path(&path) {
                Ok(rec) => {
                    if rec.repo_identity_fingerprint != repo_identity_fingerprint {
                        skipped_diagnostics
                            .push("skipped checkpoint for different repository".to_string());
                        continue;
                    }
                    if rec.is_expired(now, ttl) {
                        skipped_diagnostics
                            .push(format!("skipped expired checkpoint '{}'", rec.operation_id));
                        continue;
                    }
                    if !rec.is_resumable() {
                        skipped_diagnostics.push(format!(
                            "skipped non-resumable checkpoint '{}' ({:?})",
                            rec.operation_id, rec.status
                        ));
                        continue;
                    }
                    recoverable.push(rec);
                }
                Err(err) => {
                    skipped_diagnostics.push(format!("skipped unreadable checkpoint: {err}"));
                }
            }
        }

        CheckpointScanResult {
            recoverable,
            skipped_diagnostics,
        }
    }

    /// Inspect all Commit-owned checkpoint files without discarding or mutating them.
    ///
    /// Reuses `load_path` for schema and BLAKE3 integrity verification so recovery
    /// callers never duplicate checkpoint parsing logic.
    pub fn inspect_all(
        &self,
        repo_identity_fingerprint: &str,
        current_snapshot_fingerprint: Option<&str>,
        now: SystemTime,
        ttl: Duration,
    ) -> Vec<CheckpointInspection> {
        let mut results = Vec::new();
        let Ok(entries) = fs::read_dir(&self.base_dir) else {
            return results;
        };

        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.starts_with("checkpoint-") && s.ends_with(".json"))
            })
            .collect();
        paths.sort();

        for path in paths {
            let file_op_id = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("checkpoint-"))
                .and_then(|n| n.strip_suffix(".json"))
                .unwrap_or("unknown")
                .to_string();

            match self.load_path(&path) {
                Ok(rec) => {
                    let issue = if rec.repo_identity_fingerprint != repo_identity_fingerprint {
                        Some(CheckpointInspectionIssue::RepositoryMismatch)
                    } else if rec.is_expired(now, ttl) {
                        Some(CheckpointInspectionIssue::Expired)
                    } else if !rec.is_resumable() {
                        Some(CheckpointInspectionIssue::NotResumable(rec.status))
                    } else if let Some(cur_fp) = current_snapshot_fingerprint
                        && rec.snapshot_fingerprint != cur_fp
                    {
                        Some(CheckpointInspectionIssue::SnapshotInvalidated)
                    } else {
                        None
                    };
                    results.push(CheckpointInspection {
                        operation_id: rec.operation_id.clone(),
                        record: Some(rec),
                        issue,
                    });
                }
                Err(SupervisorError::UnsupportedSchemaVersion { found, expected }) => {
                    results.push(CheckpointInspection {
                        operation_id: file_op_id,
                        record: None,
                        issue: Some(CheckpointInspectionIssue::UnsupportedSchema {
                            found,
                            expected,
                        }),
                    });
                }
                Err(err) => {
                    results.push(CheckpointInspection {
                        operation_id: file_op_id,
                        record: None,
                        issue: Some(CheckpointInspectionIssue::Corrupt(err.to_string())),
                    });
                }
            }
        }

        // Most recently updated records first; unreadable entries follow deterministically.
        results.sort_by(|a, b| {
            let ta = a.record.as_ref().map(|r| r.updated_at_epoch_ms);
            let tb = b.record.as_ref().map(|r| r.updated_at_epoch_ms);
            tb.cmp(&ta)
                .then_with(|| a.operation_id.cmp(&b.operation_id))
        });

        results
    }
}

/// Compute a privacy-preserving BLAKE3 identity fingerprint for `repo_root`.
pub fn compute_repo_identity_fingerprint(repo_root: &Path) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        blake3::hash(repo_root.as_os_str().as_bytes())
            .to_hex()
            .to_string()
    }
    #[cfg(not(unix))]
    {
        let owned = repo_root.to_string_lossy().into_owned();
        blake3::hash(owned.as_bytes()).to_hex().to_string()
    }
}

/// Validate `operation_id` strictly to prevent directory traversal.
pub fn validate_operation_id(op_id: &str) -> Result<(), SupervisorError> {
    if op_id.is_empty()
        || op_id.len() > 64
        || !op_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(SupervisorError::InvalidOperationId(op_id.to_string()));
    }
    Ok(())
}

pub fn system_time_to_epoch_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn write_atomic_temp_file(tmp_path: &Path, data: &[u8]) -> Result<(), SupervisorError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp_path).map_err(|e| {
        SupervisorError::Checkpoint(format!("failed to create temp checkpoint file: {e}"))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(tmp_path, perms).map_err(|e| {
            SupervisorError::Checkpoint(format!("failed to enforce 0600 permissions: {e}"))
        })?;
    }

    file.write_all(data)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .map_err(|e| SupervisorError::Checkpoint(format!("failed to write/sync checkpoint: {e}")))
}
