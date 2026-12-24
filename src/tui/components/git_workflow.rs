//! Git workflow preview, confirmation, and result screens for the TUI.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

pub fn render_preview(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let mut lines = Vec::new();
    let title = if state.git_push_after_commit {
        " Confirm Commit (Step 1 of 2 — Push Requires Separate Approval) "
    } else {
        " Confirm Git Operation "
    };

    if let Some(preview) = &state.git_preview {
        lines.push(Line::from(Span::styled(
            preview.summary.clone(),
            theme.title,
        )));
        lines.push(Line::from(""));
        for d in &preview.details {
            lines.push(Line::from(d.clone()));
        }
        if !preview.warnings.is_empty() {
            lines.push(Line::from(""));
            for w in &preview.warnings {
                lines.push(Line::from(Span::styled(
                    format!("⚠ warning: {w}"),
                    theme.warning,
                )));
            }
        }
        if let Some(plan) = &state.git_pending_plan
            && let Some(msg) = &plan.commit_message
        {
            let rule_len = area.width.saturating_sub(6).clamp(12, 64) as usize;
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Proposed commit message",
                theme.accent,
            )));
            lines.push(Line::from(Span::styled("─".repeat(rule_len), theme.border)));
            for l in msg.lines() {
                lines.push(Line::from(l.to_string()));
            }
            lines.push(Line::from(Span::styled("─".repeat(rule_len), theme.border)));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(" y / Enter ", theme.badge_warn),
            Span::raw(" Execute    "),
            Span::styled(" n / Esc ", theme.keycap),
            Span::raw(" Cancel"),
        ]));
    } else {
        lines.push(Line::from(Span::styled(
            "No pending Git operation plan.",
            theme.muted,
        )));
    }

    let block = Block::default()
        .title(title)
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

pub fn render_push_confirm(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let mut lines = Vec::new();
    if let Some(res) = &state.git_last_result
        && let Some(oid) = &res.commit_oid
    {
        lines.push(Line::from(vec![
            Span::styled(" ✔ ", theme.badge_ok),
            Span::raw(" "),
            Span::styled(
                format!(
                    "Local commit created and verified: {}",
                    &oid[..oid.len().min(8)]
                ),
                theme.success,
            ),
        ]));
        lines.push(Line::from(""));
    }
    if let Some(preview) = &state.git_preview {
        lines.push(Line::from(Span::styled(
            preview.summary.clone(),
            theme.title,
        )));
        lines.push(Line::from(""));
        for d in &preview.details {
            lines.push(Line::from(d.clone()));
        }
        if !preview.warnings.is_empty() {
            lines.push(Line::from(""));
            for w in &preview.warnings {
                lines.push(Line::from(Span::styled(
                    format!("⚠ warning: {w}"),
                    theme.warning,
                )));
            }
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(" y / Enter ", theme.badge_warn),
        Span::raw(" Push (non-force)    "),
        Span::styled(" n / Esc ", theme.keycap),
        Span::raw(" Keep local commit"),
    ]));

    let block = Block::default()
        .title(" Confirm Push (Step 2 of 2) ")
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

pub fn render_result(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let mut lines = Vec::new();
    let mut is_ok = false;
    if let Some(res) = &state.git_last_result {
        is_ok = res.state == crate::git_workflow::GitOperationState::Completed;
        let (pill, style) = if is_ok {
            (" ✔ ", theme.badge_ok)
        } else {
            (" ✖ ", theme.badge_err)
        };
        let text_style = if is_ok { theme.success } else { theme.error };
        lines.push(Line::from(vec![
            Span::styled(pill, style),
            Span::raw(" "),
            Span::styled(res.message.clone(), text_style),
        ]));
        lines.push(Line::from(""));
        if let Some(br) = &res.branch {
            lines.push(Line::from(vec![
                Span::styled("Branch  ", theme.muted),
                Span::raw(br.clone()),
            ]));
        }
        if let Some(oid) = &res.commit_oid {
            lines.push(Line::from(vec![
                Span::styled("Commit  ", theme.muted),
                Span::raw(oid.clone()),
            ]));
        }
        if let (Some(rem), Some(dest)) = (&res.remote, &res.destination_branch) {
            lines.push(Line::from(vec![
                Span::styled("Remote  ", theme.muted),
                Span::raw(format!("{rem}/{dest}")),
            ]));
        }
        for w in &res.warnings {
            lines.push(Line::from(Span::styled(
                format!("⚠ warning: {w}"),
                theme.warning,
            )));
        }
        if let Some(hint) = &res.recovery_hint {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                format!("hint: {hint}"),
                theme.accent,
            )));
        }
    } else if let Some(err) = &state.error_detail {
        lines.push(Line::from(Span::styled(err.clone(), theme.error)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Press Enter or Esc to return.",
        theme.muted,
    )));

    let block = Block::default()
        .title(" Git Operation Result ")
        .title_style(if is_ok { theme.success } else { theme.error })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if is_ok { theme.success } else { theme.error })
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}
