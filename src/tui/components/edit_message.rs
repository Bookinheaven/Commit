//! Multiline inline commit-message editor for authoritative user-authored edits.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let rows = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(6),
        Constraint::Length(3),
    ])
    .split(area);

    let target_label = match state.edit_target_index {
        Some(idx) => format!("Editing commit message (based on candidate #{})", idx + 1),
        None => "Editing commit message".to_string(),
    };
    let header_lines = vec![
        Line::from(Span::styled(target_label, theme.title)),
        Line::from(Span::styled(
            "Your exact text is preserved verbatim — no auto-rewriting or LLM regeneration will run.",
            theme.muted,
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Edit Commit Message (USER EDITED) ")
                    .title_style(theme.section_heading)
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(theme.border)
                    .padding(Padding::horizontal(1)),
            ),
        rows[0],
    );

    let char_count = state.edit_input.chars().count();
    let mut with_cursor = String::with_capacity(state.edit_input.len() + 4);
    let mut inserted = false;
    for (idx, ch) in state.edit_input.chars().enumerate() {
        if idx == state.edit_cursor_char {
            with_cursor.push('▏');
            inserted = true;
        }
        with_cursor.push(ch);
    }
    if !inserted {
        with_cursor.push('▏');
    }

    let box_block = Block::default()
        .title(format!(" Message (multiline · {char_count} chars) "))
        .title_style(theme.accent)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border_focus)
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(with_cursor)
            .wrap(Wrap { trim: false })
            .block(box_block),
        rows[1],
    );

    let footer = vec![
        Line::from(Span::styled(
            "Saving marks this version USER EDITED and preserves the original LLM candidate in history (h).",
            theme.muted,
        )),
        Line::from(Span::styled(
            "Stylistic warnings are informational only. Explicit Git approval is still required to commit.",
            theme.muted,
        )),
    ];
    frame.render_widget(Paragraph::new(footer).wrap(Wrap { trim: false }), rows[2]);
}
