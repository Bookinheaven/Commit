//! Contextual keyboard shortcut help screen.

use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

pub fn render(frame: &mut Frame<'_>, area: Rect, theme: &TuiTheme) {
    let entries = [
        ("↑ / k", "Move selection up"),
        ("↓ / j", "Move selection down"),
        ("PgUp / K", "Scroll candidate message up"),
        ("PgDn / J", "Scroll candidate message down"),
        ("Enter", "Select / confirm / start generation"),
        ("g", "Start generation from Overview"),
        ("c", "Copy full selected commit message (body + footers)"),
        ("r", "Generate another candidate (or retry)"),
        ("m", "Open local model selector"),
        ("R", "Open checkpoint recovery screen"),
        ("d", "Discard selected checkpoint (asks confirmation)"),
        (
            "p / P",
            "Graceful pause / Cancel-and-pause during generation",
        ),
        ("Esc", "Go back or request cancellation"),
        ("Ctrl+C", "Cancel active operation (or quit when idle)"),
        ("?", "Toggle this help screen"),
        ("q", "Quit (asks confirmation if generation is active)"),
    ];

    let lines: Vec<Line<'_>> = entries
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<10}"), theme.footer_key),
                Span::raw(*d),
            ])
        })
        .collect();

    let block = Block::default()
        .title(" Keyboard Help ")
        .borders(Borders::TOP)
        .border_style(theme.border);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}
