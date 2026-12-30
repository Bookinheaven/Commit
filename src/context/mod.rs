//! Deterministic, traceable context compiler and preliminary budgeting layer.
//!
//! Transforms already-captured staged evidence (`RepositorySnapshot`,
//! `ParsedStagedDiff`, and `StructuralAnalysis`) into a structured
//! [`ContextPackage`] strictly within caller-supplied [`PreliminaryBudget`]
//! limits, without depending on Git execution, Ollama, or any specific model.

pub mod budget;
pub mod compiler;
pub mod model;
pub mod renderer;

pub use budget::{
    ApproxCharsPerTokenEstimator, ContextCost, DEFAULT_CHARS_PER_TOKEN, PreliminaryBudget,
    TokenEstimator,
};
pub use compiler::{ContextCompileError, compile_context};
pub use model::{
    ContextDiagnostic, ContextPackage, ContextStats, DecisionOutcome, DiagnosticSeverity,
    EvidenceDecision, EvidencePriority, EvidenceUnitKind, ExclusionReason, ManifestSummary,
    ManifestSummaryEntry, OmittedLineSlice, SelectedChangeGroup, SelectedDiffLine,
    SelectedFileContext, SelectedHunk, SelectedImport, SelectedRelationship, SelectedSymbol,
    SnapshotIdentity,
};
pub use renderer::{
    RenderedContext, canonical_path_id, file_content_rank, path_str_content_rank,
    render_context_package,
};

use crate::analysis::StructuralAnalysis;
use crate::diff::ParsedStagedDiff;
use crate::git::RepositorySnapshot;

/// Compile a [`ContextPackage`] using the default approximate character-based estimator.
pub fn compile_context_with_default_estimator(
    snapshot: &RepositorySnapshot,
    parsed_diff: &ParsedStagedDiff,
    analysis: &StructuralAnalysis,
    budget: &PreliminaryBudget,
) -> Result<ContextPackage, ContextCompileError> {
    let estimator = ApproxCharsPerTokenEstimator::default();
    compile_context(snapshot, parsed_diff, analysis, budget, &estimator)
}
