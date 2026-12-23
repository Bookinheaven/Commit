//! Typed resource profiles, policy precedence, preliminary policy, and final execution policy contracts.
//!
//! Keeps Commit-enforced application limits strictly separated from external
//! process/hardware observations that Commit can monitor but cannot enforce.

use crate::context::{ContextCost, PreliminaryBudget};
use crate::environment::EnvironmentAssessment;
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

/// User-selectable resource profile controlling analysis effort and resource budgets.
///
/// NOTE: Profiles control analysis depth and resource consumption only — NOT
/// commit-message writing style or length.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourceProfile {
    Simple,
    #[default]
    Balanced,
    Quality,
}

/// Relative depth of analysis permitted under a resource profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AnalysisEffort {
    Minimal,
    Standard,
    Thorough,
}

/// Application-level hard safety ceilings/floors that user or repo settings CANNOT weaken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HardSafetyLimits {
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    pub max_serialized_bytes: usize,
    pub max_request_timeout: Duration,
    pub max_concurrency: usize,
    pub min_free_ram_bytes: u64,
    pub critical_free_ram_bytes: u64,
    pub min_free_vram_bytes: u64,
    pub gpu_temp_warn_c: f64,
    pub gpu_temp_stop_c: f64,
    pub cpu_temp_warn_c: f64,
    pub cpu_temp_stop_c: f64,
    pub max_telemetry_age: Duration,
    pub allow_remote_endpoint: bool,
    pub require_secret_scan: bool,
}

impl Default for HardSafetyLimits {
    fn default() -> Self {
        const MIB: u64 = 1024 * 1024;
        Self {
            max_input_tokens: 16_384,
            max_output_tokens: 2_048,
            max_serialized_bytes: 65_536,
            max_request_timeout: Duration::from_secs(300),
            max_concurrency: 1,
            min_free_ram_bytes: 512 * MIB,
            critical_free_ram_bytes: 256 * MIB,
            min_free_vram_bytes: 512 * MIB,
            gpu_temp_warn_c: 80.0,
            gpu_temp_stop_c: 88.0,
            cpu_temp_warn_c: 85.0,
            cpu_temp_stop_c: 95.0,
            max_telemetry_age: Duration::from_secs(30),
            allow_remote_endpoint: false,
            require_secret_scan: true,
        }
    }
}

/// Configurable preferences supplied globally by the user or optionally by a repository.
///
/// Repository overrides may only **tighten** restrictions relative to global/hard limits;
/// they may never raise resource/thermal ceilings, enable remote endpoints, or disable secret scanning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PolicyPreferences {
    pub profile: Option<ResourceProfile>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_serialized_bytes: Option<usize>,
    pub max_request_timeout: Option<Duration>,
    pub max_selected_files: Option<usize>,
    pub max_evidence_units: Option<usize>,
    pub max_concurrency: Option<usize>,
    pub gpu_temp_stop_c: Option<f64>,
    pub allow_remote_endpoint: Option<bool>,
    pub require_secret_scan: Option<bool>,
}

/// Complete layered policy inputs ordered by strict safety precedence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EffectivePolicyInputs {
    pub hard_limits: HardSafetyLimits,
    pub global_prefs: PolicyPreferences,
    pub repo_prefs: PolicyPreferences,
}

/// Observed system resource pressure level used for conservative policy adjustments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourcePressureLevel {
    Normal,
    Elevated,
    High,
    Critical,
    Unknown,
}

/// Model-independent preliminary policy emitted before context compilation and model routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreliminaryPolicy {
    pub profile: ResourceProfile,
    pub analysis_effort: AnalysisEffort,
    pub max_estimated_input_tokens: u64,
    pub reserved_output_tokens: u64,
    pub safety_margin_tokens: u64,
    pub max_serialized_bytes: usize,
    pub max_selected_files: Option<usize>,
    pub max_evidence_units: Option<usize>,
    pub max_request_timeout: Duration,
    pub max_concurrency: usize,
    pub reduce_advanced_analysis: bool,
    pub pressure_level: ResourcePressureLevel,
    pub allow_remote_endpoint: bool,
    pub require_secret_scan: bool,
    pub warnings: Vec<String>,
    pub reasons: Vec<String>,
}

impl PreliminaryPolicy {
    /// Convert this model-independent policy directly into an M4.4 [`PreliminaryBudget`].
    pub fn to_preliminary_budget(&self) -> PreliminaryBudget {
        PreliminaryBudget::new(self.max_estimated_input_tokens, self.max_serialized_bytes)
            .with_reservations(self.reserved_output_tokens, self.safety_margin_tokens)
            .with_limits(self.max_selected_files, self.max_evidence_units)
    }
}

/// Provider-neutral model requirements supplied to the final execution policy evaluator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelExecutionRequirements {
    pub model_id: String,
    /// Architecture-level max context window if reported.
    pub architecture_context_length: Option<u64>,
    /// Configured model context option if reported.
    pub configured_context_length: Option<u64>,
    /// Effective runtime context length of a currently loaded model instance.
    pub runtime_context_length: Option<u64>,
    /// Optional known weight size on disk/memory (never estimated from parameter count alone).
    pub weight_size_bytes: Option<u64>,
    pub supports_streaming: bool,
}

/// Inputs for the provider-neutral final execution policy stage.
#[derive(Debug, Clone)]
pub struct FinalPolicyInput<'a> {
    pub model_requirements: &'a ModelExecutionRequirements,
    pub context_cost: &'a ContextCost,
    pub assessment: &'a EnvironmentAssessment,
    pub inputs: &'a EffectivePolicyInputs,
    pub now: SystemTime,
}

/// Action recommended by the final execution policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExecutionDisposition {
    Allow,
    Reduce,
    Reject,
}

/// Provider-neutral final execution policy separating enforced limits from external observations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalExecutionPolicy {
    pub disposition: ExecutionDisposition,
    pub effective_input_context_budget: u64,
    pub max_output_tokens: u64,
    pub safety_margin_tokens: u64,
    pub request_deadline: Duration,
    pub allowed_concurrency: usize,
    pub pressure_level: ResourcePressureLevel,
    pub estimation_method: String,
    /// Limits directly enforced by Commit itself.
    pub enforced_limits: Vec<String>,
    /// External hardware/process observations that Commit monitors but CANNOT enforce.
    pub external_observations: Vec<String>,
    pub warnings: Vec<String>,
    pub reasons: Vec<String>,
}
