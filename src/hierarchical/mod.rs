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
    RenderedPartitionDiagnostics, audit_changed_line_assignments, build_analysis_batches,
    build_analysis_unit_plan, build_dry_run_plan, compute_unit_plan_fingerprint,
    effective_max_diff_bytes_for_rendered_budget, estimate_hierarchical_workload,
    estimate_hierarchical_workload_with_cap, partition_oversized_file,
    refine_unit_plan_for_rendered_budget, select_units_for_budget,
};
pub use service::{
    HierarchicalAnalysisRequest, HierarchicalAnalysisService, MAX_SLOTS_PER_SYNTHESIS_GROUP,
    SMALL_MODEL_SYNTHESIS_CHUNK_SIZE, aggregate_file_partition_summaries, approx_model_billions,
    assemble_multistage_synthesis_output, build_focused_group_catalog, build_group_summary_schema,
    build_group_synthesis_schema, build_slot_correction_schema, build_slot_id_correction_schema,
    build_synthesis_schema, build_synthesis_schema_for_plan, detect_cross_slot_mismatches,
    extract_changed_symbol_anchors, parse_and_validate_group_summary,
    parse_and_validate_group_summary_detailed, parse_and_validate_synthesis,
    parse_and_validate_synthesis_for_plan, parse_group_synthesis_results,
    parse_slot_correction_fixes, parse_slot_id_correction_results, prioritized_evidence_ids,
    select_synthesis_chunk_size,
};
