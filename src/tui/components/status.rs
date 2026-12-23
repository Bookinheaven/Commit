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
        let style = match banner.kind {
            BannerKind::Info => theme.accent,
            BannerKind::Success => theme.success,
            BannerKind::Warning => theme.warning,
            BannerKind::Error => theme.error,
        };
        frame.render_widget(
            Paragraph::new(Span::styled(&banner.message, style)),
            rows[0],
        );
    }

    let shortcuts: &[(&str, &str)] = match state.screen {
        TuiScreen::Overview => &[
            ("Enter/g", "Generate"),
            ("m", "Models"),
            ("R", "Recovery"),
            ("?", "Help"),
            ("q", "Quit"),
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
            ("↑/↓/j/k", "Navigate"),
            ("PgUp/PgDn", "Scroll"),
            ("c", "Copy"),
            ("r", "Regenerate"),
            ("m", "Models"),
            ("?", "Help"),
            ("q", "Quit"),
        ],
        TuiScreen::Paused => &[
            ("r/Enter", "Resume"),
            ("R", "Recovery"),
            ("g", "New Run"),
            ("Esc", "Back"),
            ("q", "Quit"),
        ],
        TuiScreen::Error => &[
            ("r", "Retry"),
            ("R", "Recovery"),
            ("m", "Models"),
            ("Esc", "Back"),
            ("q", "Quit"),
        ],
        TuiScreen::Help => &[("Esc/?/q", "Close")],
    };

    let mut spans = Vec::new();
    for (idx, (key, label)) in shortcuts.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("   ", theme.muted));
        }
        spans.push(Span::styled(*key, theme.footer_key));
        spans.push(Span::raw(format!(" {label}")));
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), rows[1]);
}
