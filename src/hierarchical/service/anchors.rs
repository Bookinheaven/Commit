//! Grounded specificity anchor extraction strictly from changed AST symbols and backtick tokens.

use std::collections::BTreeSet;

/// Extract grounded concrete symbol anchors strictly from **changed** AST hunk associations.
///
/// Never includes unchanged symbols merely to populate the anchor list.
pub fn extract_changed_symbol_anchors(
    analysis: &crate::analysis::StructuralAnalysis,
    max_anchors: usize,
) -> Vec<String> {
    const GENERIC_NAMES: &[&str] = &[
        "new", "get", "set", "fmt", "run", "main", "len", "test", "ok", "err", "from", "into",
        "clone", "default", "drop", "render", "init", "load", "save", "read", "write",
    ];
    let mut seen = BTreeSet::new();
    let mut scored: Vec<(usize, String)> = Vec::new();
    for file in &analysis.files {
        for assoc in &file.hunk_associations {
            let name = assoc.symbol_name.trim();
            if name.len() < 4 || GENERIC_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            if seen.insert(name.to_string()) {
                // Prefer distinctive snake_case / CamelCase implementation names over short tokens.
                let score = name.len()
                    + if name.contains('_') { 6 } else { 0 }
                    + if name.chars().any(|c| c.is_ascii_uppercase()) {
                        4
                    } else {
                        0
                    };
                scored.push((score, name.to_string()));
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(max_anchors)
        .map(|(_, n)| n)
        .collect()
}

pub(super) fn extract_backtick_anchors(changes: &[String], max_anchors: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for line in changes {
        let mut rest = line.as_str();
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else {
                break;
            };
            let token = after[..end].trim();
            rest = &after[end + 1..];
            if token.len() >= 4
                && token.len() <= 40
                && !token.contains(' ')
                && !token.ends_with(".rs")
                && !token.contains('/')
                && seen.insert(token.to_string())
            {
                out.push(token.to_string());
                if out.len() >= max_anchors {
                    return out;
                }
            }
        }
    }
    out
}

pub(super) fn merge_specificity_anchors(
    ast_anchors: &[String],
    changes: &[String],
    max_anchors: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for a in ast_anchors
        .iter()
        .cloned()
        .chain(extract_backtick_anchors(changes, max_anchors))
    {
        if seen.insert(a.to_ascii_lowercase()) {
            out.push(a);
            if out.len() >= max_anchors {
                break;
            }
        }
    }
    out
}

pub(super) fn bullet_matches_any_anchor(bullet_text: &str, anchors: &[String]) -> bool {
    let bl = bullet_text.to_ascii_lowercase();
    anchors.iter().any(|anc| {
        let al = anc.to_ascii_lowercase();
        if bl.contains(&al) {
            return true;
        }
        // Also match distinctive underscore/camel sub-tokens (e.g. "manifest_summary" <-> "manifest summary").
        let spaced = al.replace('_', " ");
        spaced.len() >= 8 && bl.contains(&spaced)
    })
}
