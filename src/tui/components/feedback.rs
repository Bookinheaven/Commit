//! Multiline feedback-entry view for feedback-guided commit message regeneration.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let rows = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(3),
    ])
    .split(area);

    let target_label = match (state.feedback_target_index, &state.feedback_target_subject) {
        (Some(idx), Some(subj)) => format!("Revising candidate #{}: {subj}", idx + 1),
        (_, Some(subj)) => format!("Revising candidate: {subj}"),
        _ => "Revising selected candidate".to_string(),
    };
    let header_lines = vec![
        Line::from(Span::styled(target_label, theme.title)),
        Line::from(Span::styled(
            "Optional guidance — staged Git diff remains authoritative; leave blank to retry cleanly.",
            theme.muted,
        )),
    ];
    frame.render_widget(
        Paragraph::new(header_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Regenerate With Feedback ")
                    .title_style(theme.section_heading)
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(theme.border)
                    .padding(Padding::horizontal(1)),
            ),
        rows[0],
    );

    // Render multiline text with an explicit visible cursor marker at `feedback_cursor_char`.
    let char_count = state.feedback_input.chars().count();
    let mut with_cursor = String::with_capacity(state.feedback_input.len() + 4);
    let mut inserted = false;
    for (idx, ch) in state.feedback_input.chars().enumerate() {
        if idx == state.feedback_cursor_char {
            with_cursor.push('▏');
            inserted = true;
        }
        with_cursor.push(ch);
    }
    if !inserted {
        with_cursor.push('▏');
    }

    let box_block = Block::default()
        .title(format!(" Feedback (multiline · {char_count} chars) "))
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

    let examples = vec![
        Line::from(Span::styled(
            "Try: \"Use fix instead of feat\" · \"Be more specific about auth changes\" · \"Remove repetitive bullets\"",
            theme.muted,
        )),
        Line::from(Span::styled(
            "Original candidate is kept so you can compare and pick either version.",
            theme.muted,
        )),
    ];
    frame.render_widget(Paragraph::new(examples).wrap(Wrap { trim: false }), rows[2]);
}
