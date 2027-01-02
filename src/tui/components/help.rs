//! Contextual keyboard shortcut help screen.

use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

pub fn render(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Generation & Settings",
            &[
                ("Enter / g", "Start generation from Overview"),
                (
                    "s",
                    "Open Generation Settings (Profile/Style/Strategy/Model)",
                ),
                ("p", "Quick-cycle Profile (Simple / Balanced / Quality)"),
                ("t", "Quick-toggle Style (Detailed / Concise)"),
                ("m", "Open local model selector"),
                ("r", "Regenerate with optional feedback (or retry)"),
                (
                    "p / P",
                    "Graceful pause / cancel-and-pause (while generating)",
                ),
                ("R", "Open checkpoint recovery screen"),
                ("d", "Discard selected checkpoint (asks confirm)"),
            ],
        ),
        (
            "Review & Git Workflow",
            &[
                ("a / C", "Accept & preview Git commit (warnings allowed)"),
                ("U", "Accept, commit, then confirm push separately"),
                ("e", "Edit commit message (USER EDITED, verbatim)"),
                ("r", "Revise selected candidate with feedback"),
                ("c", "Copy full message (subject + body + footers)"),
                ("v", "Toggle full validation warnings & details"),
                ("h", "Toggle collapsed revision history"),
                ("PgUp / K", "Scroll candidate message up"),
                ("PgDn / J", "Scroll candidate message down"),
            ],
        ),
        (
            "Navigation & Safety",
            &[
                ("↑/k  ↓/j", "Move selection up / down"),
                ("Esc", "Go back or request cancellation"),
                ("Ctrl+C", "Cancel active operation (or quit when idle)"),
                ("?", "Toggle this help screen"),
                ("q", "Quit (asks confirmation if active)"),
            ],
        ),
    ];

    let outer = Block::default()
        .title(" Keyboard Shortcuts ")
        .title_style(theme.section_heading)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border)
        .padding(Padding::horizontal(1));
    let inner = outer.inner(area);
    frame.render_widget(outer, area);

    let cols = if inner.width >= 78 {
        Layout::horizontal([Constraint::Percentage(52), Constraint::Percentage(48)]).split(inner)
    } else {
        Layout::vertical([Constraint::Min(1), Constraint::Length(0)]).split(inner)
    };

    let render_group = |title: &str, items: &[(&str, &str)]| -> Vec<Line<'static>> {
        let mut out = vec![Line::from(Span::styled(title.to_string(), theme.accent))];
        for (k, d) in items {
            out.push(Line::from(vec![
                Span::styled(format!(" {k:<10}"), theme.footer_key),
                Span::raw((*d).to_string()),
            ]));
        }
        out.push(Line::from(""));
        out
    };

    if inner.width >= 78 {
        let mut left = render_group(sections[0].0, sections[0].1);
        left.extend(render_group(sections[2].0, sections[2].1));
        let mut right = render_group(sections[1].0, sections[1].1);
        right.push(Line::from(Span::styled("Safety Guarantees", theme.accent)));
        right.push(Line::from(Span::styled(
            " • Only staged Git changes are analyzed.",
            theme.muted,
        )));
        right.push(Line::from(Span::styled(
            " • Commits and pushes always ask approval.",
            theme.muted,
        )));
        right.push(Line::from(Span::styled(
            " • CPU thermal spike (>= 95°C) auto-pauses & cools.",
            theme.muted,
        )));
        frame.render_widget(Paragraph::new(left).wrap(Wrap { trim: false }), cols[0]);
        frame.render_widget(Paragraph::new(right).wrap(Wrap { trim: false }), cols[1]);
    } else {
        let mut all = Vec::new();
        for (title, items) in sections {
            all.extend(render_group(title, items));
        }
        frame.render_widget(Paragraph::new(all).wrap(Wrap { trim: false }), inner);
    }
}
