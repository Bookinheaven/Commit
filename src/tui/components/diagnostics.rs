//! Overview, model selection, paused, error, and cancel-confirmation views.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, Padding, Paragraph, Wrap};

fn status_badge_style(preview: &str, theme: &TuiTheme) -> (String, String, ratatui::style::Style) {
    let trimmed = preview.trim_start();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let code = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();
    match code {
        "A" | "added" => (code.to_string(), rest.to_string(), theme.diff_add),
        "D" | "deleted" => (code.to_string(), rest.to_string(), theme.diff_del),
        "M" | "modified" => (code.to_string(), rest.to_string(), theme.diff_mod),
        "R" | "C" | "renamed" | "copied" => (code.to_string(), rest.to_string(), theme.diff_rename),
        _ => (String::new(), trimmed.to_string(), theme.normal),
    }
}

pub fn render_overview(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let two_col = area.width >= 78 && state.repo.is_git_repo && state.repo.staged_files > 0;
    let panes = if two_col {
        Layout::horizontal([Constraint::Percentage(56), Constraint::Percentage(44)]).split(area)
    } else {
        Layout::vertical([Constraint::Min(5), Constraint::Length(0)]).split(area)
    };

    let build_staged_lines = |max_files: usize| -> Vec<Line<'static>> {
        let mut out = vec![
            Line::from(vec![
                Span::styled(format!("{} file(s)", state.repo.staged_files), theme.title),
                Span::raw("  "),
                Span::styled(format!("+{}", state.repo.additions), theme.diff_add),
                Span::styled(" / ", theme.muted),
                Span::styled(format!("-{}", state.repo.deletions), theme.diff_del),
                Span::styled(format!("  ·  {} hunk(s)", state.repo.hunks), theme.muted),
            ]),
            Line::from(""),
        ];
        for preview in state.repo.file_previews.iter().take(max_files) {
            let (code, path, st) = status_badge_style(preview, theme);
            if code.is_empty() {
                out.push(Line::from(format!("  {path}")));
            } else {
                out.push(Line::from(vec![
                    Span::styled(format!("  {code:<2}"), st),
                    Span::raw(format!(" {path}")),
                ]));
            }
        }
        if state.repo.staged_files > max_files {
            out.push(Line::from(Span::styled(
                format!(
                    "  … and {} more staged file(s)",
                    state.repo.staged_files - max_files
                ),
                theme.muted,
            )));
        }
        out
    };

    let build_info_lines = || -> Vec<Line<'static>> {
        let model = state.selected_model.as_deref().unwrap_or("unselected");
        let (ollama_dot, ollama_text, ollama_style) = if state.ollama_available {
            (
                "● ",
                format!(
                    "online ({}) · {} model(s)",
                    state.ollama_version.as_deref().unwrap_or("unknown"),
                    state.models.len()
                ),
                theme.success,
            )
        } else {
            (
                "● ",
                "unavailable (local loopback only)".to_string(),
                theme.error,
            )
        };
        let mut out = vec![
            Line::from(vec![
                Span::styled("Repository  ", theme.muted),
                Span::styled(state.repo.repo_label.clone(), theme.title),
                Span::styled(format!("  ({})", state.repo.head_label), theme.muted),
            ]),
            Line::from(vec![
                Span::styled("Model       ", theme.muted),
                Span::raw(model.to_string()),
            ]),
            Line::from(vec![
                Span::styled("Profile     ", theme.muted),
                Span::styled(format!("{:?}", state.profile), theme.accent),
                Span::styled(
                    if state.profile != state.default_profile {
                        " (session)"
                    } else {
                        ""
                    },
                    theme.warning,
                ),
                Span::styled("  ·  Style: ", theme.muted),
                Span::styled(format!("{:?}", state.message_style), theme.accent),
                Span::styled(
                    if state.message_style != state.default_message_style {
                        " (session)"
                    } else {
                        ""
                    },
                    theme.warning,
                ),
            ]),
            Line::from(vec![
                Span::styled("Strategy    ", theme.muted),
                Span::raw(format!(
                    "{}  ·  {}  ·  {}",
                    state.generation_strategy.label(),
                    state.convention_label,
                    state.repo.storage_mode
                )),
            ]),
            Line::from(vec![
                Span::styled("Candidates  ", theme.muted),
                Span::raw(format!(
                    "{}  ·  press s for Settings",
                    state.candidate_count
                )),
            ]),
            Line::from(vec![
                Span::styled("Ollama      ", theme.muted),
                Span::styled(ollama_dot, ollama_style),
                Span::styled(ollama_text, ollama_style),
            ]),
        ];

        let recoverable = state.recoverable_checkpoint_count();
        if !state.checkpoints.is_empty() {
            out.push(Line::from(""));
            out.push(Line::from(vec![
                Span::styled("Checkpoints ", theme.muted),
                Span::styled(
                    format!(
                        "{} saved ({recoverable} eligible) — press R",
                        state.checkpoints.len()
                    ),
                    if recoverable > 0 {
                        theme.warning
                    } else {
                        theme.muted
                    },
                ),
            ]));
        }

        out.push(Line::from(""));
        if !state.repo.is_git_repo {
            out.push(Line::from(Span::styled(
                "✖ Not inside a Git repository. Launch `commit tui` inside a repo.",
                theme.error,
            )));
        } else if state.repo.staged_files == 0 {
            out.push(Line::from(Span::styled(
                "⚠ No staged changes found. Run `git add` before generating.",
                theme.warning,
            )));
        } else {
            out.push(Line::from(vec![
                Span::styled(" Enter / g ", theme.badge_info),
                Span::raw("  Generate commit message"),
            ]));
            out.push(Line::from(""));
            out.push(Line::from(Span::styled(
                "Only staged changes are analyzed. Git writes require approval.",
                theme.muted,
            )));
        }
        out
    };

    if two_col {
        let max_files = panes[0].height.saturating_sub(5).clamp(4, 24) as usize;
        let left_block = Block::default()
            .title(" Staged Changes ")
            .title_style(theme.section_heading)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border)
            .padding(Padding::horizontal(1));
        frame.render_widget(
            Paragraph::new(build_staged_lines(max_files))
                .wrap(Wrap { trim: false })
                .block(left_block),
            panes[0],
        );

        let right_block = Block::default()
            .title(" Workspace & Action ")
            .title_style(theme.section_heading)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border_focus)
            .padding(Padding::horizontal(1));
        frame.render_widget(
            Paragraph::new(build_info_lines())
                .wrap(Wrap { trim: false })
                .block(right_block),
            panes[1],
        );
    } else {
        let mut lines = build_info_lines();
        if state.repo.is_git_repo && state.repo.staged_files > 0 {
            lines.push(Line::from(""));
            lines.extend(build_staged_lines(10));
        }
        let block = Block::default()
            .title(" Overview ")
            .title_style(theme.section_heading)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border)
            .padding(Padding::horizontal(1));
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            area,
        );
    }
}

pub fn render_models(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let block = Block::default()
        .title(format!(" Local Models ({}) ", state.models.len()))
        .title_style(theme.section_heading)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_focus)
        .padding(Padding::horizontal(1));

    if state.models.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No local models available.\nCommit never downloads models automatically — pull one with `ollama pull <model>`.",
            )
            .style(theme.warning)
            .wrap(Wrap { trim: false })
            .block(block),
            area,
        );
        return;
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).split(inner);

    let items: Vec<ListItem<'_>> = state
        .models
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let (dot, dot_style) = if m.loaded {
                ("● ", theme.success)
            } else {
                ("○ ", theme.muted)
            };
            let elig_style = if m.eligible {
                theme.success
            } else {
                theme.error
            };
            let elig_text = if m.eligible { "eligible" } else { "ineligible" };
            let pointer = if idx == state.model_cursor {
                "▸ "
            } else {
                "  "
            };
            let line = Line::from(vec![
                Span::raw(pointer),
                Span::styled(dot, dot_style),
                Span::styled(format!("{:<22}", m.model_id), theme.title),
                Span::styled(format!(" [{elig_text}]  "), elig_style),
                Span::styled(m.summary.clone(), theme.muted),
            ]);
            if idx == state.model_cursor {
                ListItem::new(Line::from(format!(
                    "▸ {dot}{}  [{elig_text}]  {}",
                    m.model_id, m.summary
                )))
                .style(theme.selected)
            } else if !m.eligible {
                ListItem::new(line).style(theme.muted)
            } else {
                ListItem::new(line)
            }
        })
        .collect();

    frame.render_widget(List::new(items), rows[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "● loaded in memory  ·  ○ unloaded  ·  Press Enter to select model",
            theme.muted,
        ))),
        rows[1],
    );
}

pub fn render_error(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let title = state.error_title.as_deref().unwrap_or("Error");
    let has_partial = state
        .partial_output
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());

    let sections = if has_partial && area.height >= 12 {
        Layout::vertical([Constraint::Length(7), Constraint::Min(4)]).split(area)
    } else {
        Layout::vertical([Constraint::Min(4), Constraint::Length(0)]).split(area)
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled(" ✖ ", theme.badge_err),
            Span::raw(" "),
            Span::styled(title, theme.error),
        ]),
        Line::from(""),
        Line::from(
            state
                .error_detail
                .as_deref()
                .unwrap_or("An unexpected error occurred."),
        ),
    ];

    if let Some(rec) = state
        .last_result
        .as_ref()
        .and_then(|r| r.diagnostics.profile_recovery.as_ref())
    {
        lines.push(Line::from(""));
        let summary_line = match rec.limiting_reason.as_deref() {
            Some("cumulative_input_tokens") => format!(
                "Estimated input ({}) exceeds {:?} cumulative input budget ({}) across {} analysis units.",
                rec.estimated_input_tokens.unwrap_or(0),
                rec.current_profile,
                rec.current_input_budget.unwrap_or(0),
                rec.required_units
            ),
            Some("cumulative_output_tokens") => format!(
                "Estimated output ({}) exceeds {:?} cumulative output budget ({}) across {} analysis units.",
                rec.estimated_output_tokens.unwrap_or(0),
                rec.current_profile,
                rec.current_output_budget.unwrap_or(0),
                rec.required_units
            ),
            Some("operation_deadline") => format!(
                "Estimated workload duration exceeds {:?} operation deadline across {} analysis units.",
                rec.current_profile, rec.required_units
            ),
            Some("critical_pressure") => {
                "Critical resource pressure leaves zero batch capacity for execution.".to_string()
            }
            _ => format!(
                "Generation requires {} analysis units. {:?} supports a maximum of {}.",
                rec.required_units, rec.current_profile, rec.current_max_units
            ),
        };
        lines.push(Line::from(Span::styled(summary_line, theme.warning)));
        if !rec.profile_matrix.is_empty() {
            lines.push(Line::from(Span::styled(
                "Profile    Effective In   Est. In   Units   Result",
                theme.muted,
            )));
            for row in &rec.profile_matrix {
                let row_style = if row.fits { theme.accent } else { theme.muted };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{:<9}  {:>12}  {:>8}  {:>5}   {}",
                        format!("{:?}", row.profile),
                        row.effective_input_budget,
                        row.estimated_input_tokens,
                        row.required_units,
                        row.verdict
                    ),
                    row_style,
                )));
            }
        }
        if let Some(prev) = &rec.extended_approval_preview {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!(
                    "Extended workload approval available ({:?} + {:?}): est in={} out={}  limits=(in<={}, out<={}, dur<={}s, units<={}, batches<={})",
                    prev.generation_profile,
                    prev.requested_mode,
                    prev.estimated_total_input_tokens,
                    prev.estimated_total_output_tokens,
                    prev.envelope.max_input_tokens,
                    prev.envelope.max_output_tokens,
                    prev.envelope.max_duration_secs,
                    prev.envelope.max_analysis_units,
                    prev.envelope.max_batches,
                ),
                theme.accent,
            )));
            lines.push(Line::from(Span::styled(
                format!(
                    "Units: {} ({} partitions, {} batches, sequential)  ·  {}",
                    prev.analysis_unit_count,
                    prev.planned_partitions,
                    prev.batch_count,
                    prev.estimated_duration_note,
                ),
                theme.muted,
            )));
            lines.push(Line::from(Span::styled(
                "Next: press e to explicitly approve Extended and retry, r to retry Standard, m to switch models, R for checkpoints, or Esc to go back.",
                theme.muted,
            )));
        } else if let Some(alt) = rec.alternatives.first() {
            lines.push(Line::from(Span::styled(
                format!(
                    "Available action: Switch to {:?} for this generation (one-time override; saved config unchanged)",
                    alt.profile
                ),
                theme.accent,
            )));
            lines.push(Line::from(Span::styled(
                format!(
                    "Estimated analysis units: {}  ·  Estimated provider requests: {}  ·  Max units: {} (higher compute)",
                    rec.required_units, alt.estimated_request_count, alt.max_analysis_units
                ),
                theme.muted,
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!(
                    "Next: press s to switch to {:?} and retry, r to retry, m to switch models, R to inspect checkpoints, or Esc to go back.",
                    alt.profile
                ),
                theme.muted,
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "No configured profile (Simple/Balanced/Quality) fits this workload within current token, sequential-batch, or resource limits.",
                theme.error,
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Next: press r to retry, m to switch models, R to inspect checkpoints, or Esc to go back.",
                theme.muted,
            )));
        }
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Next: press r to retry, m to switch models, R to inspect checkpoints, or Esc to go back.",
            theme.muted,
        )));
    }

    let block = Block::default()
        .title(" Diagnostics ")
        .title_style(theme.error)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.error)
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        sections[0],
    );

    if has_partial && sections[1].height >= 3 {
        let partial_text = state.partial_output.as_deref().unwrap_or("");
        let partial_block = Block::default()
            .title(" Partial Output (NOT a valid candidate) ")
            .title_style(theme.warning)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border)
            .padding(Padding::horizontal(1));
        frame.render_widget(
            Paragraph::new(partial_text)
                .wrap(Wrap { trim: false })
                .block(partial_block),
            sections[1],
        );
    }
}

pub fn render_paused(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let reason = if !state.current_phase.trim().is_empty() && state.current_phase != "Paused" {
        state.current_phase.as_str()
    } else if state.checkpoint_retained {
        "Operation paused cleanly and checkpoint retained."
    } else {
        "Operation paused."
    };

    let lines = vec![
        Line::from(vec![
            Span::styled(" ⏸ ", theme.badge_warn),
            Span::raw(" "),
            Span::styled("Operation Paused", theme.warning),
        ]),
        Line::from(""),
        Line::from(reason.to_string()),
        Line::from(""),
        Line::from(Span::styled(
            if state.checkpoint_retained {
                "Checkpoint retained safely — press r/Enter to resume, R to inspect recovery, g for a new run, or Esc/q."
            } else {
                "Press R to inspect recovery, g to start a new run, or Esc/q."
            },
            theme.muted,
        )),
    ];
    let block = Block::default()
        .title(" Paused ")
        .title_style(theme.warning)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.warning)
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

pub fn render_recovery(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    if state.checkpoints.is_empty() {
        let block = Block::default()
            .title(" Checkpoint Recovery ")
            .title_style(theme.section_heading)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.border)
            .padding(Padding::horizontal(1));
        frame.render_widget(
            Paragraph::new(
                "No saved checkpoints found.\n\nPause an active run with p (graceful) or P (cancel-and-pause) to save a recoverable checkpoint.\nThermal pauses also save checkpoints automatically.",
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

    if let Some(cp) = state.selected_checkpoint() {
        let lines = vec![
            Line::from(vec![
                Span::styled("Operation:   ", theme.muted),
                Span::styled(cp.short_id.clone(), theme.title),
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
        ];
        let mut lines = lines;
        if let Some(b) = &cp.batch_summary_label {
            lines.push(Line::from(vec![
                Span::styled("Batches:     ", theme.muted),
                Span::raw(b.clone()),
            ]));
        }
        if let Some(p) = &cp.partition_summary_label {
            lines.push(Line::from(vec![
                Span::styled("Partitions:  ", theme.muted),
                Span::raw(p.clone()),
            ]));
        }
        if let Some(u) = &cp.usage_summary_label {
            lines.push(Line::from(vec![
                Span::styled("Usage:       ", theme.muted),
                Span::raw(u.clone()),
            ]));
        }
        if let Some(i) = &cp.interruption_label {
            lines.push(Line::from(vec![
                Span::styled("Pause cause: ", theme.muted),
                Span::styled(i.clone(), theme.warning),
            ]));
        }
        lines.extend([
            Line::from(""),
            Line::from(Span::styled(
                "Note: resuming revalidates checksum, schema, repo, snapshot, model, and policy.",
                theme.muted,
            )),
            Line::from(Span::styled(
                "Interrupted inference restarts from the beginning of its stage.",
                theme.muted,
            )),
        ]);

        let detail_block = Block::default()
            .title(" Checkpoint Details ")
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
        Line::from(vec![
            Span::styled(" ⚠ ", theme.badge_warn),
            Span::raw(" "),
            Span::styled(
                format!("Discard saved checkpoint '{target}'?"),
                theme.warning,
            ),
        ]),
        Line::from(""),
        Line::from("This permanently deletes the saved checkpoint file."),
        Line::from("Any completed stage outputs stored inside it cannot be recovered afterward."),
        Line::from(""),
        Line::from(vec![
            Span::styled(" y / Enter ", theme.badge_warn),
            Span::raw(" Discard    "),
            Span::styled(" n / Esc ", theme.keycap),
            Span::raw(" Keep"),
        ]),
    ];
    let block = Block::default()
        .title(" Confirm Discard Checkpoint ")
        .title_style(theme.warning)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.warning)
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

pub fn render_confirm_cancel(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let lines = vec![
        Line::from(vec![
            Span::styled(" ⚠ ", theme.badge_warn),
            Span::raw(" "),
            Span::styled("Cancel active generation?", theme.warning),
        ]),
        Line::from(""),
        Line::from("Dropping the client stream stops consumption immediately."),
        Line::from("Note: Ollama server-side inference abort is best-effort."),
        Line::from(""),
        Line::from(vec![
            Span::styled(" y / Enter ", theme.badge_warn),
            Span::raw(" Cancel    "),
            Span::styled(" n / Esc ", theme.keycap),
            Span::raw(" Keep running"),
        ]),
    ];
    let block = Block::default()
        .title(" Confirm Cancellation ")
        .title_style(theme.warning)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.warning)
        .padding(Padding::horizontal(1));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
