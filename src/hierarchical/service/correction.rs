//! Bounded subject correction, slot correction, synthesis revision, and strict non-regression checks.
//!
//! Never re-runs unit analysis; every attempted correction is accepted only if it strictly
//! resolves defects without introducing validation errors or blocking quality warnings.

use super::helpers::map_synthesis_warning_code;
use super::synthesis::{
    compute_synthesis_quality_warnings, format_isolated_slot_block, is_primary_slot_topic,
};
use crate::generation::prompt::EvidenceCatalog;
use crate::generation::{
    CommitConventionRules, CommitMessage, CommitMessageBody, ValidationWarning,
    validate_candidate_with_style,
};
use crate::git::RepositorySnapshot;
use crate::hierarchical::model::{
    CrossSlotMismatch, SynthesisBullet, SynthesisOutput, SynthesisPlan,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;

pub(super) fn is_strict_non_regression(
    original: &SynthesisOutput,
    candidate: &SynthesisOutput,
    validation_pkg: &crate::context::ContextPackage,
    catalog: &EvidenceCatalog,
    resolved_scope: Option<&str>,
    rules: &CommitConventionRules,
    style: crate::generation::MessageStyle,
) -> bool {
    let validate_one =
        |out: &SynthesisOutput| {
            let mut body = CommitMessageBody {
                paragraphs: vec![
                    out.overview.clone(),
                    out.implementation_bullets
                        .iter()
                        .map(|b| format!("- {}", b.text))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ],
            };
            if let Some(max_b) = rules.max_body_line_chars {
                body.wrap_lines(max_b);
            }
            let msg = CommitMessage {
                subject: crate::generation::scope::apply_deterministic_scope(
                    &out.subject,
                    resolved_scope,
                    rules,
                ),
                body: Some(body),
                footers: out.footers.clone(),
            };
            let (_, mut val) = validate_candidate_with_style(
                &msg,
                &out.evidence_ids,
                catalog,
                rules,
                validation_pkg,
                style,
            );
            for qw in &out.quality_warnings {
                let code = map_synthesis_warning_code(qw);
                if !val.warnings.iter().any(|w| {
                    w.message == *qw || (w.code == code && code != "synthesis_quality_note")
                }) {
                    val.warnings.push(ValidationWarning {
                        code,
                        field: if code.starts_with("subject") {
                            "subject"
                        } else {
                            "body"
                        },
                        message: qw.clone(),
                    });
                }
            }
            val
        };

    let orig_val = validate_one(original);
    let cand_val = validate_one(candidate);

    // Never accept an Invalid rewrite (e.g. duplicate_type_prefix, invalid_scope, etc.).
    if cand_val.status == crate::generation::ValidationStatus::Invalid {
        return false;
    }
    // Never introduce a NEW blocking warning code that was absent before.
    let orig_codes: BTreeSet<&str> = orig_val
        .quality_gate_blocking_warnings()
        .into_iter()
        .map(|w| w.code)
        .collect();
    let cand_blocking = cand_val.quality_gate_blocking_warnings();
    if cand_blocking.iter().any(|w| !orig_codes.contains(w.code)) {
        return false;
    }
    cand_blocking.len() <= orig_val.quality_gate_blocking_warnings().len()
}

/// Extract subject-specific defects (`subject_repeats_type` and `subject_length_preference`).
pub(super) fn synthesis_subject_defects(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .filter(|w| {
            w.contains("repeats commit type")
                || w.contains("redundantly says 'new feature'")
                || w.contains("subject length (")
        })
        .cloned()
        .collect()
}

/// Compact JSON Schema for targeted subject-only correction (`{"title": "..."}`).
pub fn build_subject_correction_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "description": "Concise lowercase imperative phrase (3-7 words, <= 55 chars, no type prefix, no repeated type verb, no period)"
            }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

#[cfg(test)]
#[allow(dead_code)]
pub(super) fn build_subject_correction_prompt(
    plan: &SynthesisPlan,
    original: &SynthesisOutput,
    defects: &[String],
    rules: &CommitConventionRules,
) -> (String, String, String, bool) {
    build_subject_correction_prompt_with_scope_len(plan, original, defects, rules, 0)
}

pub(super) fn build_subject_correction_prompt_with_scope_len(
    plan: &SynthesisPlan,
    original: &SynthesisOutput,
    defects: &[String],
    rules: &CommitConventionRules,
    scope_overhead_chars: usize,
) -> (String, String, String, bool) {
    let (cc_type, cc_bang) = if let Some((prefix, _)) = original.subject.split_once(':') {
        let bang = prefix.trim_end().ends_with('!');
        let ty = prefix
            .split_once('(')
            .map(|(t, _)| t)
            .unwrap_or(prefix)
            .trim_end_matches('!')
            .trim()
            .to_string();
        (ty, bang)
    } else {
        ("chore".to_string(), false)
    };
    let max_subj = rules.max_subject_chars.unwrap_or(72);
    let prefix_len = cc_type.chars().count() + scope_overhead_chars + usize::from(cc_bang) + 2; // "<type>[(scope)][!]: "
    let max_title = max_subj.saturating_sub(prefix_len).clamp(24, 60);

    let system = [
        "Rewrite ONLY the Conventional Commit `title` (the part after `<type>: `).".to_string(),
        "RULES (mandatory):".to_string(),
        format!("- Keep commit type `{cc_type}` — do NOT emit `{cc_type}:` or any scope in `title`."),
        format!("- Start with a lowercase imperative verb (e.g. `add`, `fix`, `remove`, `tighten`, `enforce`, `extract`, `simplify`) — NEVER repeat `{cc_type}` (no `{cc_type}: {cc_type}...`), and NEVER write 'new feature'."),
        format!("- Keep `title` concrete and <= {max_title} chars (3-8 words), NO trailing period, NO list of filenames."),
        "- Prefer describing the PRIMARY implementation change from the slots below; do NOT invent intent.".to_string(),
        "- Avoid vague standalone words (`improve`, `enhance`, `update`, `optimize`, `changes`, `new features`).".to_string(),
        "- Respond with JSON ONLY: {\"title\": \"<rewritten title>\"}.".to_string(),
    ]
    .join("\n");

    let mut user = String::new();
    let _ = writeln!(user, "=== ORIGINAL SUBJECT ===");
    let _ = writeln!(user, "{}", original.subject);
    let _ = writeln!(user, "commit_type: {cc_type}");
    let _ = writeln!(user, "max_title_chars: {max_title}");
    let _ = writeln!(user);
    let _ = writeln!(user, "=== DEFECTS TO FIX ===");
    for d in defects {
        let _ = writeln!(user, "- {d}");
    }
    let _ = writeln!(user);
    let _ = writeln!(user, "=== OVERVIEW (UNCHANGED BODY CONTEXT) ===");
    let _ = writeln!(user, "{}", original.overview);
    let _ = writeln!(user);
    let _ = writeln!(user, "=== PRIMARY IMPLEMENTATION SUMMARIES ===");
    let mut emitted_primary = 0usize;
    for slot in &plan.slots {
        if !is_primary_slot_topic(&slot.topic_label) {
            continue;
        }
        let purpose = slot.purposes.first().map(String::as_str).unwrap_or("");
        let anchors: Vec<&str> = slot
            .specificity_anchors
            .iter()
            .take(2)
            .map(String::as_str)
            .collect();
        if anchors.is_empty() {
            let _ = writeln!(user, "- {}: {}", slot.topic_label, purpose.trim());
        } else {
            let _ = writeln!(
                user,
                "- {}: {} [{}]",
                slot.topic_label,
                purpose.trim(),
                anchors.join(", ")
            );
        }
        emitted_primary += 1;
        if emitted_primary >= 8 {
            break;
        }
    }
    (system, user, cc_type, cc_bang)
}

/// Strictly parse and accept a targeted subject-only correction ONLY when it resolves
/// subject defects without introducing new blocking defects or generic placeholders.
#[allow(clippy::too_many_arguments)]
pub fn validate_subject_correction(
    raw: &str,
    original_subject: &str,
    cc_type: &str,
    cc_bang: bool,
    overview: &str,
    plan: &SynthesisPlan,
    bullets: &[SynthesisBullet],
    rules: &CommitConventionRules,
    original_warnings: &[String],
) -> Result<(String, Vec<String>), String> {
    let val: Value = serde_json::from_str(raw.trim()).map_err(|e| format!("invalid JSON: {e}"))?;
    let title = val
        .as_object()
        .and_then(|o| o.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing or empty 'title'".to_string())?;
    if title.contains('\n') || title.contains('\r') {
        return Err("multiline title rejected".to_string());
    }
    let clean_title = title.trim_end_matches('.').trim();
    if let Some((before_colon, _)) = clean_title.split_once(':') {
        let head = before_colon.trim();
        let looks_like_type_prefix = head.eq_ignore_ascii_case(cc_type)
            || rules
                .allowed_types
                .iter()
                .any(|t| t.eq_ignore_ascii_case(head))
            || head
                .split_once('(')
                .is_some_and(|(t, rest)| rest.ends_with(')') && !t.is_empty());
        if looks_like_type_prefix {
            return Err("title must not repeat type prefix".to_string());
        }
    }
    let lower = clean_title.to_ascii_lowercase();
    let word_count = clean_title.split_whitespace().count();
    if word_count < 2 || clean_title.chars().count() < 10 {
        return Err("rewritten title is too short/vague".to_string());
    }
    const BANNED_EXACT: &[&str] = &[
        "update code",
        "update files",
        "update changes",
        "fix bug",
        "fix issue",
        "refactor code",
        "general improvements",
        "various changes",
    ];
    if BANNED_EXACT.contains(&lower.as_str()) {
        return Err(format!("rewritten title '{clean_title}' is too generic"));
    }
    let first_word = clean_title.split_whitespace().next().unwrap_or("");
    if first_word.eq_ignore_ascii_case(cc_type) {
        return Err(format!(
            "rewritten title still repeats commit type '{cc_type}'"
        ));
    }
    if cc_type.eq_ignore_ascii_case("feat") && lower.contains("new feature") {
        return Err("rewritten feat title still says 'new feature'".to_string());
    }

    let bang = if cc_bang { "!" } else { "" };
    let new_subject = format!("{cc_type}{bang}: {clean_title}");
    let max_subj = rules.max_subject_chars.unwrap_or(72);
    let orig_too_long = original_subject.chars().count() > max_subj;
    if orig_too_long && new_subject.chars().count() >= original_subject.chars().count() {
        return Err(format!(
            "rewritten subject ({} chars) did not shorten original ({} chars)",
            new_subject.chars().count(),
            original_subject.chars().count()
        ));
    }

    let new_warnings = compute_synthesis_quality_warnings(
        &new_subject,
        clean_title,
        overview,
        plan,
        bullets,
        rules,
    );
    let new_defects = synthesis_subject_defects(&new_warnings);
    if new_defects
        .iter()
        .any(|w| w.contains("repeats commit type") || w.contains("redundantly says 'new feature'"))
    {
        return Err("subject_repeats_type not resolved".to_string());
    }
    // Reject if ANY new non-subject blocking defect (e.g., overview repeating new title) appeared.
    let non_subject_only = |list: &[String]| -> usize {
        list.iter()
            .filter(|w| {
                w.contains("overview concatenates implementation bullets")
                    || w.contains("overview repeats the commit subject/title")
                    || w.contains("generic bullet detected")
                    || w.contains("copies generic group purpose verbatim")
            })
            .count()
    };
    if non_subject_only(&new_warnings) > non_subject_only(original_warnings) {
        return Err("correction introduced a new blocking warning".to_string());
    }

    Ok((new_subject, new_warnings))
}

/// Return deterministic, reliable synthesis-quality defects that justify ONE bounded
/// final-synthesis revision (excluding advisory formatting/synonym hints).
pub(super) fn synthesis_revision_defects(warnings: &[String]) -> Vec<String> {
    warnings
        .iter()
        .filter(|w| {
            w.contains("repeats commit type")
                || w.contains("redundantly says 'new feature'")
                || w.contains("overview concatenates implementation bullets")
                || w.contains("overview repeats the commit subject/title")
                || w.contains("generic bullet detected")
                || w.contains("copies generic group purpose verbatim")
                || w.contains("relationship metadata")
        })
        .cloned()
        .collect()
}

pub(super) fn build_synthesis_revision_prompt(
    snapshot: &RepositorySnapshot,
    plan: &SynthesisPlan,
    original: &SynthesisOutput,
    defects: &[String],
    rules: &CommitConventionRules,
) -> (String, String) {
    let slot_count = plan.slots.len();
    let is_cc = rules.convention == crate::generation::CommitConvention::ConventionalCommits;
    let hdr = if is_cc {
        "\"type\": \"<allowed_type>\", \"title\": \"<3-7 word imperative phrase, <= 55 chars, no period>\""
    } else {
        "\"subject\": \"<single line <= 72 chars>\""
    };
    let system = [
        "Revise the previous commit-message synthesis JSON to fix ONLY the listed quality defects.".to_string(),
        "Keep ALL facts grounded strictly in the SLOT blocks below. Do NOT invent changes, tests run, or BREAKING CHANGE footers.".to_string(),
        format!("Return EXACTLY {slot_count} concrete strings in `bullet_texts`, one per SLOT 0..SLOT {} in exact order.", slot_count.saturating_sub(1)),
        "FIXES REQUIRED:".to_string(),
        "- NEVER repeat the commit `type` as the first verb of `title` (e.g. write `refactor: simplify parser` not `refactor: Refactor parser`).".to_string(),
        "- `overview` must be ONE concise sentence explaining the primary theme across [PRIMARY] slots — NEVER concatenate or list individual bullets.".to_string(),
        "- Replace every generic phrase ('updated tests', 'enhancements to ...', 'updated components') with the specific function/struct/flag/behavior from that slot's Anchors/Details.".to_string(),
        format!("Respond with JSON ONLY: {{{hdr}, \"overview\": \"...\", \"bullet_texts\": [\"<slot 0>\", ...]}}."),
    ]
    .join("\n");

    let mut user = String::new();
    let _ = writeln!(user, "=== DEFECTS TO FIX ===");
    for d in defects {
        let _ = writeln!(user, "- {d}");
    }
    let _ = writeln!(user);
    let _ = writeln!(user, "=== PREVIOUS SYNTHESIS (REVISE) ===");
    let _ = writeln!(user, "subject: {}", original.subject);
    let _ = writeln!(user, "overview: {}", original.overview);
    for (i, b) in original.implementation_bullets.iter().enumerate() {
        let _ = writeln!(user, "bullet[{i}]: {}", b.text);
    }
    let _ = writeln!(user);
    let _ = writeln!(
        user,
        "=== SLOT EVIDENCE ({} files, +{}/-{}) ===",
        snapshot.manifest.entries.len(),
        snapshot.manifest.total_additions,
        snapshot.manifest.total_deletions
    );
    for slot in &plan.slots {
        user.push_str(&format_isolated_slot_block(slot));
        user.push('\n');
    }
    (system, user)
}

/// Build the compact JSON Schema for a bounded 1-shot slot-correction request.
pub fn build_slot_correction_schema(affected_indices: &[usize]) -> Value {
    let count = affected_indices.len();
    serde_json::json!({
        "type": "object",
        "properties": {
            "fixes": {
                "type": "array",
                "minItems": count,
                "maxItems": count,
                "items": {
                    "type": "object",
                    "properties": {
                        "slot_index": { "type": "integer", "enum": affected_indices },
                        "text": { "type": "string" }
                    },
                    "required": ["slot_index", "text"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["fixes"],
        "additionalProperties": false
    })
}

#[allow(dead_code)]
pub(super) fn build_slot_correction_prompt(
    plan: &SynthesisPlan,
    mismatches: &[CrossSlotMismatch],
    original: &SynthesisOutput,
) -> (String, String) {
    let system = [
        "Fix ONLY the misaligned commit-message bullets listed below.".to_string(),
        "Each fix MUST describe ONLY its assigned SLOT using that slot's Topic/Anchors/Details.".to_string(),
        "NEVER borrow identifiers from another slot. Respond with JSON ONLY: {\"fixes\": [{\"slot_index\": N, \"text\": \"...\"}]}.".to_string(),
    ]
    .join("\n");

    let mut user = String::new();
    let _ = writeln!(user, "=== ALIGNMENT ERRORS TO FIX ===");
    for m in mismatches {
        let prev = original
            .implementation_bullets
            .get(m.slot_index)
            .map(|b| b.text.as_str())
            .unwrap_or("");
        let _ = writeln!(
            user,
            "SLOT {} error: bullet '{}' wrongly used '{}' from SLOT {}.",
            m.slot_index, prev, m.foreign_anchor, m.foreign_slot_index
        );
        if let Some(slot) = plan.slots.get(m.slot_index) {
            user.push_str(&format_isolated_slot_block(slot));
        }
        user.push('\n');
    }
    (system, user)
}

/// Strictly parse bounded 1-shot slot correction JSON ensuring exact coverage of `affected_indices`.
pub fn parse_slot_correction_fixes(
    raw: &str,
    affected_indices: &[usize],
) -> Result<Vec<(usize, String)>, String> {
    let val: Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("malformed correction JSON: {e}"))?;
    let arr = val
        .get("fixes")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing 'fixes' array".to_string())?;
    if arr.len() != affected_indices.len() {
        return Err(format!(
            "expected {} fixes, got {}",
            affected_indices.len(),
            arr.len()
        ));
    }
    let allowed: BTreeSet<usize> = affected_indices.iter().copied().collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "fix entry must be an object".to_string())?;
        let idx = obj
            .get("slot_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| "missing 'slot_index'".to_string())? as usize;
        if !allowed.contains(&idx) || !seen.insert(idx) {
            return Err(format!("invalid or duplicate slot_index {idx} in fixes"));
        }
        let text = obj
            .get("text")
            .and_then(Value::as_str)
            .map(|s| {
                s.trim()
                    .trim_start_matches("- ")
                    .trim_start_matches("* ")
                    .trim()
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("empty fix text for slot_index {idx}"))?
            .to_string();
        out.push((idx, text));
    }
    Ok(out)
}

/// Build strict JSON Schema for ONE bounded slot-ID-keyed correction chunk.
pub fn build_slot_id_correction_schema(expected_slot_ids: &[String]) -> Value {
    let n = expected_slot_ids.len();
    serde_json::json!({
        "type": "object",
        "properties": {
            "results": {
                "type": "array",
                "minItems": n,
                "maxItems": n,
                "items": {
                    "type": "object",
                    "properties": {
                        "slot_id": {
                            "type": "string",
                            "enum": expected_slot_ids,
                            "description": "Exact stable slot_id requiring correction"
                        },
                        "bullet": {
                            "type": "string",
                            "description": "Corrected concrete bullet grounded strictly in this slot (<= 11 words, no leading '- ')"
                        }
                    },
                    "required": ["slot_id", "bullet"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["results"],
        "additionalProperties": false
    })
}

/// Build prompt for ONE bounded slot-ID-keyed correction chunk containing only
/// the target slot evidence, previous bullet, and specific mismatch reason.
pub(super) fn build_slot_id_correction_prompt(
    plan: &SynthesisPlan,
    chunk: &[CrossSlotMismatch],
    original: &SynthesisOutput,
) -> (String, String) {
    let ids: Vec<String> = chunk
        .iter()
        .filter_map(|m| plan.slots.get(m.slot_index))
        .map(crate::hierarchical::model::SynthesisSlot::effective_slot_id)
        .collect();
    let system = [
        "Fix ONLY the misaligned commit-message bullets listed below.".to_string(),
        format!(
            "Return JSON ONLY: {{\"results\": [{{\"slot_id\": \"<exact id>\", \"bullet\": \"...\"}}, ...]}} with EXACTLY {} entries.",
            ids.len()
        ),
        "Copy each `slot_id` EXACTLY. Never invent, duplicate, or omit any `slot_id`.".to_string(),
        "Each `bullet` MUST describe ONLY its matching slot using that slot's own Topic/Anchors/Details. NEVER borrow identifiers from another slot.".to_string(),
    ]
    .join("\n");

    let mut user = String::new();
    let _ = writeln!(user, "correction_slot_count: {}", ids.len());
    let _ = writeln!(user, "required_slot_ids: {}", ids.join(", "));
    let _ = writeln!(user);
    for m in chunk {
        let Some(slot) = plan.slots.get(m.slot_index) else {
            continue;
        };
        let sid = slot.effective_slot_id();
        let prev = original
            .implementation_bullets
            .get(m.slot_index)
            .map(|b| b.text.as_str())
            .unwrap_or("");
        let _ = writeln!(
            user,
            "[SLOT_ID: {sid}] error: bullet '{prev}' wrongly used '{}' from another slot",
            m.foreign_anchor
        );
        user.push_str(&format_isolated_slot_block(slot));
        user.push('\n');
    }
    (system, user)
}

/// Strictly parse a bounded slot-ID-keyed correction response enforcing exact set equality.
pub fn parse_slot_id_correction_results(
    raw: &str,
    expected_slot_ids: &[String],
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let trimmed = super::helpers::strip_json_fence(raw.trim());
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("malformed correction JSON: {e}"))?;
    let arr = val
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing 'results' array in correction response".to_string())?;
    let expected: BTreeSet<&str> = expected_slot_ids.iter().map(String::as_str).collect();
    let mut out = std::collections::BTreeMap::new();
    for (i, item) in arr.iter().enumerate() {
        let obj = item
            .as_object()
            .ok_or_else(|| format!("correction results[{i}] must be an object"))?;
        let sid = obj
            .get("slot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("missing 'slot_id' at correction results[{i}]"))?;
        if !expected.contains(sid) {
            return Err(format!("unknown slot_id '{sid}' in correction response"));
        }
        if out.contains_key(sid) {
            return Err(format!("duplicate slot_id '{sid}' in correction response"));
        }
        let bullet = obj
            .get("bullet")
            .and_then(Value::as_str)
            .map(|s| {
                s.trim()
                    .trim_start_matches("- ")
                    .trim_start_matches("* ")
                    .trim()
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("empty bullet for slot_id '{sid}' in correction response"))?;
        out.insert(sid.to_string(), bullet.to_string());
    }
    let missing: Vec<&str> = expected_slot_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !out.contains_key(*id))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "missing slot_id(s) in correction response: {}",
            missing.join(", ")
        ));
    }
    Ok(out)
}
