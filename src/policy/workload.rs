//! Typed workload policies separating total operation budgets from generation profiles
//! and strict per-request safety ceilings.
//!
//! - **Generation profile** (`ResourceProfile`: Simple/Balanced/Quality): how deeply Commit
//!   analyzes each request (per-request input/output allowance, context richness, effort).
//! - **Workload policy** (`WorkloadMode`: Standard/Extended/Custom): how much total work
//!   one sequential, resumable operation is permitted to perform across all batches.
//! - **Per-request safety** (`HardSafetyLimits`, model context window, thermal/RAM/VRAM):
//!   always enforced strictly regardless of workload mode.

use crate::policy::model::{ResourcePressureLevel, ResourceProfile};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

/// Execution mode governing optional cumulative operation budgets independently of `ResourceProfile`.
///
/// NOTE: Default `Standard` mode executes adaptively with **no arbitrary default cumulative
/// token, unit, or batch cutoff** — per-request context limits and live thermal/RAM/VRAM
/// protections govern safety instead. `Extended` and `Custom` are retained for explicit,
/// user-configured finite session budgets and backward-compatible checkpoint recovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadMode {
    /// Default adaptive execution over the entire finite snapshot (no arbitrary cumulative cutoff).
    #[default]
    Standard,
    /// Explicit finite cumulative budget preset (legacy/opt-in session budget).
    Extended,
    /// Explicit user-supplied finite cumulative budget strictly enforced when configured.
    Custom,
}

impl WorkloadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Extended => "extended",
            Self::Custom => "custom",
        }
    }

    pub fn requires_explicit_approval(self) -> bool {
        matches!(self, Self::Extended | Self::Custom)
    }

    /// Returns `true` only when the user explicitly opted into a finite cumulative budget
    /// (`Extended` or `Custom`). Default `Standard` runs impose no arbitrary cumulative cutoff.
    pub fn enforces_cumulative_limits(self) -> bool {
        matches!(self, Self::Extended | Self::Custom)
    }
}

/// Optional user-configured cumulative operational budgets.
///
/// All fields default to `None` (no hidden default cumulative cutoff). When explicitly set,
/// execution monitors actual consumption and pauses cleanly with checkpoint retained when reached.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationalBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<usize>,
}

impl OperationalBudget {
    pub fn has_any_limit(&self) -> bool {
        self.max_input_tokens.is_some()
            || self.max_output_tokens.is_some()
            || self.max_duration_secs.is_some()
            || self.max_requests.is_some()
    }
}

/// Absolute non-bypassable application ceilings for ANY workload policy (no unlimited mode).
///
/// NOTE: These bound **cumulative** work across many sequential requests. Individual model
/// requests remain strictly bounded by `HardSafetyLimits` and the model's context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadSafetyCeilings {
    pub max_cumulative_input_tokens: u64,
    pub max_cumulative_output_tokens: u64,
    pub max_operation_duration_secs: u64,
    pub max_analysis_units: usize,
    pub max_batches: usize,
    pub max_requests_per_operation: usize,
    pub max_concurrency: usize,
}

impl Default for WorkloadSafetyCeilings {
    fn default() -> Self {
        Self {
            max_cumulative_input_tokens: 2_097_152, // 2M tokens across sequential requests
            max_cumulative_output_tokens: 131_072,  // 128K output tokens across sequential requests
            max_operation_duration_secs: 7_200,     // 2 hours max wall/cumulative deadline
            max_analysis_units: 512,
            max_batches: 128,
            max_requests_per_operation: 600,
            max_concurrency: 1, // Strictly sequential until concurrency is measured safe
        }
    }
}

/// Default finite limits for [`WorkloadMode::Extended`] (overrideable via config within ceilings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtendedWorkloadDefaults {
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_duration_secs: u64,
    pub max_analysis_units: usize,
    pub max_batches: usize,
}

impl Default for ExtendedWorkloadDefaults {
    fn default() -> Self {
        Self {
            max_input_tokens: 524_288,
            max_output_tokens: 32_768,
            max_duration_secs: 3_600,
            max_analysis_units: 256,
            max_batches: 64,
        }
    }
}

/// Optional partial overrides for `[workload.extended]` or `[workload.custom]` configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomWorkloadLimits {
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_duration_seconds: Option<u64>,
    pub max_analysis_units: Option<usize>,
    pub max_batches: Option<usize>,
    pub max_requests: Option<usize>,
}

/// Typed validation errors for workload policy configuration and approval checks.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorkloadPolicyError {
    #[error("invalid workload limit '{field}': value must be greater than zero")]
    ZeroLimit { field: &'static str },

    #[error("workload limit '{field}' ({requested}) exceeds absolute safety ceiling ({ceiling})")]
    ExceedsSafetyCeiling {
        field: &'static str,
        requested: u64,
        ceiling: u64,
    },

    #[error(
        "custom workload mode requires explicit finite limits (`max_input_tokens`, `max_output_tokens`, `max_duration_seconds`, `max_analysis_units`, `max_batches`)"
    )]
    MissingCustomLimits,

    #[error("workload mode {mode:?} is not valid with requested configuration: {reason}")]
    InvalidCombination { mode: WorkloadMode, reason: String },

    #[error("explicit workload approval required for {mode:?} mode: {reason}")]
    ApprovalRequired { mode: WorkloadMode, reason: String },
}

/// Fully validated, finite cumulative workload limits paired with a `ResourceProfile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWorkloadLimits {
    pub mode: WorkloadMode,
    pub profile: ResourceProfile,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_duration_secs: u64,
    pub max_analysis_units: usize,
    pub max_batches: usize,
    pub max_requests: usize,
}

impl ResolvedWorkloadLimits {
    /// Default `Standard` cumulative limits matching the established profile ceilings exactly.
    pub fn standard_for_profile(profile: ResourceProfile) -> Self {
        match profile {
            ResourceProfile::Simple => Self {
                mode: WorkloadMode::Standard,
                profile,
                max_input_tokens: 24_576,
                max_output_tokens: 2_304,
                max_duration_secs: 180,
                max_analysis_units: 12,
                max_batches: 2,
                max_requests: 13,
            },
            ResourceProfile::Balanced => Self {
                mode: WorkloadMode::Standard,
                profile,
                max_input_tokens: 65_536,
                max_output_tokens: 5_120,
                max_duration_secs: 300,
                max_analysis_units: 96,
                max_batches: 8,
                max_requests: 97,
            },
            ResourceProfile::Quality => Self {
                mode: WorkloadMode::Standard,
                profile,
                max_input_tokens: 131_072,
                max_output_tokens: 10_240,
                max_duration_secs: 600,
                max_analysis_units: 320,
                max_batches: 16,
                max_requests: 321,
            },
        }
    }

    pub fn max_duration(&self) -> Duration {
        Duration::from_secs(self.max_duration_secs)
    }

    /// Build a snapshot-bound [`WorkloadEnvelope`] for explicit approval and checkpoint persistence.
    pub fn to_envelope(&self, model_id: &str, snapshot_fingerprint: &str) -> WorkloadEnvelope {
        WorkloadEnvelope {
            mode: self.mode,
            profile: self.profile,
            model_id: model_id.to_string(),
            snapshot_fingerprint: snapshot_fingerprint.to_string(),
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            max_duration_secs: self.max_duration_secs,
            max_analysis_units: self.max_analysis_units,
            max_batches: self.max_batches,
            max_requests: self.max_requests,
        }
    }
}

/// Resolve and validate a finite workload policy against absolute safety ceilings.
pub fn resolve_workload_limits(
    mode: WorkloadMode,
    profile: ResourceProfile,
    overrides: Option<&CustomWorkloadLimits>,
    ceilings: &WorkloadSafetyCeilings,
) -> Result<ResolvedWorkloadLimits, WorkloadPolicyError> {
    let resolved = match mode {
        WorkloadMode::Standard => {
            let mut base = ResolvedWorkloadLimits::standard_for_profile(profile);
            if let Some(ov) = overrides {
                if let Some(v) = ov.max_input_tokens {
                    base.max_input_tokens = base.max_input_tokens.min(v);
                }
                if let Some(v) = ov.max_output_tokens {
                    base.max_output_tokens = base.max_output_tokens.min(v);
                }
                if let Some(v) = ov.max_duration_seconds {
                    base.max_duration_secs = base.max_duration_secs.min(v);
                }
                if let Some(v) = ov.max_analysis_units {
                    base.max_analysis_units = base.max_analysis_units.min(v);
                }
                if let Some(v) = ov.max_batches {
                    base.max_batches = base.max_batches.min(v);
                }
                if let Some(v) = ov.max_requests {
                    base.max_requests = base.max_requests.min(v);
                }
            }
            base
        }
        WorkloadMode::Extended => {
            let def = ExtendedWorkloadDefaults::default();
            let std_base = ResolvedWorkloadLimits::standard_for_profile(profile);
            let max_in = overrides
                .and_then(|o| o.max_input_tokens)
                .unwrap_or(def.max_input_tokens)
                .max(std_base.max_input_tokens);
            let max_out = overrides
                .and_then(|o| o.max_output_tokens)
                .unwrap_or(def.max_output_tokens)
                .max(std_base.max_output_tokens);
            let max_dur = overrides
                .and_then(|o| o.max_duration_seconds)
                .unwrap_or(def.max_duration_secs)
                .max(std_base.max_duration_secs);
            let max_units = overrides
                .and_then(|o| o.max_analysis_units)
                .unwrap_or(def.max_analysis_units)
                .max(std_base.max_analysis_units);
            let max_batches = overrides
                .and_then(|o| o.max_batches)
                .unwrap_or(def.max_batches)
                .max(std_base.max_batches);
            let default_reqs = max_units
                .saturating_add(32)
                .min(ceilings.max_requests_per_operation);
            let max_requests = overrides
                .and_then(|o| o.max_requests)
                .unwrap_or(default_reqs)
                .max(std_base.max_requests);
            ResolvedWorkloadLimits {
                mode: WorkloadMode::Extended,
                profile,
                max_input_tokens: max_in,
                max_output_tokens: max_out,
                max_duration_secs: max_dur,
                max_analysis_units: max_units,
                max_batches,
                max_requests,
            }
        }
        WorkloadMode::Custom => {
            let ov = overrides.ok_or(WorkloadPolicyError::MissingCustomLimits)?;
            let def = ExtendedWorkloadDefaults::default();
            let max_in = ov.max_input_tokens.unwrap_or(def.max_input_tokens);
            let max_out = ov.max_output_tokens.unwrap_or(def.max_output_tokens);
            let max_dur = ov.max_duration_seconds.unwrap_or(def.max_duration_secs);
            let max_units = ov.max_analysis_units.unwrap_or(def.max_analysis_units);
            let max_batches = ov.max_batches.unwrap_or(def.max_batches);
            let default_reqs = max_units
                .saturating_add(32)
                .min(ceilings.max_requests_per_operation);
            let max_requests = ov.max_requests.unwrap_or(default_reqs);
            ResolvedWorkloadLimits {
                mode: WorkloadMode::Custom,
                profile,
                max_input_tokens: max_in,
                max_output_tokens: max_out,
                max_duration_secs: max_dur,
                max_analysis_units: max_units,
                max_batches,
                max_requests,
            }
        }
    };

    validate_resolved_workload(&resolved, ceilings)?;
    Ok(resolved)
}

/// Validate a resolved workload strictly against non-zero and hard safety ceilings.
pub fn validate_resolved_workload(
    w: &ResolvedWorkloadLimits,
    ceilings: &WorkloadSafetyCeilings,
) -> Result<(), WorkloadPolicyError> {
    let check = |field: &'static str, val: u64, ceil: u64| {
        if val == 0 {
            return Err(WorkloadPolicyError::ZeroLimit { field });
        }
        if val > ceil {
            return Err(WorkloadPolicyError::ExceedsSafetyCeiling {
                field,
                requested: val,
                ceiling: ceil,
            });
        }
        Ok(())
    };
    check(
        "max_input_tokens",
        w.max_input_tokens,
        ceilings.max_cumulative_input_tokens,
    )?;
    check(
        "max_output_tokens",
        w.max_output_tokens,
        ceilings.max_cumulative_output_tokens,
    )?;
    check(
        "max_duration_seconds",
        w.max_duration_secs,
        ceilings.max_operation_duration_secs,
    )?;
    check(
        "max_analysis_units",
        w.max_analysis_units as u64,
        ceilings.max_analysis_units as u64,
    )?;
    check(
        "max_batches",
        w.max_batches as u64,
        ceilings.max_batches as u64,
    )?;
    check(
        "max_requests",
        w.max_requests as u64,
        ceilings.max_requests_per_operation as u64,
    )?;
    if w.max_requests <= w.max_analysis_units && w.mode != WorkloadMode::Standard {
        return Err(WorkloadPolicyError::InvalidCombination {
            mode: w.mode,
            reason: format!(
                "max_requests ({}) must exceed max_analysis_units ({}) to reserve synthesis",
                w.max_requests, w.max_analysis_units
            ),
        });
    }
    Ok(())
}

/// Explicit finite workload envelope bound to a single model and staged snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadEnvelope {
    pub mode: WorkloadMode,
    pub profile: ResourceProfile,
    pub model_id: String,
    pub snapshot_fingerprint: String,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_duration_secs: u64,
    pub max_analysis_units: usize,
    pub max_batches: usize,
    pub max_requests: usize,
}

impl WorkloadEnvelope {
    /// Return `Ok(())` only if `self` matches `expected` identity and covers every ceiling
    /// without silently expanding beyond what the user explicitly approved.
    pub fn verify_covers(&self, requested: &WorkloadEnvelope) -> Result<(), WorkloadPolicyError> {
        if self.mode != requested.mode {
            return Err(WorkloadPolicyError::ApprovalRequired {
                mode: requested.mode,
                reason: format!(
                    "approved mode {:?} does not match requested mode {:?}",
                    self.mode, requested.mode
                ),
            });
        }
        if self.profile != requested.profile {
            return Err(WorkloadPolicyError::ApprovalRequired {
                mode: requested.mode,
                reason: format!(
                    "approved profile {:?} does not match requested profile {:?}",
                    self.profile, requested.profile
                ),
            });
        }
        if self.model_id != requested.model_id {
            return Err(WorkloadPolicyError::ApprovalRequired {
                mode: requested.mode,
                reason: format!(
                    "approved model '{}' does not match requested model '{}'",
                    self.model_id, requested.model_id
                ),
            });
        }
        if self.snapshot_fingerprint != requested.snapshot_fingerprint {
            return Err(WorkloadPolicyError::ApprovalRequired {
                mode: requested.mode,
                reason: "approved snapshot fingerprint does not match current staged snapshot"
                    .to_string(),
            });
        }
        let check_cap = |field: &str, approved: u64, req: u64| {
            if req > approved {
                return Err(WorkloadPolicyError::ApprovalRequired {
                    mode: requested.mode,
                    reason: format!(
                        "requested {field} ({req}) exceeds approved ceiling ({approved}); re-approval required"
                    ),
                });
            }
            Ok(())
        };
        check_cap(
            "max_input_tokens",
            self.max_input_tokens,
            requested.max_input_tokens,
        )?;
        check_cap(
            "max_output_tokens",
            self.max_output_tokens,
            requested.max_output_tokens,
        )?;
        check_cap(
            "max_duration_secs",
            self.max_duration_secs,
            requested.max_duration_secs,
        )?;
        check_cap(
            "max_analysis_units",
            self.max_analysis_units as u64,
            requested.max_analysis_units as u64,
        )?;
        check_cap(
            "max_batches",
            self.max_batches as u64,
            requested.max_batches as u64,
        )?;
        check_cap(
            "max_requests",
            self.max_requests as u64,
            requested.max_requests as u64,
        )?;
        Ok(())
    }

    /// True if `other` asks for a strictly larger budget or different mode than `self`.
    pub fn exceeds_ceiling_of(&self, approved: &WorkloadEnvelope) -> bool {
        self.mode != approved.mode
            || self.max_input_tokens > approved.max_input_tokens
            || self.max_output_tokens > approved.max_output_tokens
            || self.max_duration_secs > approved.max_duration_secs
            || self.max_analysis_units > approved.max_analysis_units
            || self.max_batches > approved.max_batches
            || self.max_requests > approved.max_requests
    }
}

/// Auditable proof of explicit user approval for an `Extended` or `Custom` workload envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadApproval {
    pub approval_id: String,
    pub approved_at_epoch_ms: u64,
    pub source: String,
    pub envelope: WorkloadEnvelope,
}

impl WorkloadApproval {
    pub fn new(
        approval_id: impl Into<String>,
        approved_at_epoch_ms: u64,
        source: impl Into<String>,
        envelope: WorkloadEnvelope,
    ) -> Self {
        Self {
            approval_id: approval_id.into(),
            approved_at_epoch_ms,
            source: source.into(),
            envelope,
        }
    }

    pub fn verify_for(&self, requested: &WorkloadEnvelope) -> Result<(), WorkloadPolicyError> {
        self.envelope.verify_covers(requested)
    }
}

/// Structured preview shown to the user before explicitly approving an `Extended`/`Custom` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadApprovalPreview {
    pub staged_file_count: usize,
    pub analysis_unit_count: usize,
    pub planned_partitions: usize,
    pub batch_count: usize,
    pub estimated_unit_input_tokens: u64,
    pub estimated_unit_output_tokens: u64,
    pub estimated_synthesis_input_tokens: u64,
    pub estimated_synthesis_output_tokens: u64,
    pub estimated_total_input_tokens: u64,
    pub estimated_total_output_tokens: u64,
    pub estimated_duration_note: String,
    pub generation_profile: ResourceProfile,
    pub requested_mode: WorkloadMode,
    pub current_pressure: ResourcePressureLevel,
    pub main_factors: Vec<String>,
    pub uncertainty_note: String,
    pub requires_explicit_approval: bool,
    pub envelope: WorkloadEnvelope,
}
