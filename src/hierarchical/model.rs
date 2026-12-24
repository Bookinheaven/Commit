//! Typed contracts for hierarchical change partitioning, group summaries,
//! synthesis, resource/cost controls, and explicit coverage accounting.

use crate::analysis::{EvidenceCategory, Language, ParserStatus, RelationshipReason};
use crate::generation::{CommitMessageFooter, GenerationResult};
use crate::git::{FileStatus, RepoPath, SnapshotFingerprint, StagedObjectType};
use crate::policy::{ResourcePressureLevel, ResourceProfile};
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

/// Deterministic unit of staged files assigned to one bounded group-analysis request.
///
/// Every staged file belongs to EXACTLY one primary [`AnalysisUnit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisUnit {
    pub unit_id: usize,
    pub label: String,
    pub grouping_basis: String,
    pub is_heuristic_grouping: bool,
    pub subdivision_reason: Option<String>,
    pub files: Vec<AnalysisUnitFile>,
    pub evidence: AnalysisUnitEvidence,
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

/// Explicit per-stage coverage tracking (never equates summaries with complete semantic proof).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisCoverageReport {
    pub captured_by_git: usize,
    pub parsed_by_diff: usize,
    pub structurally_analyzed: usize,
    pub included_in_units: usize,
    pub summarized_units: usize,
    pub total_units: usize,
    pub summarized_files: usize,
    pub included_in_synthesis: usize,
    pub omitted_or_unsupported: usize,
    pub failed_units: usize,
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
            slots.push(SynthesisSlot {
                slot_index,
                topic_label,
                group_ids,
                purposes,
                key_changes,
                specificity_anchors,
                file_roles,
                evidence_ids,
                source_categories: cats.into_iter().collect(),
                uncertainties,
            });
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
    pub max_analysis_units: usize,
    pub max_requests_per_operation: usize,
    pub max_operation_input_tokens: u64,
    pub max_operation_output_tokens: u64,
    pub max_operation_deadline: Duration,
    pub max_request_deadline: Duration,
    pub max_files_per_unit: usize,
    pub max_diff_bytes_per_unit: usize,
    pub per_unit_output_tokens: u64,
}

impl HierarchicalBudgetLimits {
    /// Derive conservative profile-specific hierarchical guardrails.
    ///
    /// NOTE: Profiles control analysis effort and request budgets only — never commit style.
    pub fn for_profile(profile: ResourceProfile) -> Self {
        match profile {
            ResourceProfile::Simple => Self {
                profile,
                max_analysis_units: 6,
                max_requests_per_operation: 7,
                max_operation_input_tokens: 24_576,
                max_operation_output_tokens: 2_304,
                max_operation_deadline: Duration::from_secs(180),
                max_request_deadline: Duration::from_secs(60),
                max_files_per_unit: 8,
                max_diff_bytes_per_unit: 24_576,
                per_unit_output_tokens: 320,
            },
            ResourceProfile::Balanced => Self {
                profile,
                max_analysis_units: 12,
                max_requests_per_operation: 13,
                max_operation_input_tokens: 65_536,
                max_operation_output_tokens: 5_120,
                max_operation_deadline: Duration::from_secs(300),
                max_request_deadline: Duration::from_secs(90),
                max_files_per_unit: 6,
                max_diff_bytes_per_unit: 32_768,
                per_unit_output_tokens: 384,
            },
            ResourceProfile::Quality => Self {
                profile,
                max_analysis_units: 20,
                max_requests_per_operation: 21,
                max_operation_input_tokens: 131_072,
                max_operation_output_tokens: 10_240,
                max_operation_deadline: Duration::from_secs(600),
                max_request_deadline: Duration::from_secs(120),
                max_files_per_unit: 4,
                max_diff_bytes_per_unit: 32_768,
                per_unit_output_tokens: 448,
            },
        }
    }

    /// Tighten limits conservatively under elevated/high resource pressure.
    pub fn adjust_for_pressure(&self, pressure: ResourcePressureLevel) -> (Self, Option<String>) {
        let mut adjusted = self.clone();
        match pressure {
            ResourcePressureLevel::Normal | ResourcePressureLevel::Unknown => (adjusted, None),
            ResourcePressureLevel::Elevated => {
                adjusted.max_analysis_units = (adjusted.max_analysis_units * 3 / 4).max(1);
                adjusted.max_requests_per_operation = adjusted.max_analysis_units + 1;
                adjusted.max_operation_input_tokens = (adjusted.max_operation_input_tokens * 3) / 4;
                (
                    adjusted,
                    Some("elevated resource pressure: tightened hierarchical unit and token limits by 25%".to_string()),
                )
            }
            ResourcePressureLevel::High => {
                adjusted.max_analysis_units = (adjusted.max_analysis_units / 2).max(1);
                adjusted.max_requests_per_operation = adjusted.max_analysis_units + 1;
                adjusted.max_operation_input_tokens /= 2;
                (
                    adjusted,
                    Some(
                        "high resource pressure: halved hierarchical unit and token limits"
                            .to_string(),
                    ),
                )
            }
            ResourcePressureLevel::Critical => {
                adjusted.max_analysis_units = 0;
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

/// Dry-run plan exposed before running any model calls (never fabricates durations).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HierarchicalAnalysisPlan {
    pub snapshot_fingerprint: String,
    pub strategy: ProcessingStrategy,
    pub staged_file_count: usize,
    pub analysis_unit_count: usize,
    pub estimated_request_count: usize,
    /// Estimated prompt tokens for this specific staged snapshot (NOT a provider-reported count).
    pub estimated_prompt_tokens: u64,
    /// Configured / pressure-adjusted single-request input token ceiling.
    pub max_input_tokens: u64,
    /// Total operation-level input budget cap across all sequential requests.
    pub estimated_total_input_budget: u64,
    pub estimated_total_output_budget: u64,
    pub max_analysis_units: usize,
    pub max_requests_per_operation: usize,
    pub pressure_level: ResourcePressureLevel,
    pub unit_labels: Vec<String>,
    pub known_omissions: Vec<String>,
    pub warnings: Vec<String>,
}

/// Measured timing for one executed sequential stage (no invented values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageTimingRecord {
    pub stage_label: String,
    pub unit_id: Option<usize>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub elapsed_ms: u64,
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
}
