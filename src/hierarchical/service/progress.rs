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
    pub(super) unique_full_changed_lines: BTreeSet<(String, usize, usize)>,
    pub(super) unique_partial_changed_lines: BTreeSet<(String, usize, usize)>,
    pub(super) unique_omitted_changed_lines: BTreeSet<(String, usize, usize)>,
    pub(super) total_changed_lines: usize,
    pub(super) assigned_changed_lines: usize,
    pub(super) duplicate_changed_line_assignments: usize,
    pub(super) changed_line_gap_count: usize,
    pub(super) indivisible_omission_reasons: Vec<String>,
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
        coverage.total_changed_lines = self.total_changed_lines;
        coverage.assigned_changed_lines = self.assigned_changed_lines;
        coverage.represented_changed_lines = self.unique_full_changed_lines.len();
        coverage.partially_represented_changed_lines = self.unique_partial_changed_lines.len();
        coverage.omitted_changed_lines = self
            .unique_omitted_changed_lines
            .len()
            .max(self.changed_line_gap_count);
        coverage.duplicate_changed_line_assignments = self.duplicate_changed_line_assignments;
        coverage.changed_line_gap_count = self.changed_line_gap_count;
        coverage.indivisible_omission_reasons = self.indivisible_omission_reasons.clone();
        coverage.is_complete = self.synthesis_completed
            && completed == total
            && failed == 0
            && interrupted == 0
            && pending == 0
            && coverage.omitted_hunks == 0
            && coverage.omitted_changed_lines == 0
            && coverage.changed_line_gap_count == 0
            && coverage.duplicate_changed_line_assignments == 0
            && coverage.indivisible_omission_reasons.is_empty()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchical::model::{AnalysisUnit, AnalysisUnitEvidence};

    #[test]
    fn completeness_gate_rejects_omitted_hunks_even_when_all_units_finish() {
        let plan = AnalysisUnitPlan {
            snapshot_fingerprint: crate::git::SnapshotFingerprint::new("fp".to_string()),
            total_staged_files: 1,
            units: vec![AnalysisUnit {
                unit_id: 0,
                label: "src/a.rs".to_string(),
                grouping_basis: "singleton".to_string(),
                is_heuristic_grouping: false,
                subdivision_reason: None,
                files: Vec::new(),
                evidence: AnalysisUnitEvidence::default(),
                sub_file_partition: None,
            }],
            cross_unit_relationships: Vec::new(),
            subdivision_decisions: Vec::new(),
            max_files_per_unit: 6,
            max_diff_bytes_per_unit: 12_288,
        };
        let batches = vec![AnalysisBatchPlan {
            batch_id: 0,
            unit_ids: vec![0],
            estimated_diff_bytes: 100,
            estimated_tokens: 34,
        }];
        let mut summaries = BTreeMap::new();
        summaries.insert(
            0,
            ChangeGroupSummary {
                group_id: 0,
                unit_label: "src/a.rs".to_string(),
                group_purpose: "update a".to_string(),
                changes: vec!["modify a".to_string()],
                file_roles: Vec::new(),
                relationships: Vec::new(),
                uncertainties: Vec::new(),
                implementation_anchors: Vec::new(),
                evidence_ids: vec!["file:src/a.rs".to_string()],
                source_categories: Vec::new(),
                coverage_note: String::new(),
            },
        );
        let mut tracker = ProgressTracker {
            synthesis_completed: true,
            ..Default::default()
        };
        tracker
            .unique_full_hunks
            .insert(("src/a.rs".to_string(), 0));
        tracker
            .unique_omitted_hunks
            .insert(("src/a.rs".to_string(), 1));
        let mut cov = AnalysisCoverageReport::default();
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert_eq!(cov.omitted_hunks, 1);
        assert!(!cov.is_complete, "omitted hunks must block completeness");

        tracker.unique_omitted_hunks.clear();
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert_eq!(cov.omitted_hunks, 0);
        assert!(cov.is_complete);

        tracker
            .unique_omitted_changed_lines
            .insert(("src/a.rs".to_string(), 0, 1));
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert!(
            !cov.is_complete,
            "omitted changed lines must block completeness"
        );
        tracker.unique_omitted_changed_lines.clear();

        tracker.changed_line_gap_count = 1;
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert!(
            !cov.is_complete,
            "changed-line gaps must block completeness"
        );
        tracker.changed_line_gap_count = 0;

        tracker.duplicate_changed_line_assignments = 1;
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert!(
            !cov.is_complete,
            "duplicate changed-line ownership must block completeness"
        );
        tracker.duplicate_changed_line_assignments = 0;

        tracker
            .indivisible_omission_reasons
            .push("blob.rs: indivisible".to_string());
        tracker.sync(&mut cov, &plan, &batches, &summaries);
        assert!(
            !cov.is_complete,
            "indivisible omissions must block completeness"
        );
    }
}
