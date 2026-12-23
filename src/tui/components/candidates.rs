//! Candidate review view: navigable list + full message/validation/evidence/metrics detail.

use crate::generation::ValidationStatus;
use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Padding, Paragraph, Wrap};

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

    let items: Vec<ListItem<'_>> = state
        .candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            let (badge, style) = match cand.validation.status {
                ValidationStatus::Valid => ("✓", theme.success),
                ValidationStatus::ValidWithWarnings => ("!", theme.warning),
                ValidationStatus::Invalid => ("✗", theme.error),
            };
            let dup = if cand.is_duplicate_of.is_some() {
                " [dup]"
            } else {
                ""
            };
            let line = Line::from(vec![
                Span::styled(format!("{badge} "), style),
                Span::raw(format!("#{} {}{dup}", idx + 1, cand.message.subject)),
            ]);
            if idx == state.candidate_cursor {
                ListItem::new(line).style(theme.selected)
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    let list_block = Block::default()
        .title(format!(" Candidates ({}) ", state.candidates.len()))
        .borders(if split_horizontal {
            Borders::TOP | Borders::RIGHT
        } else {
            Borders::TOP
        })
        .padding(Padding::right(1))
        .border_style(theme.border);
    frame.render_widget(List::new(items).block(list_block), panes[0]);

    if let Some(cand) = state.selected_candidate() {
        let mut lines = Vec::new();
        let (status_str, status_style) = match cand.validation.status {
            ValidationStatus::Valid => ("Valid", theme.success),
            ValidationStatus::ValidWithWarnings => ("Valid (with warnings)", theme.warning),
            ValidationStatus::Invalid => ("Invalid", theme.error),
        };
        lines.push(Line::from(vec![
            Span::styled("Validation: ", theme.muted),
            Span::styled(status_str, status_style),
            Span::styled("   Model: ", theme.muted),
            Span::raw(cand.provider_model_id.clone()),
            Span::styled("   Review required: ", theme.muted),
            Span::styled(
                if cand.review_required { "yes" } else { "no" },
                theme.warning,
            ),
        ]));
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
                    "in={in_s} out={out_s} total={dur_s} (provider-reported)"
                )),
            ]));
        }
        lines.push(Line::from(""));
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
            lines.push(Line::from(f.format_line()));
        }

        if !cand.validation.issues.is_empty() {
            lines.push(Line::from(""));
            for issue in &cand.validation.issues {
                lines.push(Line::from(Span::styled(
                    format!("error [{}]: {}", issue.code, issue.message),
                    theme.error,
                )));
            }
        }
        if !cand.validation.warnings.is_empty() {
            lines.push(Line::from(""));
            for w in &cand.validation.warnings {
                lines.push(Line::from(Span::styled(
                    format!("warn [{}]: {}", w.code, w.message),
                    theme.warning,
                )));
            }
        }
        if !cand.evidence_references.is_empty() {
            lines.push(Line::from(""));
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
                Span::styled("Evidence: ", theme.muted),
                Span::raw(refs.join(", ")),
            ]));
        }

        let detail_block = Block::default()
            .title(" Message & Diagnostics ")
            .borders(Borders::TOP)
            .padding(if split_horizontal {
                Padding::left(1)
            } else {
                Padding::new(0, 0, 0, 0)
            })
            .border_style(theme.border);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((state.candidate_scroll, 0))
                .block(detail_block),
            panes[1],
        );
    }
}
