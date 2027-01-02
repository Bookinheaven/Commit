//! Top header bar summarizing version, repository, model, profile, and status.

use crate::tui::state::{TuiScreen, TuiState};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let model = state.selected_model.as_deref().unwrap_or("unselected");
    let phase_lower = state.current_phase.to_ascii_lowercase();
    let (pill_label, pill_style) = match state.screen {
        TuiScreen::Generating if phase_lower.contains("thermal") => {
            (" THERMAL PAUSE ", theme.badge_warn)
        }
        TuiScreen::Generating => (" GENERATING ", theme.badge_info),
        TuiScreen::Paused => (" PAUSED ", theme.badge_warn),
        TuiScreen::Error => (" ERROR ", theme.badge_err),
        TuiScreen::Review => (" REVIEW ", theme.badge_ok),
        TuiScreen::RegenerateFeedback => (" REVISE ", theme.badge_info),
        TuiScreen::EditMessage => (" EDITING ", theme.badge_warn),
        TuiScreen::GitPreview | TuiScreen::GitPushConfirm => (" CONFIRM ", theme.badge_warn),
        TuiScreen::GitResult => (" GIT ", theme.badge_ok),
        TuiScreen::Recovery | TuiScreen::ConfirmDiscardCheckpoint => {
            (" RECOVERY ", theme.badge_warn)
        }
        TuiScreen::ModelSelection => (" MODELS ", theme.badge_info),
        TuiScreen::Settings => (" SETTINGS ", theme.badge_info),
        TuiScreen::ConfirmCancel => (" CANCEL? ", theme.badge_warn),
        TuiScreen::Help => (" HELP ", theme.badge_info),
        TuiScreen::Overview => (" READY ", theme.badge_ok),
    };

    let pill_w = (pill_label.len() as u16).min(area.width);
    let cols = Layout::horizontal([Constraint::Min(10), Constraint::Length(pill_w)]).split(area);

    let left = Line::from(vec![
        Span::styled(format!(" Commit v{} ", state.app_version), theme.header_bg),
        Span::styled("  ", theme.muted),
        Span::styled(state.repo.repo_label.clone(), theme.title),
        Span::styled(format!(" ({})", state.repo.head_label), theme.muted),
        Span::styled("  ·  ", theme.muted),
        Span::styled(format!("{:?}", state.profile), theme.accent),
        Span::styled("  ·  ", theme.muted),
        Span::styled(format!("{:?}", state.message_style), theme.accent),
        Span::styled("  ·  ", theme.muted),
        Span::styled(model.to_string(), theme.normal),
    ]);
    frame.render_widget(Paragraph::new(left), cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(pill_label, pill_style))),
        cols[1],
    );
}
