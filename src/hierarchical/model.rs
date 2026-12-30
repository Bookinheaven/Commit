//! Typed contracts for hierarchical change partitioning, group summaries,
//! synthesis, resource/cost controls, and explicit coverage accounting.

use crate::analysis::{EvidenceCategory, Language, ParserStatus, RelationshipReason};
use crate::generation::{CommitMessageFooter, GenerationResult};
use crate::git::{FileStatus, RepoPath, SnapshotFingerprint, StagedObjectType};
use crate::policy::{
    ResolvedWorkloadLimits, ResourcePressureLevel, ResourceProfile, WorkloadApprovalPreview,
    WorkloadMode, WorkloadSafetyCeilings,
};
use crate::supervisor::{ExecutionFailureKind, OperationState};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Strategy selected for processing a staged change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessingStrategy {
    DirectSinglePass,
    HierarchicalSequential,
}

/// Minimal metadata for one staged file assigned to an [`AnalysisUnit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisUnitFile {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub status: FileStatus,
    pub object_type: StagedObjectType,
    pub language: Language,
    pub parser_status: ParserStatus,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub hunk_count: usize,
    pub raw_diff_bytes: usize,
    pub changed_symbol_count: usize,
}

/// Compact summary of what evidence classes exist inside an [`AnalysisUnit`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnalysisUnitEvidence {
    pub total_hunks: usize,
    pub total_diff_bytes: usize,
    pub total_symbols: usize,
    pub total_imports: usize,
    pub internal_relationship_count: usize,
    pub evidence_categories: Vec<EvidenceCategory>,
}

/// Deterministic strategy used to subdivide an oversized single staged file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubFilePartitionStrategy {
    /// Grouped by enclosing/associated changed AST symbols.
    AstSymbolGroup,
    /// Contiguous diff-hunk ranges when AST associations are unavailable/insufficient.
    DiffHunkRange,
    /// Bounded contiguous line ranges inside a single giant hunk (last resort).
    ContiguousLineRange,
}

/// Deterministic, snapshot-bound sub-file partition assigned to one [`AnalysisUnit`].
///
/// Small files remain unpartitioned (`AnalysisUnit::sub_file_partition == None`).
/// Shared boundary context is recorded explicitly in `shared_context_note` so it is
/// never double-counted as independently covered evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubFilePartition {
    pub partition_id: String,
    pub snapshot_fingerprint: String,
    pub file_path: RepoPath,
    pub blob_oid: Option<String>,
    pub strategy: SubFilePartitionStrategy,
    pub part_index: usize,
    pub part_count: usize,
    pub hunk_indices: Vec<usize>,
    pub symbol_names: Vec<String>,
    /// Inclusive start / exclusive end 0-based indices into `DiffHunk::lines` when a single
    /// oversized hunk is split across `ContiguousLineRange` partitions.
    pub line_range: Option<(usize, usize)>,
    pub estimated_diff_bytes: usize,
    pub estimated_tokens: u64,
    pub shared_context_note: Option<String>,
    pub is_complete: bool,
}

/// Deterministic unit of staged files assigned to one bounded group-analysis request.
///
/// Small/normal staged files belong to EXACTLY one primary [`AnalysisUnit`].
/// An oversized single file whose diff exceeds the unit budget may be split into
/// multiple deterministic [`SubFilePartition`] units aggregated back into one file
/// summary before final synthesis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisUnit {
    pub unit_id: usize,
    pub label: String,
    pub grouping_basis: String,
    pub is_heuristic_grouping: bool,
    pub subdivision_reason: Option<String>,
    pub files: Vec<AnalysisUnitFile>,
    pub evidence: AnalysisUnitEvidence,
    pub sub_file_partition: Option<SubFilePartition>,
}

impl AnalysisUnit {
    pub fn total_additions(&self) -> u64 {
        self.files.iter().map(|f| f.additions.unwrap_or(0)).sum()
    }

    pub fn total_deletions(&self) -> u64 {
        self.files.iter().map(|f| f.deletions.unwrap_or(0)).sum()
    }
}

/// Heuristic relationship retained across two separate [`AnalysisUnit`]s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossUnitRelationship {
    pub unit_a: usize,
    pub unit_b: usize,
    pub file_a: String,
    pub file_b: String,
    pub reason: String,
    pub evidence_category: EvidenceCategory,
}

impl CrossUnitRelationship {
    pub fn from_reason(
        unit_a: usize,
        unit_b: usize,
        file_a: String,
        file_b: String,
        reason: RelationshipReason,
    ) -> Self {
        Self {
            unit_a,
            unit_b,
            file_a,
            file_b,
            reason: format!("{reason:?}"),
            evidence_category: EvidenceCategory::HeuristicGrouping,
        }
    }
}

/// Complete deterministic partitioning plan for one staged snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisUnitPlan {
    pub snapshot_fingerprint: SnapshotFingerprint,
    pub total_staged_files: usize,
    pub units: Vec<AnalysisUnit>,
    pub cross_unit_relationships: Vec<CrossUnitRelationship>,
    pub subdivision_decisions: Vec<String>,
    pub max_files_per_unit: usize,
    pub max_diff_bytes_per_unit: usize,
}

/// Deterministic sequential batch grouping analysis units within `max_units_per_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisBatchPlan {
    pub batch_id: usize,
    pub unit_ids: Vec<usize>,
    pub estimated_diff_bytes: usize,
    pub estimated_tokens: u64,
}

/// Explicit classification distinguishing temporary resource pauses from permanent limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InterruptionClassification {
    /// Temporary pressure (thermal, memory, or pressure-tightened ceiling); safe to reassess & resume.
    TemporaryResourcePressure,
    /// Permanent policy/profile/hard-limit ceiling; cannot be bypassed through recovery.
    PermanentPolicyLimit,
    /// External interruption (cancellation, timeout, shutdown, or snapshot change).
    ExternalInterruption,
    /// Provider or validation failure during execution.
    ExecutionFailure,
}

/// Explicit per-stage coverage tracking (never equates summaries with complete semantic proof).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisCoverageReport {
    pub captured_by_git: usize,
    pub parsed_by_diff: usize,
    pub structurally_analyzed: usize,
    pub included_in_units: usize,
    /// Units successfully completed and validated (mutually exclusive with failed/interrupted/pending).
    pub summarized_units: usize,
    pub total_units: usize,
    pub summarized_files: usize,
    pub included_in_synthesis: usize,
    pub omitted_or_unsupported: usize,
    pub failed_units: usize,
    #[serde(default)]
    pub submitted_units: usize,
    #[serde(default)]
    pub validated_units: usize,
    #[serde(default)]
    pub interrupted_units: usize,
    #[serde(default)]
    pub pending_units: usize,
    #[serde(default)]
    pub parsed_hunks: usize,
    #[serde(default)]
    pub assigned_hunks: usize,
    #[serde(default)]
    pub fully_represented_hunks: usize,
    #[serde(default)]
    pub partially_represented_hunks: usize,
    #[serde(default)]
    pub omitted_hunks: usize,
    #[serde(default)]
    pub planned_partitions: usize,
    #[serde(default)]
    pub analyzed_partitions: usize,
    #[serde(default)]
    pub failed_partitions: usize,
    #[serde(default)]
    pub policy_rejected_partitions: usize,
    #[serde(default)]
    pub aggregated_file_summaries: usize,
    #[serde(default)]
    pub batch_count: usize,
    #[serde(default)]
    pub completed_batches: usize,
    #[serde(default)]
    pub partially_completed_batches: usize,
    #[serde(default)]
    pub paused_batches: usize,
    #[serde(default)]
    pub failed_batches: usize,
    #[serde(default)]
    pub pending_batches: usize,
    #[serde(default)]
    pub pending_synthesis: bool,
    #[serde(default)]
    pub total_changed_lines: usize,
    #[serde(default)]
    pub assigned_changed_lines: usize,
    #[serde(default)]
    pub represented_changed_lines: usize,
    #[serde(default)]
    pub partially_represented_changed_lines: usize,
    #[serde(default)]
    pub omitted_changed_lines: usize,
    #[serde(default)]
    pub duplicate_changed_line_assignments: usize,
    #[serde(default)]
    pub changed_line_gap_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indivisible_omission_reasons: Vec<String>,
    pub is_complete: bool,
    pub notes: Vec<String>,
}

/// Deterministic ledger entry for every validated analysis group passed into synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisCoverageLedgerEntry {
    pub group_id: usize,
    pub unit_label: String,
    pub group_purpose: String,
    pub key_changes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub specificity_anchors: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub source_categories: Vec<EvidenceCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertainties: Vec<String>,
}

/// One deterministic synthesis topic slot backed by one or more validated analysis groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisSlot {
    pub slot_index: usize,
    /// Stable deterministic identifier (`slot_<idx>_<blake3-short>`) preventing positional drift.
    #[serde(default)]
    pub slot_id: String,
    pub topic_label: String,
    pub group_ids: Vec<usize>,
    pub purposes: Vec<String>,
    pub key_changes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub specificity_anchors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_roles: Vec<String>,
    pub evidence_ids: Vec<String>,
    pub source_categories: Vec<EvidenceCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertainties: Vec<String>,
}

impl SynthesisSlot {
    /// Return the stable deterministic ID for this slot (computing one if omitted in legacy JSON/tests).
    pub fn effective_slot_id(&self) -> String {
        if !self.slot_id.trim().is_empty() {
            return self.slot_id.clone();
        }
        let mut h = blake3::Hasher::new();
        h.update(format!("{}:", self.slot_index).as_bytes());
        h.update(self.topic_label.as_bytes());
        for gid in &self.group_ids {
            h.update(format!(",{gid}").as_bytes());
        }
        let hex = h.finalize().to_hex();
        format!("s{:02}_{}", self.slot_index, &hex[..6])
    }
}

/// Deterministic synthesis plan guaranteeing exact group-to-slot coverage before inference.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisPlan {
    pub required_group_ids: Vec<usize>,
    pub slots: Vec<SynthesisSlot>,
}

impl SynthesisPlan {
    /// Build a deterministic plan preferring one slot per group.
    ///
    /// When `ledger.entries.len() > 6`, subdivision parts of the exact same module
    /// (e.g. `src/hierarchical [part 1]`, `[part 2]`, `[part 3]`) are combined so
    /// unrelated modules always stay separate while staying cohesive and compact.
    pub fn from_ledger(
        ledger: &SynthesisCoverageLedger,
        cross_rels: &[CrossUnitRelationship],
    ) -> Result<Self, String> {
        Self::from_ledger_with_strategy(ledger, cross_rels, ledger.entries.len() > 6, None)
    }

    /// Build a plan with explicit optional slot merging for subdivided modules or explicit relationships.
    pub fn from_ledger_with_strategy(
        ledger: &SynthesisCoverageLedger,
        cross_rels: &[CrossUnitRelationship],
        combine_subdivided_same_module: bool,
        max_slots: Option<usize>,
    ) -> Result<Self, String> {
        use std::collections::{BTreeMap, BTreeSet};

        if ledger.required_group_ids.is_empty() {
            return Err("cannot build synthesis plan with no required groups".to_string());
        }
        let req_set: BTreeSet<usize> = ledger.required_group_ids.iter().copied().collect();
        if req_set.len() != ledger.required_group_ids.len() {
            return Err("duplicate group ID in synthesis coverage ledger".to_string());
        }
        let entry_by_id: BTreeMap<usize, &SynthesisCoverageLedgerEntry> =
            ledger.entries.iter().map(|e| (e.group_id, e)).collect();
        for &gid in &ledger.required_group_ids {
            if !entry_by_id.contains_key(&gid) {
                return Err(format!("missing ledger entry for required group {gid}"));
            }
        }

        // Start with 1 slot per required group (sorted deterministically by group_id).
        let mut groups_in_slot: Vec<(String, Vec<usize>)> = ledger
            .required_group_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|gid| {
                let lbl = entry_by_id[&gid].unit_label.clone();
                (lbl, vec![gid])
            })
            .collect();

        // Merge ONLY subdivision parts belonging to the exact same base module when requested.
        if combine_subdivided_same_module {
            let mut by_base: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            let mut order: Vec<String> = Vec::new();
            for (lbl, gids) in groups_in_slot {
                let base = base_module_label(&lbl);
                if !by_base.contains_key(&base) {
                    order.push(base.clone());
                }
                by_base.entry(base).or_default().extend(gids);
            }
            groups_in_slot = order
                .into_iter()
                .map(|base| {
                    let mut gids = by_base.remove(&base).unwrap_or_default();
                    gids.sort_unstable();
                    (base, gids)
                })
                .collect();
        }

        // If caller explicitly caps `max_slots`, merge ONLY slots linked by `cross_rels`.
        if let Some(cap) = max_slots {
            while groups_in_slot.len() > cap {
                let mut merged = false;
                'search: for rel in cross_rels {
                    let pa = groups_in_slot
                        .iter()
                        .position(|(_, gs)| gs.contains(&rel.unit_a));
                    let pb = groups_in_slot
                        .iter()
                        .position(|(_, gs)| gs.contains(&rel.unit_b));
                    if let (Some(ia), Some(ib)) = (pa, pb)
                        && ia != ib
                    {
                        let (lo, hi) = if ia < ib { (ia, ib) } else { (ib, ia) };
                        let (lbl_b, gids_b) = groups_in_slot.remove(hi);
                        groups_in_slot[lo].0 = format!("{} + {lbl_b}", groups_in_slot[lo].0);
                        groups_in_slot[lo].1.extend(gids_b);
                        groups_in_slot[lo].1.sort_unstable();
                        merged = true;
                        break 'search;
                    }
                }
                if !merged {
                    break;
                }
            }
        }

        let mut slots = Vec::with_capacity(groups_in_slot.len());
        for (slot_index, (topic_label, group_ids)) in groups_in_slot.into_iter().enumerate() {
            let mut purposes = Vec::new();
            let mut key_changes = Vec::new();
            let mut specificity_anchors = Vec::new();
            let mut file_roles = Vec::new();
            let mut evidence_ids = Vec::new();
            let mut seen_ev = BTreeSet::new();
            let mut cats = BTreeSet::new();
            let mut uncertainties = Vec::new();

            for &gid in &group_ids {
                let e = entry_by_id[&gid];
                if !e.group_purpose.is_empty() {
                    purposes.push(e.group_purpose.clone());
                }
                for ch in &e.key_changes {
                    if !key_changes.contains(ch) {
                        key_changes.push(ch.clone());
                    }
                }
                for anc in &e.specificity_anchors {
                    if specificity_anchors.len() < 8
                        && !specificity_anchors
                            .iter()
                            .any(|x: &String| x.eq_ignore_ascii_case(anc))
                    {
                        specificity_anchors.push(anc.clone());
                    }
                }
                for fr in &e.file_roles {
                    if !file_roles.contains(fr) {
                        file_roles.push(fr.clone());
                    }
                }
                let sum_id = format!("summary:group#{gid}");
                if seen_ev.insert(sum_id.clone()) {
                    evidence_ids.push(sum_id);
                }
                for ev in &e.evidence_ids {
                    if seen_ev.insert(ev.clone()) {
                        evidence_ids.push(ev.clone());
                    }
                }
                cats.insert(EvidenceCategory::HierarchicalSummary);
                for &c in &e.source_categories {
                    cats.insert(c);
                }
                for u in &e.uncertainties {
                    if !uncertainties.contains(u) {
                        uncertainties.push(u.clone());
                    }
                }
            }
            let mut slot = SynthesisSlot {
                slot_index,
                slot_id: String::new(),
                topic_label,
                group_ids,
                purposes,
                key_changes,
                specificity_anchors,
                file_roles,
                evidence_ids,
                source_categories: cats.into_iter().collect(),
                uncertainties,
            };
            slot.slot_id = slot.effective_slot_id();
            slots.push(slot);
        }

        let plan = Self {
            required_group_ids: req_set.into_iter().collect(),
            slots,
        };
        plan.validate_invariants()?;
        Ok(plan)
    }

    /// Enforce all five deterministic coverage invariants before invoking synthesis.
    pub fn validate_invariants(&self) -> Result<(), String> {
        use std::collections::BTreeSet;

        if self.required_group_ids.is_empty() {
            return Err("synthesis plan has no required group IDs".to_string());
        }
        let req_set: BTreeSet<usize> = self.required_group_ids.iter().copied().collect();
        if req_set.len() != self.required_group_ids.len() {
            return Err("synthesis plan has duplicate required group IDs".to_string());
        }
        if self.slots.is_empty() {
            return Err("synthesis plan has no slots".to_string());
        }
        let mut seen = BTreeSet::new();
        for slot in &self.slots {
            if slot.group_ids.is_empty() {
                return Err(format!(
                    "synthesis slot #{} contains no groups",
                    slot.slot_index
                ));
            }
            for &gid in &slot.group_ids {
                if !req_set.contains(&gid) {
                    return Err(format!(
                        "synthesis slot #{} references unknown group ID {gid}",
                        slot.slot_index
                    ));
                }
                if !seen.insert(gid) {
                    return Err(format!(
                        "duplicate assignment of group ID {gid} in synthesis plan"
                    ));
                }
            }
        }
        let missing: Vec<usize> = req_set.difference(&seen).copied().collect();
        if !missing.is_empty() {
            return Err(format!(
                "synthesis plan missing required group ID(s) {missing:?}"
            ));
        }
        Ok(())
    }
}

fn base_module_label(label: &str) -> String {
    label
        .split_once(" [part ")
        .map(|(base, _)| base.trim().to_string())
        .unwrap_or_else(|| label.to_string())
}

/// Complete deterministic coverage ledger constructed dynamically from validated groups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisCoverageLedger {
    pub required_group_ids: Vec<usize>,
    pub entries: Vec<SynthesisCoverageLedgerEntry>,
}

impl SynthesisCoverageLedger {
    /// Build a deterministically ordered ledger containing every validated group summary.
    pub fn from_summaries(summaries: &[ChangeGroupSummary]) -> Self {
        let mut sorted: Vec<&ChangeGroupSummary> = summaries.iter().collect();
        sorted.sort_by_key(|s| s.group_id);
        let required_group_ids = sorted.iter().map(|s| s.group_id).collect();
        let entries = sorted
            .into_iter()
            .map(|s| SynthesisCoverageLedgerEntry {
                group_id: s.group_id,
                unit_label: s.unit_label.clone(),
                group_purpose: s.group_purpose.clone(),
                key_changes: s.changes.clone(),
                file_roles: s.file_roles.clone(),
                specificity_anchors: s.implementation_anchors.clone(),
                evidence_ids: s.evidence_ids.clone(),
                source_categories: s.source_categories.clone(),
                uncertainties: s.uncertainties.clone(),
            })
            .collect();
        Self {
            required_group_ids,
            entries,
        }
    }
}

/// One structured implementation bullet retaining its represented group & evidence IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisBullet {
    pub text: String,
    pub group_ids: Vec<usize>,
    pub evidence_ids: Vec<String>,
}

/// Per-group coverage assertion linking a required group ID to its representing bullet index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisGroupCoverage {
    pub group_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bullet_index: Option<usize>,
}

/// Detected cross-slot contamination where a bullet cites another slot's distinctive anchor
/// without matching any anchor from its own assigned slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossSlotMismatch {
    pub slot_index: usize,
    pub foreign_slot_index: usize,
    pub foreign_anchor: String,
    pub assigned_anchors: Vec<String>,
}

/// Validated, coverage-enforced synthesis output produced from a [`SynthesisCoverageLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SynthesisOutput {
    pub subject: String,
    pub overview: String,
    pub group_coverage: Vec<SynthesisGroupCoverage>,
    pub implementation_bullets: Vec<SynthesisBullet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub footers: Vec<CommitMessageFooter>,
    pub evidence_ids: Vec<String>,
    pub covered_group_ids: Vec<usize>,
    pub preserved_provenance: Vec<EvidenceCategory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quality_warnings: Vec<String>,
}

/// Explicit failure classification for a hierarchical group-analysis or synthesis stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupFailureKind {
    ProviderFailure,
    OutputTokenExhaustion,
    MalformedJson,
    PrematureStreamEnd,
    InvalidEvidenceReference,
}

/// Compact, validated summary produced by analyzing one [`AnalysisUnit`].
///
/// Only `group_purpose`, `changes`, and `evidence_ids` are required in model output;
/// empty optional collections are omitted cleanly to fit conservative output budgets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeGroupSummary {
    pub group_id: usize,
    pub unit_label: String,
    pub group_purpose: String,
    pub changes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relationships: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncertainties: Vec<String>,
    /// Grounded concrete symbols/identifiers from changed hunks (never unchanged symbols).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub implementation_anchors: Vec<String>,
    pub evidence_ids: Vec<String>,
    /// Authoritative provenance derived strictly from the snapshot EvidenceCatalog.
    pub source_categories: Vec<EvidenceCategory>,
    pub coverage_note: String,
}

/// Resource/cost guardrails for sequential hierarchical analysis.
///
/// Controlled by `ResourceProfile` (Simple/Balanced/Quality) and pressure level —
/// independent of commit-message writing style (`Detailed`/`Concise`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HierarchicalBudgetLimits {
    pub profile: ResourceProfile,
    /// Single-batch unit ceiling (preserved for existing profile-recovery compatibility).
    pub max_analysis_units: usize,
    /// Maximum units executed inside any single sequential batch.
    #[serde(default)]
    pub max_units_per_batch: usize,
    /// Maximum sequential batches preferred under normal conditions (Simple=1, Balanced=2, Quality=3).
    /// Additional sequential batches may be allowed up to `hard_max_batches()` when cumulative
    /// token and safety budgets permit. Sequential batch count is NOT concurrency.
    #[serde(default)]
    pub max_batches: usize,
    /// Preferred cumulative units across default batches (`max_units_per_batch * max_batches`).
    #[serde(default)]
    pub max_total_analysis_units: usize,
    pub max_requests_per_operation: usize,
    pub max_operation_input_tokens: u64,
    pub max_operation_output_tokens: u64,
    pub max_operation_deadline: Duration,
    pub max_request_deadline: Duration,
    pub max_files_per_unit: usize,
    pub max_diff_bytes_per_unit: usize,
    pub per_unit_output_tokens: u64,
    /// Workload mode controlling optional cumulative operation budgets independently of `profile`.
    #[serde(default)]
    pub workload_mode: WorkloadMode,
    /// When `false` (default adaptive execution), finite repository workloads are NOT rejected
    /// for cumulative input-token, output-token, unit, or batch counts — only per-request context
    /// limits and live thermal/RAM/VRAM protections apply. Set to `true` only when the user
    /// explicitly configures a finite operational budget (`Extended`/`Custom`) or resumes a legacy
    /// checkpoint that recorded one.
    #[serde(default)]
    pub enforce_cumulative_limits: bool,
}

impl HierarchicalBudgetLimits {
    /// Derive conservative profile-specific hierarchical guardrails (`Standard` workload mode).
    ///
    /// NOTE: Profiles control analysis effort and per-request allowances — independent of
    /// commit style (`Detailed`/`Concise`) and `Extended`/`Custom` workload modes.
    pub fn for_profile(profile: ResourceProfile) -> Self {
        match profile {
            ResourceProfile::Simple => Self {
                profile,
                max_analysis_units: 6,
                max_units_per_batch: 6,
                max_batches: 1,
                max_total_analysis_units: 6,
                max_requests_per_operation: 7,
                max_operation_input_tokens: 24_576,
                max_operation_output_tokens: 2_304,
                max_operation_deadline: Duration::from_secs(180),
                max_request_deadline: Duration::from_secs(60),
                max_files_per_unit: 8,
                max_diff_bytes_per_unit: 24_576,
                per_unit_output_tokens: 320,
                workload_mode: WorkloadMode::Standard,
                enforce_cumulative_limits: false,
            },
            ResourceProfile::Balanced => Self {
                profile,
                max_analysis_units: 12,
                max_units_per_batch: 12,
                max_batches: 2,
                max_total_analysis_units: 24,
                max_requests_per_operation: 13,
                max_operation_input_tokens: 65_536,
                max_operation_output_tokens: 5_120,
                max_operation_deadline: Duration::from_secs(300),
                max_request_deadline: Duration::from_secs(90),
                max_files_per_unit: 6,
                max_diff_bytes_per_unit: 32_768,
                per_unit_output_tokens: 384,
                workload_mode: WorkloadMode::Standard,
                enforce_cumulative_limits: false,
            },
            ResourceProfile::Quality => Self {
                profile,
                max_analysis_units: 20,
                max_units_per_batch: 20,
                max_batches: 3,
                max_total_analysis_units: 60,
                max_requests_per_operation: 21,
                max_operation_input_tokens: 131_072,
                max_operation_output_tokens: 10_240,
                max_operation_deadline: Duration::from_secs(600),
                max_request_deadline: Duration::from_secs(120),
                max_files_per_unit: 4,
                max_diff_bytes_per_unit: 32_768,
                per_unit_output_tokens: 448,
                workload_mode: WorkloadMode::Standard,
                enforce_cumulative_limits: false,
            },
        }
    }

    /// Combine a `ResourceProfile` (per-request effort/allowances) with an independent
    /// validated [`ResolvedWorkloadLimits`] (cumulative operation budgets).
    ///
    /// Per-request fields (`max_units_per_batch`, `max_files_per_unit`, `max_diff_bytes_per_unit`,
    /// `per_unit_output_tokens`, `max_request_deadline`) always remain governed by `profile`.
    pub fn for_profile_and_workload(
        profile: ResourceProfile,
        workload: &ResolvedWorkloadLimits,
    ) -> Self {
        let mut limits = Self::for_profile(profile);
        let ceilings = WorkloadSafetyCeilings::default();
        limits.workload_mode = workload.mode;
        limits.enforce_cumulative_limits = workload.mode.enforces_cumulative_limits();
        limits.max_operation_input_tokens = workload
            .max_input_tokens
            .min(ceilings.max_cumulative_input_tokens);
        limits.max_operation_output_tokens = workload
            .max_output_tokens
            .min(ceilings.max_cumulative_output_tokens);
        limits.max_operation_deadline = Duration::from_secs(
            workload
                .max_duration_secs
                .min(ceilings.max_operation_duration_secs),
        );
        limits.max_total_analysis_units =
            workload.max_analysis_units.min(ceilings.max_analysis_units);
        limits.max_batches = workload.max_batches.min(ceilings.max_batches);
        limits.max_requests_per_operation = workload
            .max_requests
            .min(ceilings.max_requests_per_operation);
        limits
    }

    /// Build a [`ResolvedWorkloadLimits`] view capturing this struct's effective cumulative caps.
    pub fn to_resolved_workload(&self) -> ResolvedWorkloadLimits {
        ResolvedWorkloadLimits {
            mode: self.workload_mode,
            profile: self.profile,
            max_input_tokens: self.max_operation_input_tokens,
            max_output_tokens: self.max_operation_output_tokens,
            max_duration_secs: self.max_operation_deadline.as_secs(),
            max_analysis_units: self.hard_max_total_analysis_units(),
            max_batches: self.hard_max_batches(),
            max_requests: self
                .max_requests_per_operation
                .max(self.hard_max_total_analysis_units().saturating_add(1)),
        }
    }

    /// Hard upper bound on sequential batches per profile/workload to prevent runaway loops.
    ///
    /// Distinct from concurrency: high pressure shrinks `max_units_per_batch`, scaling
    /// the allowed sequential batch count so total unit capacity stays bounded by the
    /// hard unit cap and cumulative token budget rather than collapsing to 1.
    pub fn hard_max_batches(&self) -> usize {
        if self.max_units_per_batch == 0 || self.max_batches == 0 {
            return 0;
        }
        let ceilings = WorkloadSafetyCeilings::default();
        let hard_units = self.hard_max_total_analysis_units();
        hard_units
            .div_ceil(self.max_units_per_batch)
            .max(self.max_batches)
            .min(ceilings.max_batches)
    }

    /// Hard upper bound on total analysis units across all permitted sequential batches.
    pub fn hard_max_total_analysis_units(&self) -> usize {
        if self.max_units_per_batch == 0 {
            return 0;
        }
        let ceilings = WorkloadSafetyCeilings::default();
        let floor = match (self.workload_mode, self.profile) {
            (WorkloadMode::Standard, ResourceProfile::Simple) => 12,
            (WorkloadMode::Standard, ResourceProfile::Balanced) => 96,
            (WorkloadMode::Standard, ResourceProfile::Quality) => 320,
            (WorkloadMode::Extended | WorkloadMode::Custom, _) => self.max_total_analysis_units,
        };
        self.max_total_analysis_units
            .max(floor)
            .min(ceilings.max_analysis_units)
    }

    /// Tighten limits conservatively under elevated/high resource pressure.
    ///
    /// Sequential batch count is NOT concurrency: under elevated or high pressure we
    /// reduce `max_units_per_batch` and cumulative token budgets, without collapsing
    /// sequential `max_batches` to 1.
    pub fn adjust_for_pressure(&self, pressure: ResourcePressureLevel) -> (Self, Option<String>) {
        let mut adjusted = self.clone();
        match pressure {
            ResourcePressureLevel::Normal | ResourcePressureLevel::Unknown => (adjusted, None),
            ResourcePressureLevel::Elevated => {
                adjusted.max_analysis_units = (adjusted.max_analysis_units * 3 / 4).max(1);
                adjusted.max_units_per_batch = adjusted.max_analysis_units;
                adjusted.max_total_analysis_units = adjusted
                    .max_total_analysis_units
                    .max(adjusted.max_units_per_batch);
                adjusted.max_requests_per_operation = adjusted.max_analysis_units + 1;
                adjusted.max_operation_input_tokens = (adjusted.max_operation_input_tokens * 3) / 4;
                (
                    adjusted,
                    Some("elevated resource pressure: tightened batch size and token limits by 25% (sequential batching retained)".to_string()),
                )
            }
            ResourcePressureLevel::High => {
                adjusted.max_analysis_units = (adjusted.max_analysis_units / 2).max(1);
                adjusted.max_units_per_batch = adjusted.max_analysis_units;
                // Keep sequential `max_batches` intact — reduce per-batch size, not sequential batching.
                adjusted.max_total_analysis_units = adjusted
                    .max_total_analysis_units
                    .max(adjusted.max_units_per_batch);
                adjusted.max_requests_per_operation = adjusted.max_analysis_units + 1;
                adjusted.max_operation_input_tokens /= 2;
                (
                    adjusted,
                    Some(
                        "high resource pressure: halved per-batch unit limit and token budget (sequential batching retained)"
                            .to_string(),
                    ),
                )
            }
            ResourcePressureLevel::Critical => {
                adjusted.max_analysis_units = 0;
                adjusted.max_units_per_batch = 0;
                adjusted.max_batches = 0;
                adjusted.max_total_analysis_units = 0;
                adjusted.max_requests_per_operation = 0;
                (
                    adjusted,
                    Some(
                        "critical resource pressure: hierarchical execution rejected by policy"
                            .to_string(),
                    ),
                )
            }
        }
    }
}

/// Preflight budget verdict separating safe fits, uncertainty, pressure halts, and hard violations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PreflightVerdict {
    #[default]
    Fits,
    Uncertain,
    ExceedsBudget,
    HaltedByPressure,
}

/// Complete heuristic preflight token estimate covering per-unit envelopes and final synthesis.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HierarchicalWorkloadEstimate {
    pub per_unit_input_tokens_avg: u64,
    pub unit_analysis_input_tokens: u64,
    pub unit_analysis_output_tokens: u64,
    pub synthesis_input_tokens: u64,
    pub synthesis_output_tokens: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub estimate_is_uncertain: bool,
    pub uncertainty_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limiting_resource: Option<String>,
    pub verdict: PreflightVerdict,
}

/// Dry-run plan exposed before running any model calls (never fabricates durations).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HierarchicalAnalysisPlan {
    pub snapshot_fingerprint: String,
    pub strategy: ProcessingStrategy,
    pub staged_file_count: usize,
    pub analysis_unit_count: usize,
    pub estimated_request_count: usize,
    /// Estimated total prompt tokens (request envelopes + evidence + synthesis; NOT provider-reported).
    pub estimated_prompt_tokens: u64,
    /// Configured / pressure-adjusted single-request input token ceiling.
    pub max_input_tokens: u64,
    /// Total operation-level input budget cap across all sequential requests.
    pub estimated_total_input_budget: u64,
    pub estimated_total_output_budget: u64,
    #[serde(default)]
    pub workload_estimate: HierarchicalWorkloadEstimate,
    pub max_analysis_units: usize,
    pub max_requests_per_operation: usize,
    pub pressure_level: ResourcePressureLevel,
    #[serde(default)]
    pub planned_partitions: usize,
    #[serde(default)]
    pub batch_count: usize,
    #[serde(default)]
    pub max_batches: usize,
    #[serde(default)]
    pub max_units_per_batch: usize,
    #[serde(default)]
    pub max_total_analysis_units: usize,
    #[serde(default)]
    pub workload_mode: WorkloadMode,
    #[serde(default)]
    pub requires_workload_approval: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_preview: Option<WorkloadApprovalPreview>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batches: Vec<AnalysisBatchPlan>,
    pub unit_labels: Vec<String>,
    pub known_omissions: Vec<String>,
    pub warnings: Vec<String>,
}

/// Measured timing for one executed sequential stage (no invented values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageTimingRecord {
    pub stage_label: String,
    pub unit_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<usize>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub elapsed_ms: u64,
}

/// Default per-request input-token ceiling matching `policy::evaluator::baseline_for`.
pub(crate) fn baseline_single_request_input_cap(profile: ResourceProfile) -> u64 {
    match profile {
        ResourceProfile::Simple => 3_072,
        ResourceProfile::Balanced => 6_144,
        ResourceProfile::Quality => 8_192,
    }
}

/// Default per-request safety margin matching `policy::evaluator::baseline_for`.
pub(crate) fn baseline_safety_margin_tokens(profile: ResourceProfile) -> u64 {
    match profile {
        ResourceProfile::Simple => 256,
        ResourceProfile::Balanced => 384,
        ResourceProfile::Quality => 512,
    }
}

/// Check whether a workload fits a profile's effective (pressure-adjusted) limits,
/// returning a typed `(limiting_reason, message)` pair when rejected.
pub fn check_workload_fit_detailed(
    eff: &HierarchicalBudgetLimits,
    required_units: usize,
    est_input_tokens: u64,
    est_output_tokens: u64,
    est_duration: Option<Duration>,
) -> Result<(), (&'static str, String)> {
    if eff.max_units_per_batch == 0 || eff.max_batches == 0 {
        return Err((
            "critical_pressure",
            "critical resource pressure leaves zero batch capacity".to_string(),
        ));
    }
    // When no explicit user-configured cumulative budget is active, every finite repository
    // workload is eligible for adaptive sequential processing under per-request context limits
    // and live thermal/memory protections.
    if !eff.enforce_cumulative_limits {
        return Ok(());
    }
    let hard_units = eff.hard_max_total_analysis_units();
    let hard_batches = eff.hard_max_batches();
    let needed_batches = required_units.div_ceil(eff.max_units_per_batch);
    if required_units > hard_units || needed_batches > hard_batches {
        return Err((
            "hard_unit_limit",
            format!(
                "analysis requires {required_units} units ({needed_batches} batches), exceeding hard sequential limit ({hard_units} units, hard_max_batches={hard_batches}, per_batch={})",
                eff.max_units_per_batch
            ),
        ));
    }
    if est_input_tokens > eff.max_operation_input_tokens {
        return Err((
            "cumulative_input_tokens",
            format!(
                "estimated cumulative input tokens ({est_input_tokens}) exceed limit ({})",
                eff.max_operation_input_tokens
            ),
        ));
    }
    if est_output_tokens > eff.max_operation_output_tokens {
        return Err((
            "cumulative_output_tokens",
            format!(
                "estimated cumulative output tokens ({est_output_tokens}) exceed limit ({})",
                eff.max_operation_output_tokens
            ),
        ));
    }
    if let Some(d) = est_duration
        && d > eff.max_operation_deadline
    {
        return Err((
            "operation_deadline",
            format!(
                "estimated cumulative duration ({}s) exceeds operation deadline ({}s)",
                d.as_secs(),
                eff.max_operation_deadline.as_secs()
            ),
        ));
    }
    Ok(())
}

/// Check whether a workload fits a profile's effective (pressure-adjusted) limits.
///
/// Shared by `compatible_profiles_for_workload()` and runtime planning so recommendations
/// never drift from actual execution gating. Note: exact provider token counts and actual
/// per-request latency cannot be known before execution; callers supply conservative estimates.
pub fn check_workload_fit(
    eff: &HierarchicalBudgetLimits,
    required_units: usize,
    est_input_tokens: u64,
    est_output_tokens: u64,
    est_duration: Option<Duration>,
) -> Result<(), String> {
    check_workload_fit_detailed(
        eff,
        required_units,
        est_input_tokens,
        est_output_tokens,
        est_duration,
    )
    .map_err(|(_, msg)| msg)
}

/// Evaluate all three configured profiles (`Simple`, `Balanced`, `Quality`) under `pressure`
/// and return structured compatibility rows distinguishing unit, input-token, output-token,
/// deadline, and critical-pressure exhaustion.
pub fn evaluate_profile_compatibility_matrix(
    required_units: usize,
    est_input_tokens: u64,
    est_output_tokens: u64,
    est_duration: Option<Duration>,
    pressure: ResourcePressureLevel,
) -> Vec<crate::generation::ProfileCompatibilityEntry> {
    let candidates = [
        ResourceProfile::Simple,
        ResourceProfile::Balanced,
        ResourceProfile::Quality,
    ];
    candidates
        .into_iter()
        .map(|profile| {
            let mut base = HierarchicalBudgetLimits::for_profile(profile);
            // Advisory profile-comparison table evaluates each profile's finite reference budget
            // so callers can compare input/output/deadline/unit tiers independently of default
            // uncapped adaptive execution.
            base.enforce_cumulative_limits = true;
            let (eff, _) = base.adjust_for_pressure(pressure);
            let max_units = eff.hard_max_total_analysis_units();
            match check_workload_fit_detailed(
                &eff,
                required_units,
                est_input_tokens,
                est_output_tokens,
                est_duration,
            ) {
                Ok(()) => crate::generation::ProfileCompatibilityEntry {
                    profile,
                    effective_input_budget: eff.max_operation_input_tokens,
                    estimated_input_tokens: est_input_tokens,
                    effective_output_budget: eff.max_operation_output_tokens,
                    estimated_output_tokens: est_output_tokens,
                    required_units,
                    max_analysis_units: max_units,
                    fits: true,
                    limiting_reason: None,
                    verdict: "Fits".to_string(),
                },
                Err((code, _)) => {
                    let verdict = match code {
                        "critical_pressure" => "Halted (critical pressure)".to_string(),
                        "hard_unit_limit" => {
                            format!("Exceeds units ({required_units} > {max_units})")
                        }
                        "cumulative_input_tokens" => format!(
                            "Exceeds input ({est_input_tokens} > {})",
                            eff.max_operation_input_tokens
                        ),
                        "cumulative_output_tokens" => format!(
                            "Exceeds output ({est_output_tokens} > {})",
                            eff.max_operation_output_tokens
                        ),
                        "operation_deadline" => "Exceeds deadline".to_string(),
                        other => format!("Rejected ({other})"),
                    };
                    crate::generation::ProfileCompatibilityEntry {
                        profile,
                        effective_input_budget: eff.max_operation_input_tokens,
                        estimated_input_tokens: est_input_tokens,
                        effective_output_budget: eff.max_operation_output_tokens,
                        estimated_output_tokens: est_output_tokens,
                        required_units,
                        max_analysis_units: max_units,
                        fits: false,
                        limiting_reason: Some(code.to_string()),
                        verdict,
                    }
                }
            }
        })
        .collect()
}

/// Dynamically compute compatible existing profiles that can execute `required_units`
/// within all known workload budgets (units, sequential batches, input/output tokens,
/// and optional estimated duration) under `pressure`.
pub fn compatible_profiles_for_workload(
    required_units: usize,
    est_input_tokens: u64,
    pressure: ResourcePressureLevel,
    current_profile: ResourceProfile,
) -> Vec<crate::generation::ProfileAlternative> {
    // Pass minimum synthesis output reservation (128) as a conservative floor when caller
    // has no explicit output-token estimate.
    compatible_profiles_for_workload_full(
        required_units,
        est_input_tokens,
        128,
        None,
        pressure,
        current_profile,
    )
}

/// Full variant of [`compatible_profiles_for_workload`] incorporating explicit output-token
/// and duration estimates.
pub fn compatible_profiles_for_workload_full(
    required_units: usize,
    est_input_tokens: u64,
    est_output_tokens: u64,
    est_duration: Option<Duration>,
    pressure: ResourcePressureLevel,
    current_profile: ResourceProfile,
) -> Vec<crate::generation::ProfileAlternative> {
    let candidates = [
        ResourceProfile::Simple,
        ResourceProfile::Balanced,
        ResourceProfile::Quality,
    ];
    let mut out = Vec::new();
    for profile in candidates {
        if profile == current_profile {
            continue;
        }
        let mut base = HierarchicalBudgetLimits::for_profile(profile);
        // Evaluate each profile's finite advisory tier so alternative suggestions stay meaningful.
        base.enforce_cumulative_limits = true;
        let (eff, _) = base.adjust_for_pressure(pressure);
        if check_workload_fit(
            &eff,
            required_units,
            est_input_tokens,
            est_output_tokens,
            est_duration,
        )
        .is_ok()
        {
            out.push(crate::generation::ProfileAlternative {
                profile,
                max_analysis_units: eff.hard_max_total_analysis_units(),
                estimated_request_count: required_units + 1,
                estimated_operation_input_tokens: eff.max_operation_input_tokens,
            });
        }
    }
    out
}

/// Dynamically compute compatible existing profiles (`Simple`, `Balanced`, `Quality`)
/// that can analyze `required_units` under `pressure`, excluding `current_profile`.
///
/// Never assumes `Quality` is always compatible and never weakens pressure limits.
pub fn compatible_profiles_for_units(
    required_units: usize,
    pressure: ResourcePressureLevel,
    current_profile: ResourceProfile,
) -> Vec<crate::generation::ProfileAlternative> {
    let candidates = [
        ResourceProfile::Simple,
        ResourceProfile::Balanced,
        ResourceProfile::Quality,
    ];
    let mut out = Vec::new();
    for profile in candidates {
        if profile == current_profile {
            continue;
        }
        let mut base = HierarchicalBudgetLimits::for_profile(profile);
        // Evaluate each profile's finite advisory tier so alternative suggestions stay meaningful.
        base.enforce_cumulative_limits = true;
        let (eff, _) = base.adjust_for_pressure(pressure);
        if eff.max_analysis_units >= required_units && eff.max_analysis_units > 0 {
            let est_requests = (required_units + 1).min(eff.max_requests_per_operation);
            out.push(crate::generation::ProfileAlternative {
                profile,
                max_analysis_units: eff.max_analysis_units,
                estimated_request_count: est_requests,
                estimated_operation_input_tokens: eff.max_operation_input_tokens,
            });
        }
    }
    out
}

/// Outcome returned by hierarchical group analysis + final synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HierarchicalExecutionResult {
    pub operation_id: String,
    pub snapshot_fingerprint: String,
    pub final_state: OperationState,
    pub failure_kind: Option<ExecutionFailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_failure_kind: Option<GroupFailureKind>,
    pub failure_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_stage_partial_output: Option<String>,
    pub plan: HierarchicalAnalysisPlan,
    pub group_summaries: Vec<ChangeGroupSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_coverage_ledger: Option<SynthesisCoverageLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_plan: Option<SynthesisPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthesis_output: Option<SynthesisOutput>,
    pub coverage_report: AnalysisCoverageReport,
    pub final_generation: Option<GenerationResult>,
    pub requests_executed: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub stage_timings: Vec<StageTimingRecord>,
    pub warnings: Vec<String>,
    pub checkpoint_retained: bool,
    pub incomplete_coverage: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synthesis_correction_attempted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synthesis_correction_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_recovery: Option<crate::generation::ProfileRecoveryInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption_classification: Option<InterruptionClassification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_input_token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_output_token_budget: Option<u64>,
    #[serde(default)]
    pub reused_units_from_checkpoint: usize,
    #[serde(default)]
    pub newly_executed_units: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_pressure_level: Option<ResourcePressureLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_approval_preview: Option<WorkloadApprovalPreview>,
}
