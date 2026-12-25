//! Hierarchical change partitioning, sequential group analysis, and synthesis.

pub mod model;
pub mod partition;
pub mod service;

pub use model::{
    AnalysisCoverageReport, AnalysisUnit, AnalysisUnitEvidence, AnalysisUnitFile, AnalysisUnitPlan,
    ChangeGroupSummary, CrossSlotMismatch, CrossUnitRelationship, GroupFailureKind,
    HierarchicalAnalysisPlan, HierarchicalBudgetLimits, HierarchicalExecutionResult,
    ProcessingStrategy, StageTimingRecord, SynthesisBullet, SynthesisCoverageLedger,
    SynthesisCoverageLedgerEntry, SynthesisGroupCoverage, SynthesisOutput, SynthesisPlan,
    SynthesisSlot,
};
pub use partition::{build_analysis_unit_plan, build_dry_run_plan, select_units_for_budget};
pub use service::{
    HierarchicalAnalysisRequest, HierarchicalAnalysisService, build_focused_group_catalog,
    build_group_summary_schema, build_slot_correction_schema, build_synthesis_schema,
    build_synthesis_schema_for_plan, detect_cross_slot_mismatches, extract_changed_symbol_anchors,
    parse_and_validate_group_summary, parse_and_validate_group_summary_detailed,
    parse_and_validate_synthesis, parse_and_validate_synthesis_for_plan,
    parse_slot_correction_fixes, prioritized_evidence_ids,
};
