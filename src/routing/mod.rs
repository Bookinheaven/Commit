//! Deterministic model capability evaluation and explainable routing.
//!
//! Selects technically compatible candidates without inventing quality scores
//! or executing multi-model workflows.

pub mod evaluator;
pub mod model;
pub mod router;

pub use evaluator::{evaluate_all_candidates, evaluate_model_capability};
pub use model::{
    CapabilityReport, CapabilityStatus, ContextCompatibility, ContextMetadataView, MemoryFitStatus,
    ModelCandidate, ModelCapabilityAssessment, ModelEligibility, RoleModelOverride, RouteDecision,
    RoutePlan, RouteStage, RoutingConstraints, RoutingExplanation, RoutingPreferences,
    RoutingWarning, TaskPurpose, TaskRequirements,
};
pub use router::plan_route;
