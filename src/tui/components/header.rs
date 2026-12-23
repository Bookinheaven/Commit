//! Top header bar summarizing version, repository, model, profile, and status.

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let model = state.selected_model.as_deref().unwrap_or("unselected");
    let line = Line::from(vec![
        Span::styled(format!("Commit v{}", state.app_version), theme.header_bg),
        Span::styled("  ·  ", theme.muted),
        Span::raw(state.repo.repo_label.clone()),
        Span::styled("  ·  ", theme.muted),
        Span::styled(format!("{:?}", state.profile), theme.accent),
        Span::styled("  ·  ", theme.muted),
        Span::raw(format!("model:{model}")),
        Span::styled("  ·  ", theme.muted),
        Span::raw(state.current_phase.clone()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}
