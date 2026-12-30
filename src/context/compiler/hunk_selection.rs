//! Diff-hunk meaningfulness scoring, coverage-preserving ranking, and partial-hunk construction.

use crate::analysis::EvidenceCategory;
use crate::context::budget::TokenEstimator;
use crate::context::model::{EvidencePriority, OmittedLineSlice, SelectedDiffLine, SelectedHunk};
use crate::context::renderer::file_content_rank;
use crate::diff::{DiffHunk, DiffLineKind, LineRange, ParsedFileDiff};
use crate::git::{FileStatus, RepoPath};
use std::collections::{BTreeMap, BTreeSet};

use super::budget_trim::{
    approx_tokens_for_bytes_len, rendered_diff_line_bytes, rendered_diff_line_tokens,
};
use super::candidates::HunkCandidate;
use super::manifest::{file_dir_key, is_config_or_migration};

pub(super) fn build_numbered_lines(hunk: &DiffHunk) -> Vec<SelectedDiffLine> {
    let mut old_line = hunk.old_range.start;
    let mut new_line = hunk.new_range.start;
    let mut out = Vec::with_capacity(hunk.lines.len());

    for (idx, line) in hunk.lines.iter().enumerate() {
        let (old_no, new_no) = match line.kind {
            DiffLineKind::Context => {
                let pair = (Some(old_line), Some(new_line));
                old_line += 1;
                new_line += 1;
                pair
            }
            DiffLineKind::Removed => {
                let pair = (Some(old_line), None);
                old_line += 1;
                pair
            }
            DiffLineKind::Added => {
                let pair = (None, Some(new_line));
                new_line += 1;
                pair
            }
            DiffLineKind::NoNewlineMarker => (None, None),
        };
        let has_non_utf8 = std::str::from_utf8(&line.bytes).is_err();
        out.push(SelectedDiffLine {
            original_line_index: idx,
            kind: line.kind,
            old_line_no: old_no,
            new_line_no: new_no,
            bytes: line.bytes.clone(),
            has_non_utf8,
        });
    }
    out
}

pub(super) fn build_complete_selected_hunk(
    fp: &crate::git::SnapshotFingerprint,
    hunk: &DiffHunk,
) -> SelectedHunk {
    let lines = build_numbered_lines(hunk);
    let total = lines.len();
    SelectedHunk {
        snapshot_fingerprint: fp.clone(),
        file_path: hunk.provenance.file_path.clone(),
        hunk_index: hunk.provenance.hunk_index,
        header: hunk.header.clone(),
        original_old_range: hunk.old_range,
        original_new_range: hunk.new_range,
        included_old_range: hunk.old_range,
        included_new_range: hunk.new_range,
        original_line_count: total,
        included_line_count: total,
        is_partial: false,
        omitted_ranges: Vec::new(),
        lines,
        evidence_category: EvidenceCategory::DirectDiff,
    }
}

pub(super) fn rank_hunk_candidates_for_coverage(
    candidates: &mut Vec<HunkCandidate<'_>>,
    file_diffs: &BTreeMap<&RepoPath, &ParsedFileDiff>,
    paired_test_files: &BTreeSet<RepoPath>,
    changed_sym_counts: &BTreeMap<RepoPath, (usize, bool)>,
) {
    let mut buckets: BTreeMap<(EvidencePriority, u8, String), Vec<HunkCandidate<'_>>> =
        BTreeMap::new();
    for cand in candidates.drain(..) {
        let sel_tier =
            crate::context::renderer::path_evidence_selection_tier(&cand.file_path.display_lossy());
        let key = (cand.priority, sel_tier, file_dir_key(&cand.file_path));
        buckets.entry(key).or_default().push(cand);
    }

    let mut tier_dirs: BTreeMap<(EvidencePriority, u8), Vec<Vec<HunkCandidate<'_>>>> =
        BTreeMap::new();
    for ((prio, tier, _dir), mut list) in buckets {
        list.sort_by(|a, b| {
            let impact = |c: &HunkCandidate<'_>| {
                let is_doc = file_content_rank(&c.file_path) == 1;
                let fd = file_diffs.get(&c.file_path);
                let del_or_ren = fd.is_some_and(|f| {
                    matches!(f.change.status, FileStatus::Deleted | FileStatus::Renamed)
                });
                let cfg_or_mig = is_config_or_migration(&c.file_path);
                let (sym_cnt, is_pub) = changed_sym_counts
                    .get(&c.file_path)
                    .copied()
                    .unwrap_or((0, false));
                let paired = paired_test_files.contains(&c.file_path);
                let mag = fd
                    .map(|f| f.change.additions.unwrap_or(0) + f.change.deletions.unwrap_or(0))
                    .unwrap_or(0);
                let h_score = hunk_meaningfulness_score(c.hunk, is_doc);
                (
                    del_or_ren, cfg_or_mig, is_pub, paired, sym_cnt, mag, h_score,
                )
            };
            impact(b)
                .cmp(&impact(a))
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.hunk_index.cmp(&b.hunk_index))
        });
        tier_dirs.entry((prio, tier)).or_default().push(list);
    }

    for (_tier_key, mut dirs) in tier_dirs {
        while dirs.iter().any(|d| !d.is_empty()) {
            for dir_list in &mut dirs {
                if !dir_list.is_empty() {
                    candidates.push(dir_list.remove(0));
                }
            }
        }
    }
}

pub(super) fn is_substantive_diff_line(bytes: &[u8], is_doc: bool) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_doc {
        return true;
    }
    if trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("*/")
        || (trimmed.starts_with('*')
            && trimmed
                .as_bytes()
                .get(1)
                .is_none_or(|b| b.is_ascii_whitespace() || *b == b'/'))
        || (trimmed.starts_with('#')
            && !trimmed.starts_with("#[")
            && !trimmed.starts_with("#![")
            && !trimmed.starts_with("#include")
            && !trimmed.starts_with("#define")
            && !trimmed.starts_with("#ifdef")
            && !trimmed.starts_with("#ifndef")
            && !trimmed.starts_with("#endif"))
    {
        return false;
    }
    // Skip lone braces/punctuation lines when scoring substantive edits.
    trimmed.chars().any(|c| c.is_ascii_alphanumeric())
}

/// Deterministic informativeness score for selecting a file's primary hunk.
pub(super) fn hunk_meaningfulness_score(
    hunk: &DiffHunk,
    is_doc: bool,
) -> (bool, usize, usize, usize) {
    let mut sub_added = 0usize;
    let mut sub_removed = 0usize;
    let mut total_changed = 0usize;
    for l in &hunk.lines {
        match l.kind {
            DiffLineKind::Added => {
                total_changed += 1;
                if is_substantive_diff_line(&l.bytes, is_doc) {
                    sub_added += 1;
                }
            }
            DiffLineKind::Removed => {
                total_changed += 1;
                if is_substantive_diff_line(&l.bytes, is_doc) {
                    sub_removed += 1;
                }
            }
            DiffLineKind::Context | DiffLineKind::NoNewlineMarker => {}
        }
    }
    let has_substantive = (sub_added + sub_removed) > 0;
    (
        has_substantive,
        sub_added + sub_removed,
        sub_added,
        total_changed,
    )
}

pub(super) fn is_declaration_anchor_line(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    const PREFIXES: &[&str] = &[
        "pub fn ",
        "pub async fn ",
        "pub(crate) fn ",
        "pub(crate) async fn ",
        "fn ",
        "async fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub const ",
        "const ",
        "impl ",
        "def ",
        "async def ",
        "class ",
        "function ",
        "export function ",
        "export class ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

pub(super) fn build_partial_hunk(
    fp: &crate::git::SnapshotFingerprint,
    hunk: &DiffHunk,
    rem_bytes: usize,
    rem_tokens: u64,
    estimator: &dyn TokenEstimator,
) -> Option<(SelectedHunk, usize, u64)> {
    let numbered = build_numbered_lines(hunk);
    if numbered.is_empty() {
        return None;
    }

    // Reserve enough bytes for an explicit partial-hunk header disclosing omitted ranges.
    let partial_header_reserve_bytes = 220usize;
    let partial_header_reserve_tokens =
        approx_tokens_for_bytes_len(partial_header_reserve_bytes, estimator);
    if rem_bytes <= partial_header_reserve_bytes || rem_tokens <= partial_header_reserve_tokens {
        return None;
    }

    // Deterministically pick the most informative window starting on a substantive
    // changed line: prefer paired replacement/addition edits and declaration headers
    // over isolated deletions or comment-only fragments.
    let is_doc = file_content_rank(&hunk.provenance.file_path) == 1;
    let first_changed = numbered
        .iter()
        .position(|l| matches!(l.kind, DiffLineKind::Added | DiffLineKind::Removed))
        .unwrap_or(0);
    struct PartialWindow {
        start: usize,
        end: usize,
        bytes: usize,
        tokens: u64,
        score: (bool, bool, usize, usize),
        has_substantive: bool,
    }
    let mut best_window: Option<PartialWindow> = None;
    for s in 0..numbered.len() {
        let is_changed = matches!(
            numbered[s].kind,
            DiffLineKind::Added | DiffLineKind::Removed
        );
        if !is_changed {
            continue;
        }
        // Never anchor a partial-hunk window on a comment/blank/punctuation-only line
        // — otherwise leading comments consume the budget and truncate the actual code replacement.
        if !is_substantive_diff_line(&numbered[s].bytes, is_doc) {
            continue;
        }
        // Pull in a nearby preceding declaration header (params/fields context) if it fits.
        let mut eff_start = s;
        if !is_doc && !is_declaration_anchor_line(&numbered[s].bytes) {
            for back in (s.saturating_sub(6)..s).rev() {
                if is_declaration_anchor_line(&numbered[back].bytes) {
                    let prefix_b: usize =
                        numbered[back..s].iter().map(rendered_diff_line_bytes).sum();
                    let prefix_t: u64 = numbered[back..s]
                        .iter()
                        .map(|l| rendered_diff_line_tokens(l, estimator))
                        .sum();
                    if partial_header_reserve_bytes.saturating_add(prefix_b) < rem_bytes
                        && partial_header_reserve_tokens.saturating_add(prefix_t) < rem_tokens
                    {
                        eff_start = back;
                    }
                    break;
                }
            }
        }
        let mut cb = partial_header_reserve_bytes;
        let mut ct = partial_header_reserve_tokens;
        let mut e = eff_start;
        let mut sub_changes = 0usize;
        let mut sub_adds = 0usize;
        let mut has_decl = false;
        while e < numbered.len() {
            let lb = rendered_diff_line_bytes(&numbered[e]);
            let lt = rendered_diff_line_tokens(&numbered[e], estimator);
            if cb.saturating_add(lb) > rem_bytes || ct.saturating_add(lt) > rem_tokens {
                break;
            }
            if is_declaration_anchor_line(&numbered[e].bytes) {
                has_decl = true;
            }
            if matches!(
                numbered[e].kind,
                DiffLineKind::Added | DiffLineKind::Removed
            ) && is_substantive_diff_line(&numbered[e].bytes, is_doc)
            {
                sub_changes += 1;
                if numbered[e].kind == DiffLineKind::Added {
                    sub_adds += 1;
                }
            }
            cb += lb;
            ct += lt;
            e += 1;
        }
        if e <= s {
            continue;
        }
        let has_add = sub_adds > 0;
        let score = (has_add, has_decl, sub_changes, sub_adds);
        let better = best_window.as_ref().is_none_or(|prev| score > prev.score);
        if better {
            best_window = Some(PartialWindow {
                start: eff_start,
                end: e,
                bytes: cb,
                tokens: ct,
                score,
                has_substantive: sub_changes > 0,
            });
        }
        // Cap scan by substantive candidates evaluated (not raw offset from first_changed)
        // so a long leading comment/license header cannot hide real code later in the hunk.
        if best_window.as_ref().is_some_and(|w| w.has_substantive)
            && s.saturating_sub(first_changed) >= 64
        {
            break;
        }
        if s.saturating_sub(first_changed) >= 512 {
            break;
        }
    }

    let w = best_window?;
    // Refuse to emit misleading comment-only / blank-only partial fragments when
    // no substantive changed line fits inside the remaining budget.
    if !w.has_substantive {
        return None;
    }
    let (start_idx, end_idx, cur_bytes, cur_tokens) = (w.start, w.end, w.bytes, w.tokens);

    let selected_lines = numbered[start_idx..end_idx].to_vec();
    let is_partial = start_idx > 0 || end_idx < numbered.len();
    let mut omitted_ranges = Vec::new();
    if start_idx > 0 {
        omitted_ranges.push(make_omitted_slice(&numbered, 0, start_idx));
    }
    if end_idx < numbered.len() {
        omitted_ranges.push(make_omitted_slice(&numbered, end_idx, numbered.len()));
    }

    let (included_old_range, included_new_range) = compute_included_ranges(&selected_lines, hunk);
    let partial = SelectedHunk {
        snapshot_fingerprint: fp.clone(),
        file_path: hunk.provenance.file_path.clone(),
        hunk_index: hunk.provenance.hunk_index,
        header: hunk.header.clone(),
        original_old_range: hunk.old_range,
        original_new_range: hunk.new_range,
        included_old_range,
        included_new_range,
        original_line_count: numbered.len(),
        included_line_count: selected_lines.len(),
        is_partial,
        omitted_ranges,
        lines: selected_lines,
        evidence_category: if is_partial {
            EvidenceCategory::PartialDiff
        } else {
            EvidenceCategory::DirectDiff
        },
    };
    Some((partial, cur_bytes, cur_tokens))
}

pub(super) fn make_omitted_slice(
    lines: &[SelectedDiffLine],
    start: usize,
    end: usize,
) -> OmittedLineSlice {
    let slice = &lines[start..end];
    let old_nums: Vec<u64> = slice.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = slice.iter().filter_map(|l| l.new_line_no).collect();
    OmittedLineSlice {
        start_line_index: start,
        end_line_index: end,
        line_count: end - start,
        old_line_start: old_nums.first().copied(),
        old_line_end: old_nums.last().copied(),
        new_line_start: new_nums.first().copied(),
        new_line_end: new_nums.last().copied(),
    }
}

pub(super) fn compute_included_ranges(
    lines: &[SelectedDiffLine],
    hunk: &DiffHunk,
) -> (LineRange, LineRange) {
    let old_nums: Vec<u64> = lines.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = lines.iter().filter_map(|l| l.new_line_no).collect();
    let old_range = match (old_nums.first(), old_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: hunk.old_range.start,
            count: 0,
        },
    };
    let new_range = match (new_nums.first(), new_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: hunk.new_range.start,
            count: 0,
        },
    };
    (old_range, new_range)
}

pub(super) fn compute_included_ranges_from_lines(
    lines: &[SelectedDiffLine],
    fallback_old: u64,
    fallback_new: u64,
) -> (LineRange, LineRange) {
    let old_nums: Vec<u64> = lines.iter().filter_map(|l| l.old_line_no).collect();
    let new_nums: Vec<u64> = lines.iter().filter_map(|l| l.new_line_no).collect();
    let old_r = match (old_nums.first(), old_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: fallback_old,
            count: 0,
        },
    };
    let new_r = match (new_nums.first(), new_nums.last()) {
        (Some(&s), Some(&e)) => LineRange {
            start: s,
            count: e.saturating_sub(s) + 1,
        },
        _ => LineRange {
            start: fallback_new,
            count: 0,
        },
    };
    (old_r, new_r)
}
