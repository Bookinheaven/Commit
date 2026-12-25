//! Typed task, capability assessment, eligibility, and routing contracts.
//!
//! Keeps technical compatibility strictly distinct from model quality rankings
//! (which remain `None` until M3.3 empirical benchmarks and human reviews exist).

use crate::policy::FinalExecutionPolicy;
use crate::provider::ThinkingControlInfo;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Logical role/purpose of an inference task (strictly separate from `ResourceProfile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TaskPurpose {
    Analyzer,
    PrimaryGenerator,
    Reviewer,
    Specialist,
    Synthesizer,
}

/// Representation of a single model capability without guessing missing metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityStatus {
    Supported,
    Unsupported,
    Unknown,
    NotApplicable,
}

/// Memory-fit observation strictly separating observed runtime residency from guesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryFitStatus {
    /// Memory fit cannot be established from static metadata alone.
    Unknown,
    /// Model is currently loaded with runtime allocation reported by the provider.
    ObservedLoaded {
        allocated_bytes: Option<u64>,
        vram_bytes: Option<u64>,
    },
}

/// Context compatibility between compiled context, policy limits, and model metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContextCompatibility {
    Compatible,
    UnknownContextLimit,
    NeedsReduction,
    InsufficientBudget,
}

/// Required capabilities and context constraints for a specific task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequirements {
    pub purpose: TaskPurpose,
    pub require_streaming: bool,
    pub require_completion: bool,
    pub require_tools: bool,
    pub require_thinking: bool,
    pub require_vision: bool,
    /// When `false`, unknown required capabilities yield `InsufficientInformation`.
    pub accept_unknown_capabilities: bool,
    pub min_context_tokens: Option<u64>,
}

impl TaskRequirements {
    /// Default text-generation task requirements for `purpose`.
    pub fn for_purpose(purpose: TaskPurpose) -> Self {
        Self {
            purpose,
            require_streaming: true,
            require_completion: true,
            require_tools: false,
            require_thinking: false,
            require_vision: false,
            accept_unknown_capabilities: false,
            min_context_tokens: None,
        }
    }
}

/// Non-fatal warning attached to capability assessments or route decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingWarning {
    pub code: &'static str,
    pub model_id: Option<String>,
    pub message: String,
}

/// Normalized capability matrix for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityReport {
    pub streaming: CapabilityStatus,
    pub completion: CapabilityStatus,
    pub thinking: CapabilityStatus,
    pub tools: CapabilityStatus,
    pub vision: CapabilityStatus,
    pub thinking_controls: Option<ThinkingControlInfo>,
    pub raw_capabilities: Vec<String>,
}

/// Explicit view separating all five context-size concepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMetadataView {
    pub architecture_context_length: Option<u64>,
    pub configured_context_length: Option<u64>,
    pub runtime_context_length: Option<u64>,
    pub preliminary_budget_tokens: u64,
    pub final_effective_input_budget: u64,
    pub estimated_input_tokens: u64,
    pub estimation_method: String,
}

/// Explicit eligibility verdict produced before candidate ranking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ModelEligibility {
    Eligible,
    EligibleWithWarnings,
    InsufficientInformation,
    Ineligible,
}

impl ModelEligibility {
    pub fn is_selectable(self) -> bool {
        matches!(self, Self::Eligible | Self::EligibleWithWarnings)
    }
}

/// Complete capability and policy assessment for one model candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCapabilityAssessment {
    pub model_id: String,
    pub purpose: TaskPurpose,
    pub installed: bool,
    pub loaded: bool,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
    pub family: Option<String>,
    pub runtime_vram_bytes: Option<u64>,
    pub capabilities: CapabilityReport,
    pub context: ContextMetadataView,
    pub context_compatibility: ContextCompatibility,
    pub memory_fit: MemoryFitStatus,
    /// Intentionally `None` until M3.3 benchmark and human-review evidence exists.
    pub quality_ranking: Option<String>,
    /// Intentionally `None` until M3.3 empirical performance measurements exist.
    pub performance_estimate: Option<String>,
    pub final_policy: FinalExecutionPolicy,
    pub eligibility: ModelEligibility,
    pub warnings: Vec<RoutingWarning>,
    pub reasons: Vec<String>,
}

/// Candidate summary returned when user selection is required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCandidate {
    pub model_id: String,
    pub eligibility: ModelEligibility,
    pub loaded: bool,
    pub context_compatibility: ContextCompatibility,
    pub memory_fit: MemoryFitStatus,
    pub reasons: Vec<String>,
    pub warnings: Vec<RoutingWarning>,
}

impl From<&ModelCapabilityAssessment> for ModelCandidate {
    fn from(a: &ModelCapabilityAssessment) -> Self {
        Self {
            model_id: a.model_id.clone(),
            eligibility: a.eligibility,
            loaded: a.loaded,
            context_compatibility: a.context_compatibility,
            memory_fit: a.memory_fit.clone(),
            reasons: a.reasons.clone(),
            warnings: a.warnings.clone(),
        }
    }
}

/// Explicit model assignment for one stage in an optional sequential multi-model plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleModelOverride {
    pub purpose: TaskPurpose,
    pub model_id: String,
    pub requirements: Option<TaskRequirements>,
}

/// Caller-supplied routing preferences (single-model is always the default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingPreferences {
    /// Optional explicitly pinned model ID (never silently substituted if invalid).
    pub pinned_model: Option<String>,
    /// Prefer an already-loaded model when candidates are otherwise equivalent.
    pub prefer_loaded_tie_breaker: bool,
    /// Must be explicitly enabled by the user to construct multi-model plans.
    pub enable_multi_model: bool,
    /// Explicitly configured sequential stages used only when `enable_multi_model` is `true`.
    pub sequential_stages: Vec<RoleModelOverride>,
}

impl Default for RoutingPreferences {
    fn default() -> Self {
        Self {
            pinned_model: None,
            prefer_loaded_tie_breaker: true,
            enable_multi_model: false,
            sequential_stages: Vec::new(),
        }
    }
}

/// Hard routing constraints controlling uncertainty and reduction acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutingConstraints {
    pub allow_unknown_capabilities: bool,
    pub allow_unloaded_models: bool,
    pub allow_context_reduction: bool,
}

impl Default for RoutingConstraints {
    fn default() -> Self {
        Self {
            allow_unknown_capabilities: false,
            allow_unloaded_models: true,
            allow_context_reduction: true,
        }
    }
}

/// Single stage in a sequential route plan (not executed by M5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteStage {
    pub stage_id: usize,
    pub purpose: TaskPurpose,
    pub role_name: String,
    pub model_id: String,
    pub depends_on_stages: Vec<usize>,
    pub requirements: TaskRequirements,
    pub assessment: ModelCapabilityAssessment,
}

/// Validated sequential route plan ready for M5.4 execution orchestration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    pub is_multi_model: bool,
    pub stages: Vec<RouteStage>,
    pub total_estimated_input_tokens: u64,
    pub total_reserved_output_tokens: u64,
    pub max_request_deadline: Duration,
    pub allowed_concurrency: usize,
}

/// Structured, sanitized explanation accompanying every route decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingExplanation {
    pub evaluated_candidates: Vec<ModelCapabilityAssessment>,
    pub selected_model_ids: Vec<String>,
    pub fallback_alternatives: Vec<String>,
    pub loaded_status_influenced_decision: bool,
    pub resource_constraints_considered: Vec<String>,
    pub reasons: Vec<String>,
    pub warnings: Vec<RoutingWarning>,
}

/// Deterministic outcome of model capability evaluation and routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Selected {
        plan: RoutePlan,
        explanation: RoutingExplanation,
    },
    RequiresSelection {
        candidates: Vec<ModelCandidate>,
        explanation: RoutingExplanation,
    },
    Unavailable {
        reason: String,
        explanation: RoutingExplanation,
    },
}
