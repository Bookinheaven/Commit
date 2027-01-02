//! Final synthesis planning, plan-based schema/parsing, cross-slot mismatch detection,
//! and quality warnings.
//!
//! Legacy non-plan synthesis lives in [`legacy`]; prompt formatting and the manifest
//! validation context builder live in [`prompt`]. Canonical commit-message validation
//! remains centralized in `crate::generation::validator`.

mod legacy;
mod multistage;
mod prompt;

pub use legacy::{build_synthesis_schema, parse_and_validate_synthesis};
pub use multistage::{
    MAX_SLOTS_PER_SYNTHESIS_GROUP, SMALL_MODEL_SYNTHESIS_CHUNK_SIZE, approx_model_billions,
    assemble_multistage_synthesis_output, build_group_synthesis_schema,
    parse_group_synthesis_results, select_synthesis_chunk_size,
};
pub(super) use multistage::{
    build_final_header_synthesis_prompt, build_final_header_synthesis_schema,
    build_group_synthesis_prompt,
};
pub(super) use prompt::{
    build_manifest_validation_package, build_synthesis_prompt_for_plan, format_isolated_slot_block,
    is_primary_slot_topic,
};

use super::anchors::bullet_matches_any_anchor;
use super::helpers::strip_json_fence;
use crate::analysis::EvidenceCategory;
use crate::generation::prompt::EvidenceCatalog;
use crate::generation::{CommitConventionRules, CommitMessageFooter};
use crate::hierarchical::model::{
    CrossSlotMismatch, GroupFailureKind, SynthesisBullet, SynthesisGroupCoverage, SynthesisOutput,
    SynthesisPlan,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Build the compact, coverage-enforced JSON Schema for final synthesis.
///
/// Structurally enforces exact `group_coverage` count & allowed group IDs dynamically.
///
/// The model ONLY writes descriptions (`type`/`scope`/`title`/`overview`/`bullet_texts`,
/// plus optional `breaking`/`footers`). It never emits group IDs, evidence IDs, or
/// coverage claims — Rust derives all metadata deterministically from `plan`.
pub fn build_synthesis_schema_for_plan(
    plan: &SynthesisPlan,
    rules: &CommitConventionRules,
) -> Value {
    let slot_count = plan.slots.len();
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();

    match rules.convention {
        crate::generation::CommitConvention::ConventionalCommits => {
            let type_schema = if rules.allowed_types.is_empty() {
                serde_json::json!({ "type": "string" })
            } else {
                serde_json::json!({ "type": "string", "enum": rules.allowed_types })
            };
            properties.insert("type".to_string(), type_schema);
            required.push("type");
            if rules.allow_breaking_change_marker {
                properties.insert(
                    "breaking".to_string(),
                    serde_json::json!({ "type": "boolean" }),
                );
            }
            properties.insert(
                "title".to_string(),
                serde_json::json!({
                    "type": "string",
                    "description": "Concise 3-7 word imperative phrase (<= 55 chars, single primary change, no period)"
                }),
            );
            required.push("title");
        }
        crate::generation::CommitConvention::Custom => {
            properties.insert(
                "subject".to_string(),
                serde_json::json!({
                    "type": "string",
                    "description": "Concise single-line subject (<= 72 chars)"
                }),
            );
            required.push("subject");
        }
    }

    properties.insert(
        "overview".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "1 concise sentence explaining overall purpose & impact (do NOT repeat title)"
        }),
    );
    properties.insert(
        "bullet_texts".to_string(),
        serde_json::json!({
            "type": "array",
            "minItems": slot_count,
            "maxItems": slot_count,
            "description": format!("EXACTLY {slot_count} concise bullet description(s), one per numbered synthesis slot in exact order (<= 12 words each, no leading '- ', not filename-only)."),
            "items": { "type": "string" }
        }),
    );
    properties.insert(
        "footers".to_string(),
        serde_json::json!({
            "type": "array",
            "maxItems": 2,
            "items": {
                "type": "object",
                "properties": {
                    "token": { "type": "string", "enum": ["BREAKING CHANGE", "Fixes", "Closes", "Refs"] },
                    "value": { "type": "string" }
                },
                "required": ["token", "value"],
                "additionalProperties": false
            }
        }),
    );
    required.extend(["overview", "bullet_texts"]);

    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// Strictly parse description-only synthesis JSON and deterministically construct
/// `SynthesisBullet`, `group_coverage`, `covered_group_ids`, `evidence_ids`, and
/// `preserved_provenance` directly from `plan` and `catalog`.
pub fn parse_and_validate_synthesis_for_plan(
    raw: &str,
    plan: &SynthesisPlan,
    catalog: &EvidenceCatalog,
    rules: &CommitConventionRules,
) -> Result<SynthesisOutput, (GroupFailureKind, String)> {
    plan.validate_invariants()
        .map_err(|e| (GroupFailureKind::MalformedJson, e))?;

    let trimmed = strip_json_fence(raw.trim());
    if trimmed.is_empty() {
        return Err((
            GroupFailureKind::MalformedJson,
            "empty synthesis response".to_string(),
        ));
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
        (
            GroupFailureKind::MalformedJson,
            format!("malformed synthesis JSON: {e}"),
        )
    })?;
    let obj = val.as_object().ok_or_else(|| {
        (
            GroupFailureKind::MalformedJson,
            "synthesis root must be a JSON object".to_string(),
        )
    })?;

    let breaking_flag = obj
        .get("breaking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let subject_for_quality_title;
    let subject = if let Some(sv) = obj.get("subject") {
        let s = sv
            .as_str()
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    "invalid 'subject' field".to_string(),
                )
            })?
            .trim();
        if s.is_empty() {
            return Err((
                GroupFailureKind::MalformedJson,
                "missing or empty 'subject'".to_string(),
            ));
        }
        subject_for_quality_title = s
            .split_once(':')
            .map(|(_, r)| r.trim().to_string())
            .unwrap_or_else(|| s.to_string());
        s.to_string()
    } else {
        let ctype = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    "missing or empty 'type' / 'subject'".to_string(),
                )
            })?;
        let scope = match obj.get("scope") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let t = s
                    .trim()
                    .strip_prefix('(')
                    .and_then(|v| v.strip_suffix(')'))
                    .unwrap_or_else(|| s.trim())
                    .trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            Some(_) => {
                return Err((
                    GroupFailureKind::MalformedJson,
                    "invalid 'scope' field".to_string(),
                ));
            }
        };
        let raw_title = obj
            .get("title")
            .or_else(|| obj.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    "missing or empty 'title'".to_string(),
                )
            })?;
        let stripped = crate::generation::strip_duplicate_type_prefix(raw_title, ctype).trim();
        let title_raw = if stripped.is_empty() {
            raw_title
        } else {
            stripped
        };
        subject_for_quality_title = title_raw.to_string();
        let sc_part = scope.map(|s| format!("({s})")).unwrap_or_default();
        let bang = if breaking_flag { "!" } else { "" };
        format!("{ctype}{sc_part}{bang}: {title_raw}")
    };

    let overview = obj
        .get("overview")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "missing or empty 'overview'".to_string(),
            )
        })?
        .to_string();

    let bullets_arr = obj
        .get("bullet_texts")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "missing or invalid 'bullet_texts' array".to_string(),
            )
        })?;
    if bullets_arr.len() != plan.slots.len() {
        return Err((
            GroupFailureKind::MalformedJson,
            format!(
                "expected exactly {} bullet_texts entries (one per synthesis slot), got {}",
                plan.slots.len(),
                bullets_arr.len()
            ),
        ));
    }

    // Deterministically construct bullets, coverage, evidence IDs, and provenance from `plan`.
    let mut implementation_bullets = Vec::with_capacity(plan.slots.len());
    let mut group_coverage = Vec::with_capacity(plan.required_group_ids.len());
    let mut all_evidence_ids = Vec::new();
    let mut seen_ev = BTreeSet::new();
    let mut preserved_prov = BTreeSet::new();

    for (slot, raw_item) in plan.slots.iter().zip(bullets_arr.iter()) {
        let text = raw_item
            .as_str()
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    format!("bullet_texts[{}] must be a string", slot.slot_index),
                )
            })?
            .trim()
            .trim_start_matches("- ")
            .trim_start_matches("* ")
            .trim();
        if text.is_empty() {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("bullet_texts[{}] must not be empty", slot.slot_index),
            ));
        }

        // Attach authoritative `summary:group#<id>` references verified against `catalog`.
        let mut slot_ev_ids = Vec::new();
        for &gid in &slot.group_ids {
            let sum_id = format!("summary:group#{gid}");
            let Some(cat) = catalog.lookup(&sum_id) else {
                return Err((
                    GroupFailureKind::InvalidEvidenceReference,
                    format!("authoritative synthesis catalog missing '{sum_id}'"),
                ));
            };
            preserved_prov.insert(cat);
            slot_ev_ids.push(sum_id.clone());
            if seen_ev.insert(sum_id.clone()) {
                all_evidence_ids.push(sum_id);
            }
            group_coverage.push(SynthesisGroupCoverage {
                group_id: gid,
                bullet_index: Some(slot.slot_index),
            });
        }
        // Preserve original group provenance categories (DirectDiff/PartialDiff/SyntacticAst/etc.).
        for &cat in &slot.source_categories {
            preserved_prov.insert(cat);
        }

        implementation_bullets.push(SynthesisBullet {
            text: text.to_string(),
            group_ids: slot.group_ids.clone(),
            evidence_ids: slot_ev_ids,
        });
    }

    // Parse optional footers and reject fabricated BREAKING CHANGE footers.
    let plan_mentions_breaking = plan.slots.iter().any(|s| {
        let lower =
            format!("{} {}", s.purposes.join(" "), s.key_changes.join(" ")).to_ascii_lowercase();
        lower.contains("breaking")
            || lower.contains("incompatible")
            || lower.contains("removed public")
    });
    let mut footers = Vec::new();
    if let Some(fval) = obj.get("footers")
        && !fval.is_null()
    {
        let arr = fval.as_array().ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "invalid 'footers' field".to_string(),
            )
        })?;
        for item in arr {
            let fobj = item.as_object().ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    "footer entry must be an object".to_string(),
                )
            })?;
            let token = fobj
                .get("token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        GroupFailureKind::MalformedJson,
                        "footer missing 'token'".to_string(),
                    )
                })?;
            let value = fobj
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        GroupFailureKind::MalformedJson,
                        "footer missing 'value'".to_string(),
                    )
                })?;
            if (token.eq_ignore_ascii_case("BREAKING CHANGE")
                || token.eq_ignore_ascii_case("BREAKING-CHANGE"))
                && !breaking_flag
                && !plan_mentions_breaking
            {
                return Err((
                    GroupFailureKind::MalformedJson,
                    "rejected fabricated BREAKING CHANGE footer unsupported by synthesis plan"
                        .to_string(),
                ));
            }
            if let Some(allowed) = &rules.allowed_footer_tokens
                && !allowed.iter().any(|t| t == token)
            {
                return Err((
                    GroupFailureKind::MalformedJson,
                    format!("footer token '{token}' is not permitted by project rules"),
                ));
            }
            footers.push(CommitMessageFooter {
                token: token.to_string(),
                separator: ": ".to_string(),
                value: value.to_string(),
            });
        }
    }

    let quality_warnings = compute_synthesis_quality_warnings(
        &subject,
        &subject_for_quality_title,
        &overview,
        plan,
        &implementation_bullets,
        rules,
    );

    group_coverage.sort_by_key(|c| c.group_id);
    let covered_group_ids = plan.required_group_ids.clone();
    let preserved_provenance: Vec<EvidenceCategory> = preserved_prov.into_iter().collect();

    Ok(SynthesisOutput {
        subject,
        overview,
        group_coverage,
        implementation_bullets,
        footers,
        evidence_ids: all_evidence_ids,
        covered_group_ids,
        preserved_provenance,
        quality_warnings,
    })
}

/// Detect bullets that reference another slot's distinctive anchor without matching their own.
///
/// Only anchors unique to a single slot are treated as distinctive so shared names never trigger
/// false cross-slot warnings. Lexical matching does NOT prove semantic correctness.
pub fn detect_cross_slot_mismatches(
    plan: &SynthesisPlan,
    bullets: &[SynthesisBullet],
) -> Vec<CrossSlotMismatch> {
    let mut anchor_slot_counts: BTreeMap<String, usize> = BTreeMap::new();
    for slot in &plan.slots {
        let mut local_seen = BTreeSet::new();
        for anc in &slot.specificity_anchors {
            let k = anc.to_ascii_lowercase();
            if local_seen.insert(k.clone()) {
                *anchor_slot_counts.entry(k).or_insert(0) += 1;
            }
        }
    }

    let mut mismatches = Vec::new();
    for (slot, bullet) in plan.slots.iter().zip(bullets.iter()) {
        if bullet_matches_any_anchor(&bullet.text, &slot.specificity_anchors) {
            continue;
        }
        let bl = bullet.text.to_ascii_lowercase();
        let own_set: BTreeSet<String> = slot
            .specificity_anchors
            .iter()
            .map(|a| a.to_ascii_lowercase())
            .collect();
        'other: for other in &plan.slots {
            if other.slot_index == slot.slot_index {
                continue;
            }
            for anc in &other.specificity_anchors {
                let al = anc.to_ascii_lowercase();
                if own_set.contains(&al) {
                    continue;
                }
                if anchor_slot_counts.get(&al).copied().unwrap_or(0) != 1 {
                    continue;
                }
                if al.len() >= 6 && bl.contains(&al) {
                    mismatches.push(CrossSlotMismatch {
                        slot_index: slot.slot_index,
                        foreign_slot_index: other.slot_index,
                        foreign_anchor: anc.clone(),
                        assigned_anchors: slot
                            .specificity_anchors
                            .iter()
                            .take(2)
                            .cloned()
                            .collect(),
                    });
                    break 'other;
                }
            }
        }
    }
    mismatches
}

pub(in crate::hierarchical::service) fn compute_synthesis_quality_warnings(
    subject: &str,
    subject_for_quality_title: &str,
    overview: &str,
    plan: &SynthesisPlan,
    implementation_bullets: &[SynthesisBullet],
    rules: &CommitConventionRules,
) -> Vec<String> {
    // Quality warnings (honest — never silently rewriting model text).
    // NOTE: lexical anchor checks flag missing/misaligned details; they do NOT prove semantic correctness.
    let mut quality_warnings = Vec::new();
    let max_subj = rules.max_subject_chars.unwrap_or(72);
    if subject.chars().count() > max_subj {
        quality_warnings.push(format!(
            "subject length ({}) exceeds preferred limit ({max_subj})",
            subject.chars().count()
        ));
    }
    if let Some(msg) = crate::generation::validator::has_subject_repeats_type(subject) {
        quality_warnings.push(msg);
    }
    let ov_low = overview.to_ascii_lowercase();
    let subj_low = subject.to_ascii_lowercase();
    let title_low = subject_for_quality_title.to_ascii_lowercase();
    if ov_low == subj_low
        || ov_low == title_low
        || (!title_low.is_empty() && title_low.len() >= 16 && ov_low.contains(&title_low))
    {
        quality_warnings.push("overview repeats the commit subject/title verbatim".to_string());
    }
    let bullet_texts: Vec<String> = implementation_bullets
        .iter()
        .map(|b| b.text.clone())
        .collect();
    if crate::generation::validator::overview_concatenates_bullets(overview, &bullet_texts) {
        quality_warnings.push(
            "overview concatenates implementation bullets instead of summarizing overall purpose"
                .to_string(),
        );
    }
    let combined_low = format!(
        "{subject} {overview} {}",
        implementation_bullets
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    )
    .to_ascii_lowercase();
    if combined_low.contains("all tests pass")
        || combined_low.contains("tests passed")
        || combined_low.contains("verified with tests")
    {
        quality_warnings.push(
            "unsupported test-execution claim: staged diff evidence cannot verify tests ran"
                .to_string(),
        );
    }

    let mismatches = detect_cross_slot_mismatches(plan, implementation_bullets);
    let mismatched_slots: BTreeSet<usize> = mismatches.iter().map(|m| m.slot_index).collect();
    for m in &mismatches {
        let expected = if m.assigned_anchors.is_empty() {
            "assigned topic".to_string()
        } else {
            m.assigned_anchors.join(", ")
        };
        quality_warnings.push(format!(
            "slot #{} cross-slot anchor mismatch: uses '{}' from slot #{} (expected: {expected})",
            m.slot_index, m.foreign_anchor, m.foreign_slot_index
        ));
    }

    for (slot, b) in plan.slots.iter().zip(implementation_bullets.iter()) {
        let bl = b.text.to_ascii_lowercase();
        if crate::generation::validator::is_relationship_noise_line(&b.text) {
            quality_warnings.push(format!(
                "bullet leaks heuristic relationship metadata instead of describing a change: '{}'",
                b.text
            ));
        }
        if crate::generation::validator::is_generic_bullet_text(&b.text) {
            quality_warnings.push(format!("generic bullet detected: '{}'", b.text));
        }
        let stripped = b.text.trim().trim_matches('`');
        let is_path_only =
            !stripped.contains(' ') && (stripped.contains('/') || stripped.contains('.'));
        let topic_low = slot.topic_label.to_ascii_lowercase();
        if is_path_only || bl == topic_low {
            quality_warnings.push(format!("filename-only bullet detected: '{}'", b.text));
        }
        if !mismatched_slots.contains(&slot.slot_index)
            && !slot.specificity_anchors.is_empty()
            && !bullet_matches_any_anchor(&b.text, &slot.specificity_anchors)
        {
            quality_warnings.push(format!(
                "slot #{} bullet omits concrete anchors (expected one of: {})",
                slot.slot_index,
                slot.specificity_anchors
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if slot
            .purposes
            .first()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case(b.text.trim()))
            && !slot.specificity_anchors.is_empty()
            && !bullet_matches_any_anchor(&b.text, &slot.specificity_anchors)
        {
            quality_warnings.push(format!(
                "slot #{} bullet copies generic group purpose verbatim",
                slot.slot_index
            ));
        }
    }

    quality_warnings
}
