//! Resource profiles, policy precedence, preliminary policy, and final execution policy.

pub mod evaluator;
pub mod model;
pub mod workload;

pub use evaluator::{
    assess_resource_pressure, assess_resource_pressure_for_model, evaluate_final_policy,
    evaluate_preliminary_policy, evaluate_preliminary_policy_for_model,
};
pub use model::{
    AnalysisEffort, EffectivePolicyInputs, ExecutionDisposition, FinalExecutionPolicy,
    FinalPolicyInput, HardSafetyLimits, ModelExecutionRequirements, PolicyPreferences,
    PreliminaryPolicy, ResourcePressureLevel, ResourceProfile,
};
pub use workload::{
    CustomWorkloadLimits, ExtendedWorkloadDefaults, OperationalBudget, ResolvedWorkloadLimits,
    WorkloadApproval, WorkloadApprovalPreview, WorkloadEnvelope, WorkloadMode, WorkloadPolicyError,
    WorkloadSafetyCeilings, resolve_workload_limits, validate_resolved_workload,
};
