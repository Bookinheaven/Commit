//! Candidate review view: navigable list + full message/validation/evidence/metrics detail.

use crate::generation::{CandidateProvenance, CandidateReviewState, ValidationStatus};
use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Padding, Paragraph, Wrap};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    if state.candidates.is_empty() {
        frame.render_widget(
            Paragraph::new("No candidates generated.").style(theme.muted),
            area,
        );
        return;
    }

    let split_horizontal = area.width >= 76;
    let panes = if split_horizontal {
        Layout::horizontal([Constraint::Percentage(34), Constraint::Percentage(66)]).split(area)
    } else {
        Layout::vertical([
            Constraint::Length((state.candidates.len() as u16 + 2).min(6)),
            Constraint::Min(4),
        ])
        .split(area)
    };

    let visible_indices = state.visible_candidate_indices();
    let hidden_revs = state.hidden_revision_count();
    let items: Vec<ListItem<'_>> = visible_indices
        .iter()
        .filter_map(|&idx| state.candidates.get(idx).map(|cand| (idx, cand)))
        .map(|(idx, cand)| {
            let (badge, style) = if cand.provenance == CandidateProvenance::UserEdited {
                ("✎", theme.accent)
            } else {
                match cand.validation.status {
                    ValidationStatus::Valid => ("✓", theme.success),
                    ValidationStatus::ValidWithWarnings => ("!", theme.warning),
                    ValidationStatus::Invalid => ("✗", theme.error),
                }
            };
            let dup = if cand.is_duplicate_of.is_some() {
                " [dup]"
            } else {
                ""
            };
            let rev = if cand.provenance == CandidateProvenance::UserEdited {
                " [edited]"
            } else if cand.parent_candidate_id.is_some() {
                " [rev]"
            } else {
                ""
            };
            let line = Line::from(vec![
                Span::styled(format!("{badge} "), style),
                Span::raw(format!("#{}{rev}{dup} {}", idx + 1, cand.message.subject)),
            ]);
            if idx == state.candidate_cursor {
                ListItem::new(line).style(theme.selected)
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    let list_title = if hidden_revs > 0 {
        format!(
            " Candidates ({}, +{hidden_revs} older rev — h) ",
            visible_indices.len()
        )
    } else if state.show_revision_history
        && state
            .candidates
            .iter()
            .any(|c| c.parent_candidate_id.is_some())
    {
        format!(" History ({}) ", state.candidates.len())
    } else {
        format!(" Candidates ({}) ", state.candidates.len())
    };
    let list_block = Block::default()
        .title(list_title)
        .title_style(theme.section_heading)
        .borders(if split_horizontal {
            Borders::TOP | Borders::LEFT | Borders::BOTTOM | Borders::RIGHT
        } else {
            Borders::ALL
        })
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(theme.border);
    frame.render_widget(List::new(items).block(list_block), panes[0]);

    if let Some(cand) = state.selected_candidate() {
        let mut lines = Vec::new();
        let review_state = cand.validation.review_state();
        let (status_pill, pill_style) = if cand.provenance == CandidateProvenance::UserEdited {
            (" USER EDITED ", theme.badge_ok)
        } else {
            match review_state {
                CandidateReviewState::Ready => (" READY FOR REVIEW ", theme.badge_ok),
                CandidateReviewState::ReadyWithWarnings => {
                    (" READY WITH WARNINGS ", theme.badge_warn)
                }
                CandidateReviewState::RevisionSuggested => {
                    (" NOT QUALITY-APPROVED ", theme.badge_warn)
                }
                CandidateReviewState::Invalid => (" INVALID ", theme.badge_err),
            }
        };
        let mut meta_spans = vec![
            Span::styled(status_pill, pill_style),
            Span::styled("  Model: ", theme.muted),
            Span::raw(cand.provider_model_id.clone()),
        ];
        if cand.review_required {
            meta_spans.push(Span::styled("  ·  review required", theme.warning));
        }
        lines.push(Line::from(meta_spans));

        if let Some(usage) = &cand.usage {
            let in_s = usage
                .input_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "n/a".to_string());
            let out_s = usage
                .output_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "n/a".to_string());
            let dur_s = cand
                .metrics
                .as_ref()
                .and_then(|m| m.total_duration_ns)
                .map(|ns| format!("{:.2}s", ns as f64 / 1_000_000_000.0))
                .unwrap_or_else(|| "n/a".to_string());
            lines.push(Line::from(vec![
                Span::styled("Metrics: ", theme.muted),
                Span::raw(format!(
                    "in={in_s}  out={out_s}  total={dur_s} (provider-reported)"
                )),
            ]));
        }
        if let Some(parent_id) = &cand.parent_candidate_id {
            let parent_label = state
                .candidates
                .iter()
                .position(|c| &c.candidate_id == parent_id)
                .map(|i| format!("#{}", i + 1))
                .unwrap_or_else(|| parent_id.clone());
            let mut rev_spans = vec![
                Span::styled("Revised from: ", theme.muted),
                Span::styled(parent_label, theme.accent),
            ];
            if let Some(fb) = &cand.revision_feedback {
                let compact = fb.replace('\n', " ");
                rev_spans.push(Span::styled("   Feedback: ", theme.muted));
                rev_spans.push(Span::raw(format!("\"{compact}\"")));
            }
            lines.push(Line::from(rev_spans));
        }
        if let Some(first_issue) = cand.validation.issues.first() {
            let more = if cand.validation.issues.len() > 1 {
                format!(" (+{} more)", cand.validation.issues.len() - 1)
            } else {
                String::new()
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "Error [{}]: {}{more}",
                    first_issue.code, first_issue.message
                ),
                theme.error,
            )));
            lines.push(Line::from(Span::styled(
                "Action: press r to revise with feedback, e to edit manually, or c to copy.",
                theme.muted,
            )));
        } else if let Some(first_warn) = cand
            .validation
            .quality_gate_blocking_warnings()
            .first()
            .copied()
            .or_else(|| cand.validation.warnings.first())
        {
            let more = if cand.validation.warnings.len() > 1 {
                format!(" (+{} more)", cand.validation.warnings.len() - 1)
            } else {
                String::new()
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "Warning [{}]: {}{more}",
                    first_warn.code, first_warn.message
                ),
                theme.warning,
            )));
            let action_hint = if cand.provenance == CandidateProvenance::UserEdited {
                "Informational only (user-authored) — press a/C to accept & commit, e to keep editing, or v for details."
            } else if review_state == CandidateReviewState::RevisionSuggested {
                "Quality gate did not pass — press r to revise, e to edit, or a/C to accept draft anyway."
            } else {
                "Advisory warning — press a/C to accept & commit, e to edit, r to revise, or v for details."
            };
            lines.push(Line::from(Span::styled(action_hint, theme.accent)));
        }

        // Visual rule separating metadata from the actual commit message preview.
        let rule_len = panes[1].width.saturating_sub(4).clamp(12, 64) as usize;
        lines.push(Line::from(Span::styled("─".repeat(rule_len), theme.border)));
        if let Some(exact) = &cand.user_edited_text {
            for (li, l) in exact.lines().enumerate() {
                if li == 0 {
                    lines.push(Line::from(Span::styled(l.to_string(), theme.title)));
                } else {
                    lines.push(Line::from(l.to_string()));
                }
            }
        } else {
            lines.push(Line::from(Span::styled(&cand.message.subject, theme.title)));
            if let Some(body) = &cand.message.body {
                lines.push(Line::from(""));
                for p in &body.paragraphs {
                    for l in p.lines() {
                        lines.push(Line::from(l.to_string()));
                    }
                    lines.push(Line::from(""));
                }
            }
            for f in &cand.message.footers {
                lines.push(Line::from(Span::styled(f.format_line(), theme.accent)));
            }
        }

        let has_footer_meta = state.show_validation_details
            && (!cand.validation.issues.is_empty()
                || !cand.validation.warnings.is_empty()
                || !cand.evidence_references.is_empty());
        if has_footer_meta {
            lines.push(Line::from(Span::styled("─".repeat(rule_len), theme.border)));
            for issue in &cand.validation.issues {
                lines.push(Line::from(Span::styled(
                    format!("✖ error [{}]: {}", issue.code, issue.message),
                    theme.error,
                )));
            }
            for w in &cand.validation.warnings {
                lines.push(Line::from(Span::styled(
                    format!("⚠ warn [{}]: {}", w.code, w.message),
                    theme.warning,
                )));
            }
        } else if !cand.validation.issues.is_empty() || !cand.validation.warnings.is_empty() {
            lines.push(Line::from(Span::styled("─".repeat(rule_len), theme.border)));
            lines.push(Line::from(Span::styled(
                format!(
                    "Validation details hidden ({} error(s), {} warning(s)) — press v to expand.",
                    cand.validation.issues.len(),
                    cand.validation.warnings.len()
                ),
                theme.muted,
            )));
        }
        if let Some(cov) = state
            .last_result
            .as_ref()
            .and_then(|r| r.diagnostics.context_coverage.as_ref())
        {
            let mut extra = String::new();
            if let (Some(u), Some(reqs)) = (cov.unit_count, cov.request_count) {
                extra.push_str(&format!("  ·  Units: {u} | Requests: {reqs}"));
            }
            if cov.batch_count > 1 {
                extra.push_str(&format!(
                    "  ·  Batches: {}/{} completed ({} failed)",
                    cov.completed_batches, cov.batch_count, cov.failed_batches
                ));
            }
            if cov.planned_partitions > 0 {
                extra.push_str(&format!(
                    "  ·  Partitions: {}/{} analyzed ({} file-aggregated, {} failed)",
                    cov.analyzed_partitions,
                    cov.planned_partitions,
                    cov.aggregated_file_summaries,
                    cov.failed_partitions
                ));
            }
            if !cov.omission_reasons.is_empty() {
                extra.push_str(&format!(
                    "  ·  Reasons: {}",
                    cov.omission_reasons.join(", ")
                ));
            }
            lines.push(Line::from(vec![
                Span::styled("Context: ", theme.muted),
                Span::raw(format!(
                    "{}/{} files (full: {} | partial: {} | omitted: {})  ·  Hunks: {} included / {} omitted  ·  Strategy: {}",
                    cov.full_files + cov.partial_files,
                    cov.total_files,
                    cov.full_files,
                    cov.partial_files,
                    cov.omitted_files,
                    cov.included_hunks,
                    cov.omitted_hunks,
                    cov.strategy
                )),
            ]));
            if cov.primary_files_total > 0 {
                let omitted_note = if cov.omitted_primary_files.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", cov.omitted_primary_files.join(", "))
                };
                lines.push(Line::from(vec![
                    Span::styled("Primary: ", theme.muted),
                    Span::styled(
                        format!(
                            "{} full | {} partial | {} omitted of {} source/config file(s){omitted_note}",
                            cov.primary_files_full,
                            cov.primary_files_partial,
                            cov.primary_files_omitted,
                            cov.primary_files_total
                        ),
                        if cov.primary_files_omitted > 0 {
                            theme.warning
                        } else {
                            theme.muted
                        },
                    ),
                ]));
            }
            if !extra.is_empty() {
                lines.push(Line::from(Span::styled(
                    extra.trim_start_matches("  ·  ").to_string(),
                    theme.muted,
                )));
            }
            if cov.omitted_hunks > 0 && cov.strategy == "SinglePass" {
                lines.push(Line::from(Span::styled(
                    "ℹ advisory: some hunks were omitted under single-pass budget (use --strategy hierarchical for broader coverage)",
                    theme.muted,
                )));
            }
        }
        if !cand.evidence_references.is_empty() {
            let refs: Vec<String> = cand
                .evidence_references
                .iter()
                .map(|r| {
                    if r.verified {
                        r.id.clone()
                    } else {
                        format!("{} (UNKNOWN)", r.id)
                    }
                })
                .collect();
            lines.push(Line::from(vec![
                Span::styled("Cited evidence: ", theme.muted),
                Span::raw(refs.join(", ")),
            ]));
        }

        let detail_block = Block::default()
            .title(" Message & Diagnostics ")
            .title_style(theme.section_heading)
            .borders(if split_horizontal {
                Borders::TOP | Borders::RIGHT | Borders::BOTTOM
            } else {
                Borders::ALL
            })
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .border_style(theme.border_focus);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((state.candidate_scroll, 0))
                .block(detail_block),
            panes[1],
        );
    }
}
