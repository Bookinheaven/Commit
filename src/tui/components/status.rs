//! Contextual footer bar with keyboard shortcuts and transient status banner.

use crate::tui::state::{BannerKind, TuiScreen, TuiState};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(area);

    if let Some(banner) = &state.banner {
        let (icon, style) = match banner.kind {
            BannerKind::Info => ("ℹ ", theme.accent),
            BannerKind::Success => ("✔ ", theme.success),
            BannerKind::Warning => ("⚠ ", theme.warning),
            BannerKind::Error => ("✖ ", theme.error),
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(icon, style),
                Span::styled(&banner.message, style),
            ])),
            rows[0],
        );
    }

    let shortcuts: &[(&str, &str)] = match state.screen {
        TuiScreen::Overview => &[
            ("Enter/g", "Generate"),
            ("s", "Settings"),
            ("p", "Profile"),
            ("t", "Style"),
            ("m", "Models"),
            ("R", "Recovery"),
            ("?", "Help"),
            ("q", "Quit"),
        ],
        TuiScreen::Settings => &[
            ("↑/↓/j/k", "Select"),
            ("←/→/h/l/Space", "Change"),
            ("Enter", "Apply Session"),
            ("w/Ctrl+S", "Save Default"),
            ("Esc", "Cancel"),
        ],
        TuiScreen::ModelSelection => &[
            ("↑/↓/j/k", "Navigate"),
            ("Enter", "Select"),
            ("Esc", "Back"),
            ("?", "Help"),
        ],
        TuiScreen::Recovery => &[
            ("↑/↓/j/k", "Navigate"),
            ("Enter/r", "Resume"),
            ("d", "Discard"),
            ("Esc", "Back"),
            ("?", "Help"),
        ],
        TuiScreen::ConfirmDiscardCheckpoint => &[("y/Enter", "Confirm Discard"), ("n/Esc", "Keep")],
        TuiScreen::Generating => &[
            ("p", "Pause"),
            ("P", "Cancel+Pause"),
            ("Esc/q", "Cancel"),
            ("Ctrl+C", "Force Cancel"),
        ],
        TuiScreen::ConfirmCancel => &[("y/Enter", "Confirm Cancel"), ("n/Esc", "Continue")],
        TuiScreen::Review => &[
            ("↑/↓/j/k", "Nav"),
            ("a/C", "Accept&Commit"),
            ("e", "Edit"),
            ("r", "Revise"),
            ("s", "Settings"),
            ("c", "Copy"),
            ("v", "Warnings"),
            ("h", "History"),
            ("?", "Help"),
        ],
        TuiScreen::EditMessage => &[
            ("Ctrl+S / Alt+Enter", "Save User Edit"),
            ("Enter", "Newline"),
            ("←/→/Home/End", "Cursor"),
            ("Esc", "Cancel"),
        ],
        TuiScreen::RegenerateFeedback => &[
            ("Ctrl+S / Alt+Enter", "Submit"),
            ("Enter", "Newline"),
            ("←/→/Home/End", "Cursor"),
            ("Esc", "Cancel"),
        ],
        TuiScreen::GitPreview | TuiScreen::GitPushConfirm => {
            &[("y/Enter", "Confirm"), ("n/Esc", "Cancel")]
        }
        TuiScreen::GitResult => &[("Enter/Esc", "Return"), ("q", "Quit")],
        TuiScreen::Paused => &[
            ("r/Enter", "Resume"),
            ("R", "Recovery"),
            ("g", "New Run"),
            ("Esc", "Back"),
            ("q", "Quit"),
        ],
        TuiScreen::Error => {
            if state
                .last_result
                .as_ref()
                .and_then(|r| r.diagnostics.profile_recovery.as_ref())
                .is_some_and(|rec| rec.extended_approval_preview.is_some())
            {
                &[
                    ("e", "Approve Extended"),
                    ("s", "Switch Profile"),
                    ("r", "Retry"),
                    ("R", "Recovery"),
                    ("m", "Models"),
                    ("Esc", "Back"),
                    ("q", "Quit"),
                ]
            } else if state
                .last_result
                .as_ref()
                .and_then(|r| r.diagnostics.profile_recovery.as_ref())
                .is_some_and(|rec| !rec.alternatives.is_empty())
            {
                &[
                    ("s", "Switch Profile"),
                    ("r", "Retry"),
                    ("R", "Recovery"),
                    ("m", "Models"),
                    ("Esc", "Back"),
                    ("q", "Quit"),
                ]
            } else {
                &[
                    ("r", "Retry"),
                    ("R", "Recovery"),
                    ("m", "Models"),
                    ("Esc", "Back"),
                    ("q", "Quit"),
                ]
            }
        }
        TuiScreen::Help => &[("Esc/?/q", "Close")],
    };

    let mut spans = Vec::new();
    for (idx, (key, label)) in shortcuts.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ", theme.muted));
        }
        spans.push(Span::styled(format!(" {key} "), theme.keycap));
        spans.push(Span::styled(format!(" {label}"), theme.muted));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), rows[1]);
}
