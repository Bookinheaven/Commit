//! Legacy (non-SynthesisPlan) synthesis schema and parser retained for compatibility.

use crate::analysis::EvidenceCategory;
use crate::generation::prompt::EvidenceCatalog;
use crate::generation::{CommitConventionRules, CommitMessageFooter};
use crate::hierarchical::model::{
    GroupFailureKind, SynthesisBullet, SynthesisCoverageLedger, SynthesisGroupCoverage,
    SynthesisOutput,
};
use crate::hierarchical::service::group_analysis::prioritized_evidence_ids;
use crate::hierarchical::service::helpers::strip_json_fence;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// from `ledger`, without increasing `Balanced`'s 384-token output allowance.
pub fn build_synthesis_schema(
    ledger: &SynthesisCoverageLedger,
    catalog: &EvidenceCatalog,
    rules: &CommitConventionRules,
) -> Value {
    let req_ids: Vec<usize> = ledger.required_group_ids.clone();
    let req_count = req_ids.len();
    let max_bullets: usize = if req_count <= 4 {
        4
    } else if req_count <= 10 {
        5
    } else {
        6
    };

    // Prioritize `summary:group#...` IDs in schema enum so synthesis stays compact and grounded.
    const MAX_EV_ENUM: usize = 48;
    let ev_ids: Vec<&str> = prioritized_evidence_ids(catalog)
        .into_iter()
        .filter(|(id, cat)| {
            *cat == EvidenceCategory::HierarchicalSummary
                || id.starts_with("summary:")
                || id.starts_with("cross_rel:")
                || req_count <= 4
        })
        .take(MAX_EV_ENUM)
        .map(|(id, _)| id)
        .collect();
    let ev_item = if !ev_ids.is_empty() {
        serde_json::json!({ "type": "string", "enum": ev_ids })
    } else {
        serde_json::json!({ "type": "string" })
    };

    let group_id_schema = if !req_ids.is_empty() {
        serde_json::json!({ "type": "integer", "enum": req_ids })
    } else {
        serde_json::json!({ "type": "integer", "minimum": 0 })
    };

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
            "description": "1 concise sentence explaining overall purpose & how groups connect (do NOT repeat title)"
        }),
    );
    properties.insert(
        "group_coverage".to_string(),
        serde_json::json!({
            "type": "array",
            "minItems": req_count,
            "maxItems": req_count,
            "description": "EXACTLY every required group_id once (e.g. [0,1,2,...]).",
            "items": group_id_schema
        }),
    );
    properties.insert(
        "implementation_bullets".to_string(),
        serde_json::json!({
            "type": "array",
            "minItems": 1,
            "maxItems": max_bullets,
            "description": "Concise bullets combining related groups so ALL required groups are covered.",
            "items": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Concise implementation change (<= 12 words, no leading '- ', not filename-only)"
                    },
                    "group_ids": {
                        "type": "array",
                        "minItems": 1,
                        "items": group_id_schema
                    },
                    "evidence_ids": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 2,
                        "items": ev_item
                    }
                },
                "required": ["text", "group_ids", "evidence_ids"],
                "additionalProperties": false
            }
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
    properties.insert(
        "evidence_ids".to_string(),
        serde_json::json!({
            "type": "array",
            "maxItems": 8,
            "items": ev_item
        }),
    );
    required.extend(["overview", "group_coverage", "implementation_bullets"]);

    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// Strictly parse and validate coverage-enforced synthesis JSON against `ledger` and `catalog`.
///
/// Rejects missing, duplicate, or unknown group IDs, empty bullets, unknown evidence references,
/// and fabricated `BREAKING CHANGE` footers. Preserves original group provenance categories.
pub fn parse_and_validate_synthesis(
    raw: &str,
    ledger: &SynthesisCoverageLedger,
    catalog: &EvidenceCatalog,
    rules: &CommitConventionRules,
) -> Result<SynthesisOutput, (GroupFailureKind, String)> {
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

    // Assemble subject from `{ type, scope?, breaking?, title|description }` OR legacy `subject`.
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

    // Validate `implementation_bullets`.
    let bullet_arr = obj
        .get("implementation_bullets")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "missing or invalid 'implementation_bullets'".to_string(),
            )
        })?;
    if bullet_arr.is_empty() {
        return Err((
            GroupFailureKind::MalformedJson,
            "'implementation_bullets' must not be empty".to_string(),
        ));
    }

    let required_set: BTreeSet<usize> = ledger.required_group_ids.iter().copied().collect();
    let ledger_by_id: BTreeMap<usize, &_> =
        ledger.entries.iter().map(|e| (e.group_id, e)).collect();

    let mut implementation_bullets = Vec::with_capacity(bullet_arr.len());
    let mut bullet_covered_groups = BTreeSet::new();
    let mut all_evidence_ids = Vec::new();
    let mut seen_ev = BTreeSet::new();
    let mut preserved_prov = BTreeSet::new();

    for (bidx, item) in bullet_arr.iter().enumerate() {
        let bobj = item.as_object().ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                format!("implementation_bullets[{bidx}] must be an object"),
            )
        })?;
        let text = bobj
            .get("text")
            .and_then(Value::as_str)
            .map(|s| {
                s.trim()
                    .trim_start_matches("- ")
                    .trim_start_matches("* ")
                    .trim()
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    format!("implementation_bullets[{bidx}].text must be non-empty"),
                )
            })?
            .to_string();

        let g_arr = bobj
            .get("group_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    format!("implementation_bullets[{bidx}].group_ids missing or invalid"),
                )
            })?;
        if g_arr.is_empty() {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("implementation_bullets[{bidx}].group_ids must not be empty"),
            ));
        }
        let mut gids = Vec::new();
        for gv in g_arr {
            let gid = gv.as_u64().ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    format!("non-integer group_id in implementation_bullets[{bidx}]"),
                )
            })? as usize;
            if !required_set.contains(&gid) {
                return Err((
                    GroupFailureKind::MalformedJson,
                    format!("unknown group_id {gid} in implementation_bullets[{bidx}]"),
                ));
            }
            if !gids.contains(&gid) {
                gids.push(gid);
            }
            bullet_covered_groups.insert(gid);
            if let Some(entry) = ledger_by_id.get(&gid) {
                for &cat in &entry.source_categories {
                    preserved_prov.insert(cat);
                }
            }
        }

        let e_arr = bobj
            .get("evidence_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                (
                    GroupFailureKind::MalformedJson,
                    format!("implementation_bullets[{bidx}].evidence_ids missing or invalid"),
                )
            })?;
        if e_arr.is_empty() {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("implementation_bullets[{bidx}].evidence_ids must not be empty"),
            ));
        }
        let mut eids = Vec::new();
        for ev in e_arr {
            let eid = ev
                .as_str()
                .ok_or_else(|| {
                    (
                        GroupFailureKind::MalformedJson,
                        format!("non-string evidence_id in implementation_bullets[{bidx}]"),
                    )
                })?
                .trim();
            let Some(cat) = catalog.lookup(eid) else {
                return Err((
                    GroupFailureKind::InvalidEvidenceReference,
                    format!("unknown evidence reference '{eid}' in implementation_bullets[{bidx}]"),
                ));
            };
            preserved_prov.insert(cat);
            if !eids.iter().any(|x| x == eid) {
                eids.push(eid.to_string());
            }
            if seen_ev.insert(eid.to_string()) {
                all_evidence_ids.push(eid.to_string());
            }
        }

        implementation_bullets.push(SynthesisBullet {
            text,
            group_ids: gids,
            evidence_ids: eids,
        });
    }

    // Validate optional top-level `evidence_ids` and merge cleanly.
    if let Some(ev_top) = obj.get("evidence_ids")
        && !ev_top.is_null()
    {
        let arr = ev_top.as_array().ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "invalid top-level 'evidence_ids'".to_string(),
            )
        })?;
        for ev in arr {
            let eid = ev
                .as_str()
                .ok_or_else(|| {
                    (
                        GroupFailureKind::MalformedJson,
                        "non-string top-level evidence_id".to_string(),
                    )
                })?
                .trim();
            let Some(cat) = catalog.lookup(eid) else {
                return Err((
                    GroupFailureKind::InvalidEvidenceReference,
                    format!("unknown evidence reference '{eid}' in synthesis evidence_ids"),
                ));
            };
            preserved_prov.insert(cat);
            if seen_ev.insert(eid.to_string()) {
                all_evidence_ids.push(eid.to_string());
            }
        }
    }

    // Validate EXACT 1:1 `group_coverage` against `ledger.required_group_ids`.
    let cov_arr = obj
        .get("group_coverage")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            (
                GroupFailureKind::MalformedJson,
                "missing or invalid 'group_coverage'".to_string(),
            )
        })?;
    let mut group_coverage = Vec::with_capacity(cov_arr.len());
    let mut seen_groups = BTreeSet::new();
    for (cidx, item) in cov_arr.iter().enumerate() {
        let (gid, bullet_index) = if let Some(n) = item.as_u64() {
            (n as usize, None)
        } else if let Some(cobj) = item.as_object() {
            let g = cobj
                .get("group_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    (
                        GroupFailureKind::MalformedJson,
                        format!("missing or non-integer group_id in group_coverage[{cidx}]"),
                    )
                })? as usize;
            let bi = match cobj.get("bullet_index") {
                Some(v) if !v.is_null() => {
                    let b = v.as_u64().ok_or_else(|| {
                        (
                            GroupFailureKind::MalformedJson,
                            format!("invalid bullet_index in group_coverage[{cidx}]"),
                        )
                    })? as usize;
                    if b >= implementation_bullets.len() {
                        return Err((
                            GroupFailureKind::MalformedJson,
                            format!(
                                "group_coverage[{cidx}] references out-of-range bullet_index {b} (count={})",
                                implementation_bullets.len()
                            ),
                        ));
                    }
                    Some(b)
                }
                _ => None,
            };
            (g, bi)
        } else {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("group_coverage[{cidx}] must be an integer group ID or object"),
            ));
        };
        if !required_set.contains(&gid) {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("unknown group_id {gid} in group_coverage"),
            ));
        }
        if !seen_groups.insert(gid) {
            return Err((
                GroupFailureKind::MalformedJson,
                format!("duplicate group_id {gid} in group_coverage"),
            ));
        }
        let resolved_bi = bullet_index.or_else(|| {
            implementation_bullets
                .iter()
                .position(|b| b.group_ids.contains(&gid))
        });
        group_coverage.push(SynthesisGroupCoverage {
            group_id: gid,
            bullet_index: resolved_bi,
        });
    }

    let missing_from_cov: Vec<usize> = required_set.difference(&seen_groups).copied().collect();
    if !missing_from_cov.is_empty() {
        return Err((
            GroupFailureKind::MalformedJson,
            format!("incomplete group_coverage: missing required group ID(s) {missing_from_cov:?}"),
        ));
    }
    let missing_from_bullets: Vec<usize> = required_set
        .difference(&bullet_covered_groups)
        .copied()
        .collect();
    if !missing_from_bullets.is_empty() {
        return Err((
            GroupFailureKind::MalformedJson,
            format!(
                "incomplete bullet coverage: required group ID(s) {missing_from_bullets:?} not referenced by any implementation bullet"
            ),
        ));
    }

    // Parse optional footers and reject fabricated BREAKING CHANGE footers.
    let ledger_mentions_breaking = ledger.entries.iter().any(|e| {
        let lower = format!("{} {}", e.group_purpose, e.key_changes.join(" ")).to_ascii_lowercase();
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
            if token.eq_ignore_ascii_case("BREAKING CHANGE")
                && !breaking_flag
                && !ledger_mentions_breaking
            {
                return Err((
                    GroupFailureKind::MalformedJson,
                    "rejected fabricated BREAKING CHANGE footer unsupported by group summaries"
                        .to_string(),
                ));
            }
            footers.push(CommitMessageFooter {
                token: token.to_string(),
                separator: ": ".to_string(),
                value: value.to_string(),
            });
        }
    }

    // Quality checks (honest warnings — never silently rewriting output).
    let mut quality_warnings = Vec::new();
    let max_subj = rules.max_subject_chars.unwrap_or(72);
    if subject.chars().count() > max_subj {
        quality_warnings.push(format!(
            "subject length ({}) exceeds preferred limit ({max_subj})",
            subject.chars().count()
        ));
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
    const GENERIC_PHRASES: &[&str] = &[
        "updated various components",
        "various updates",
        "misc changes",
        "minor updates",
        "updated multiple files",
        "general improvements",
    ];
    for b in &implementation_bullets {
        let bl = b.text.to_ascii_lowercase();
        if GENERIC_PHRASES.iter().any(|p| bl.contains(p)) {
            quality_warnings.push(format!("generic bullet detected: '{}'", b.text));
        }
        let stripped = b.text.trim().trim_matches('`');
        if !stripped.contains(' ') && (stripped.contains('/') || stripped.contains('.')) {
            quality_warnings.push(format!("filename-only bullet detected: '{}'", b.text));
        }
    }

    // Sort `group_coverage` deterministically by `group_id`.
    group_coverage.sort_by_key(|c| c.group_id);
    let covered_group_ids: Vec<usize> = seen_groups.into_iter().collect();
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
