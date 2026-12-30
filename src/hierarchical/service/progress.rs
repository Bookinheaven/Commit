//! Single-source-of-truth progress, batch, partition, and hunk coverage tracking.
//!
//! Enforces mutually exclusive unit states (`planned = completed + failed + interrupted + pending`)
//! across incremental updates, early returns, and final synthesis completion.

use crate::hierarchical::model::{
    AnalysisBatchPlan, AnalysisCoverageReport, AnalysisUnitPlan, ChangeGroupSummary,
    HierarchicalBudgetLimits,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn batch_plan_for_empty(
    unit_plan: &AnalysisUnitPlan,
    eff_limits: &HierarchicalBudgetLimits,
) -> Vec<AnalysisBatchPlan> {
    crate::hierarchical::partition::build_analysis_batches(
        unit_plan,
        eff_limits.max_units_per_batch.max(1),
    )
}

#[derive(Default)]
pub(super) struct ProgressTracker {
    pub(super) submitted_units: usize,
    pub(super) failed_unit_ids: BTreeSet<usize>,
    pub(super) interrupted_unit_ids: BTreeSet<usize>,
    pub(super) paused_batch_id: Option<usize>,
    pub(super) synthesis_completed: bool,
    pub(super) unit_file_state: BTreeMap<String, bool>,
    pub(super) unit_primary_state: BTreeMap<String, bool>,
    pub(super) unique_full_hunks: BTreeSet<(String, usize)>,
    pub(super) unique_partial_hunks: BTreeSet<(String, usize)>,
    pub(super) unique_omitted_hunks: BTreeSet<(String, usize)>,
}

impl ProgressTracker {
    pub(super) fn sync(
        &self,
        coverage: &mut AnalysisCoverageReport,
        unit_plan: &AnalysisUnitPlan,
        batch_plan: &[AnalysisBatchPlan],
        completed_summaries: &BTreeMap<usize, ChangeGroupSummary>,
    ) {
        let total = unit_plan.units.len();
        let completed = completed_summaries.len().min(total);
        // Mutually exclusive sets: completed overrides interrupted/failed if retried & validated.
        let failed = self
            .failed_unit_ids
            .iter()
            .filter(|id| !completed_summaries.contains_key(id))
            .count();
        let interrupted = self
            .interrupted_unit_ids
            .iter()
            .filter(|id| {
                !completed_summaries.contains_key(id) && !self.failed_unit_ids.contains(id)
            })
            .count();
        let pending = total.saturating_sub(completed + failed + interrupted);

        coverage.total_units = total;
        coverage.summarized_units = completed;
        coverage.validated_units = completed;
        coverage.submitted_units = self.submitted_units.max(completed);
        coverage.failed_units = failed;
        coverage.interrupted_units = interrupted;
        coverage.pending_units = pending;
        coverage.summarized_files = count_summarized_files(unit_plan, completed_summaries);

        coverage.planned_partitions = unit_plan
            .units
            .iter()
            .filter(|u| u.sub_file_partition.is_some())
            .count();
        coverage.analyzed_partitions = unit_plan
            .units
            .iter()
            .filter(|u| {
                u.sub_file_partition.is_some() && completed_summaries.contains_key(&u.unit_id)
            })
            .count();
        coverage.failed_partitions = unit_plan
            .units
            .iter()
            .filter(|u| {
                u.sub_file_partition.is_some()
                    && !completed_summaries.contains_key(&u.unit_id)
                    && self.failed_unit_ids.contains(&u.unit_id)
            })
            .count();

        let mut completed_batches = 0usize;
        let mut partially_completed_batches = 0usize;
        let mut paused_batches = 0usize;
        let mut failed_batches = 0usize;
        let mut pending_batches = 0usize;
        for b in batch_plan {
            let b_done = b
                .unit_ids
                .iter()
                .filter(|uid| completed_summaries.contains_key(uid))
                .count();
            let b_fail = b
                .unit_ids
                .iter()
                .filter(|uid| {
                    !completed_summaries.contains_key(uid) && self.failed_unit_ids.contains(uid)
                })
                .count();
            let b_int = b
                .unit_ids
                .iter()
                .filter(|uid| {
                    !completed_summaries.contains_key(uid)
                        && !self.failed_unit_ids.contains(uid)
                        && self.interrupted_unit_ids.contains(uid)
                })
                .count();
            if b_done == b.unit_ids.len() {
                completed_batches += 1;
            } else if b_fail > 0 {
                failed_batches += 1;
                if b_done > 0 {
                    partially_completed_batches += 1;
                }
            } else if b_int > 0 || self.paused_batch_id == Some(b.batch_id) {
                paused_batches += 1;
                if b_done > 0 {
                    partially_completed_batches += 1;
                }
            } else if b_done > 0 {
                partially_completed_batches += 1;
            } else {
                pending_batches += 1;
            }
        }
        coverage.batch_count = batch_plan.len();
        coverage.completed_batches = completed_batches;
        coverage.partially_completed_batches = partially_completed_batches;
        coverage.paused_batches = paused_batches;
        coverage.failed_batches = failed_batches;
        coverage.pending_batches = pending_batches;
        coverage.pending_synthesis = !self.synthesis_completed;
        coverage.fully_represented_hunks = self.unique_full_hunks.len();
        coverage.partially_represented_hunks = self.unique_partial_hunks.len();
        coverage.omitted_hunks = self.unique_omitted_hunks.len();
        coverage.is_complete = self.synthesis_completed
            && completed == total
            && failed == 0
            && interrupted == 0
            && pending == 0
            && completed_batches == batch_plan.len()
            && coverage.failed_partitions == 0
            && coverage.analyzed_partitions == coverage.planned_partitions;
    }
}

pub(super) fn count_summarized_files(
    plan: &AnalysisUnitPlan,
    summaries: &BTreeMap<usize, ChangeGroupSummary>,
) -> usize {
    plan.units
        .iter()
        .filter(|u| summaries.contains_key(&u.unit_id))
        .flat_map(|u| u.files.iter().map(|f| &f.path))
        .collect::<BTreeSet<_>>()
        .len()
}
