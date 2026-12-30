//! Hierarchical change partitioning, sequential group analysis, and synthesis.

pub mod model;
pub mod partition;
pub mod service;

pub use model::{
    AnalysisBatchPlan, AnalysisCoverageReport, AnalysisUnit, AnalysisUnitEvidence,
    AnalysisUnitFile, AnalysisUnitPlan, ChangeGroupSummary, CrossSlotMismatch,
    CrossUnitRelationship, GroupFailureKind, HierarchicalAnalysisPlan, HierarchicalBudgetLimits,
    HierarchicalExecutionResult, HierarchicalWorkloadEstimate, InterruptionClassification,
    PreflightVerdict, ProcessingStrategy, StageTimingRecord, SubFilePartition,
    SubFilePartitionStrategy, SynthesisBullet, SynthesisCoverageLedger,
    SynthesisCoverageLedgerEntry, SynthesisGroupCoverage, SynthesisOutput, SynthesisPlan,
    SynthesisSlot, check_workload_fit, check_workload_fit_detailed, compatible_profiles_for_units,
    compatible_profiles_for_workload, compatible_profiles_for_workload_full,
    evaluate_profile_compatibility_matrix,
};
pub use partition::{
    build_analysis_batches, build_analysis_unit_plan, build_dry_run_plan,
    estimate_hierarchical_workload, estimate_hierarchical_workload_with_cap,
    partition_oversized_file, select_units_for_budget,
};
pub use service::{
    HierarchicalAnalysisRequest, HierarchicalAnalysisService, aggregate_file_partition_summaries,
    build_focused_group_catalog, build_group_summary_schema, build_slot_correction_schema,
    build_synthesis_schema, build_synthesis_schema_for_plan, detect_cross_slot_mismatches,
    extract_changed_symbol_anchors, parse_and_validate_group_summary,
    parse_and_validate_group_summary_detailed, parse_and_validate_synthesis,
    parse_and_validate_synthesis_for_plan, parse_slot_correction_fixes, prioritized_evidence_ids,
};
