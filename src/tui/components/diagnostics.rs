//! Overview, model selection, paused, error, and cancel-confirmation views.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Padding, Paragraph, Wrap};

pub fn render_overview(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Repository:  ", theme.muted),
            Span::raw(state.repo.repo_label.clone()),
            Span::styled(format!("  ({})", state.repo.head_label), theme.muted),
        ]),
        Line::from(vec![
            Span::styled("Staged:      ", theme.muted),
            Span::raw(format!(
                "{} file(s) (+{}, -{}), {} hunk(s), {}",
                state.repo.staged_files,
                state.repo.additions,
                state.repo.deletions,
                state.repo.hunks,
                state.repo.storage_mode
            )),
        ]),
        Line::from(vec![
            Span::styled("Config:      ", theme.muted),
            Span::raw(format!(
                "profile={:?}  convention={}  count={}",
                state.profile, state.convention_label, state.candidate_count
            )),
        ]),
        Line::from(vec![
            Span::styled("Ollama:      ", theme.muted),
            Span::styled(
                if state.ollama_available {
                    format!(
                        "available ({}) — {} model(s) installed",
                        state.ollama_version.as_deref().unwrap_or("unknown"),
                        state.models.len()
                    )
                } else {
                    "unavailable (local loopback only)".to_string()
                },
                if state.ollama_available {
                    theme.success
                } else {
                    theme.error
                },
            ),
        ]),
        Line::from(""),
    ];

    if !state.repo.is_git_repo {
        lines.push(Line::from(Span::styled(
            "Not inside a Git repository. Launch `commit tui` inside a Git repo.",
            theme.error,
        )));
    } else if state.repo.staged_files == 0 {
        lines.push(Line::from(Span::styled(
            "No staged changes found. Stage changes with `git add` before generating.",
            theme.warning,
        )));
    } else {
        for preview in state.repo.file_previews.iter().take(10) {
            lines.push(Line::from(format!("  {preview}")));
        }
        if state.repo.staged_files > 10 {
            lines.push(Line::from(Span::styled(
                format!(
                    "  ... and {} more staged file(s)",
                    state.repo.staged_files - 10
                ),
                theme.muted,
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Press Enter or g to generate commit-message candidate(s). Commit never runs `git commit`.",
            theme.accent,
        )));
    }

    let recoverable = state.recoverable_checkpoint_count();
    if !state.checkpoints.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "Checkpoints: {} saved ({recoverable} eligible) — press R to inspect or recover.",
                state.checkpoints.len()
            ),
            if recoverable > 0 {
                theme.warning
            } else {
                theme.muted
            },
        )));
    }

    let block = Block::default()
        .title(" Overview ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

pub fn render_models(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    if state.models.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No local models available. Commit does not download models automatically.",
            )
            .style(theme.warning),
            area,
        );
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .models
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let tag = if m.loaded { "loaded" } else { "unloaded" };
            let elig = if m.eligible { "eligible" } else { "ineligible" };
            let line = Line::from(vec![Span::raw(format!(
                "{}  [{tag} · {elig}]  {}",
                m.model_id, m.summary
            ))]);
            if idx == state.model_cursor {
                ListItem::new(line).style(theme.selected)
            } else if !m.eligible {
                ListItem::new(line).style(theme.muted)
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    let block = Block::default()
        .title(" Select Local Model ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(List::new(items).block(block), area);
}

pub fn render_error(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let title = state.error_title.as_deref().unwrap_or("Error");
    let mut lines = vec![
        Line::from(Span::styled(title, theme.error)),
        Line::from(""),
        Line::from(
            state
                .error_detail
                .as_deref()
                .unwrap_or("An unexpected error occurred."),
        ),
    ];
    if let Some(partial) = &state.partial_output
        && !partial.trim().is_empty()
    {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Partial output (NOT a valid candidate):",
            theme.warning,
        )));
        for line in partial.lines() {
            lines.push(Line::from(line.to_string()));
        }
    }
    let block = Block::default()
        .title(" Diagnostics ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

pub fn render_paused(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let text = if state.checkpoint_retained {
        "Operation paused cleanly and checkpoint retained.\nPress r/Enter to resume, R to open recovery, g to start a new run, or Esc/q."
    } else {
        "Operation paused.\nPress R to open recovery, g to start a new run, or Esc/q."
    };
    let block = Block::default()
        .title(" Paused ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(Paragraph::new(text).style(theme.warning).block(block), area);
}

pub fn render_recovery(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    if state.checkpoints.is_empty() {
        let block = Block::default()
            .title(" Checkpoint Recovery ")
            .borders(Borders::TOP)
            .border_style(theme.border);
        frame.render_widget(
            Paragraph::new(
                "No saved checkpoints found.\nPause an active run with p (graceful) or P (cancel-and-pause) to save a recoverable checkpoint.",
            )
            .style(theme.muted)
            .wrap(Wrap { trim: false })
            .block(block),
            area,
        );
        return;
    }

    let split_horizontal = area.width >= 76;
    let panes = if split_horizontal {
        Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).split(area)
    } else {
        Layout::vertical([
            Constraint::Length((state.checkpoints.len() as u16 + 2).min(6)),
            Constraint::Min(5),
        ])
        .split(area)
    };

    let items: Vec<ListItem<'_>> = state
        .checkpoints
        .iter()
        .enumerate()
        .map(|(idx, cp)| {
            let (badge, badge_style) = if cp.eligible {
                ("✓", theme.success)
            } else {
                ("✗", theme.error)
            };
            let line = Line::from(vec![
                Span::styled(format!("{badge} "), badge_style),
                Span::raw(format!("{}  [{}]", cp.short_id, cp.status_label)),
            ]);
            if idx == state.checkpoint_cursor {
                ListItem::new(line).style(theme.selected)
            } else if !cp.eligible {
                ListItem::new(line).style(theme.muted)
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    let list_block = Block::default()
        .title(format!(" Checkpoints ({}) ", state.checkpoints.len()))
        .borders(if split_horizontal {
            Borders::TOP | Borders::RIGHT
        } else {
            Borders::TOP
        })
        .padding(Padding::right(1))
        .border_style(theme.border);
    frame.render_widget(List::new(items).block(list_block), panes[0]);

    if let Some(cp) = state.selected_checkpoint() {
        let lines = vec![
            Line::from(vec![
                Span::styled("Operation:   ", theme.muted),
                Span::raw(cp.short_id.clone()),
            ]),
            Line::from(vec![
                Span::styled("Status:      ", theme.muted),
                Span::styled(
                    cp.status_label.clone(),
                    if cp.eligible {
                        theme.success
                    } else {
                        theme.error
                    },
                ),
            ]),
            Line::from(vec![
                Span::styled("Recovery:    ", theme.muted),
                Span::styled(
                    if cp.eligible {
                        "eligible"
                    } else {
                        "unavailable"
                    },
                    if cp.eligible {
                        theme.success
                    } else {
                        theme.warning
                    },
                ),
                Span::raw(format!(" — {}", cp.eligibility_reason)),
            ]),
            Line::from(vec![
                Span::styled("Profile:     ", theme.muted),
                Span::raw(cp.profile_label.clone()),
            ]),
            Line::from(vec![
                Span::styled("Created:     ", theme.muted),
                Span::raw(cp.created_label.clone()),
            ]),
            Line::from(vec![
                Span::styled("Updated:     ", theme.muted),
                Span::raw(cp.updated_label.clone()),
            ]),
            Line::from(vec![
                Span::styled("Completed:   ", theme.muted),
                Span::raw(cp.completed_stages_label.clone()),
            ]),
            Line::from(vec![
                Span::styled("Next stage:  ", theme.muted),
                Span::raw(cp.pending_or_interrupted_label.clone()),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "Note: resuming revalidates checksum, schema, repo, snapshot, model, and policy.",
                theme.muted,
            )),
            Line::from(Span::styled(
                "Interrupted inference restarts from the beginning of its stage.",
                theme.muted,
            )),
        ];

        let detail_block = Block::default()
            .title(" Checkpoint Details ")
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
                .block(detail_block),
            panes[1],
        );
    }
}

pub fn render_confirm_discard(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiState,
    theme: &TuiTheme,
) {
    let target = state
        .discard_target_op_id
        .as_deref()
        .map(crate::tui::state::shorten_operation_id)
        .unwrap_or_else(|| "selected checkpoint".to_string());
    let lines = vec![
        Line::from(Span::styled(
            format!("Discard saved checkpoint '{target}'?"),
            theme.warning,
        )),
        Line::from(""),
        Line::from("This permanently deletes the saved checkpoint file."),
        Line::from("Any completed stage outputs stored inside it cannot be recovered afterward."),
        Line::from(""),
        Line::from("Press y/Enter to discard, or n/Esc to keep."),
    ];
    let block = Block::default()
        .title(" Confirm Discard Checkpoint ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

pub fn render_confirm_cancel(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let lines = vec![
        Line::from(Span::styled("Cancel active generation?", theme.warning)),
        Line::from(""),
        Line::from("Dropping the client stream stops consumption immediately."),
        Line::from("Note: Ollama server-side inference abort is best-effort."),
        Line::from(""),
        Line::from("Press y/Enter to cancel, or n/Esc to keep running."),
    ];
    let block = Block::default()
        .title(" Confirm Cancellation ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
