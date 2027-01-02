//! Responsive Ratatui layout dispatcher with small-terminal degradation.

use crate::tui::components;
use crate::tui::state::{TuiScreen, TuiState};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::widgets::{Paragraph, Wrap};

/// Render the active screen cleanly, simplifying layout if the terminal is very small.
pub fn render_app(frame: &mut Frame<'_>, state: &TuiState, theme: &TuiTheme) {
    let area = frame.area();
    if area.width < 32 || area.height < 8 {
        let msg = format!(
            "Commit v{} — terminal too small ({}x{}). Resize.",
            state.app_version, area.width, area.height
        );
        frame.render_widget(
            Paragraph::new(msg)
                .wrap(Wrap { trim: false })
                .style(theme.warning),
            area,
        );
        return;
    }

    let layout = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(2),
    ])
    .split(area);

    components::header::render(frame, layout[0], state, theme);

    match state.screen {
        TuiScreen::Overview => {
            components::diagnostics::render_overview(frame, layout[1], state, theme)
        }
        TuiScreen::ModelSelection => {
            components::diagnostics::render_models(frame, layout[1], state, theme)
        }
        TuiScreen::Settings => components::settings::render(frame, layout[1], state, theme),
        TuiScreen::Recovery => {
            components::diagnostics::render_recovery(frame, layout[1], state, theme)
        }
        TuiScreen::ConfirmDiscardCheckpoint => {
            components::diagnostics::render_confirm_discard(frame, layout[1], state, theme)
        }
        TuiScreen::Generating => components::generation::render(frame, layout[1], state, theme),
        TuiScreen::ConfirmCancel => {
            components::diagnostics::render_confirm_cancel(frame, layout[1], theme)
        }
        TuiScreen::Review => components::candidates::render(frame, layout[1], state, theme),
        TuiScreen::RegenerateFeedback => {
            components::feedback::render(frame, layout[1], state, theme)
        }
        TuiScreen::EditMessage => components::edit_message::render(frame, layout[1], state, theme),
        TuiScreen::GitPreview => {
            components::git_workflow::render_preview(frame, layout[1], state, theme)
        }
        TuiScreen::GitPushConfirm => {
            components::git_workflow::render_push_confirm(frame, layout[1], state, theme)
        }
        TuiScreen::GitResult => {
            components::git_workflow::render_result(frame, layout[1], state, theme)
        }
        TuiScreen::Paused => components::diagnostics::render_paused(frame, layout[1], state, theme),
        TuiScreen::Error => components::diagnostics::render_error(frame, layout[1], state, theme),
        TuiScreen::Help => components::help::render(frame, layout[1], theme),
    }

    components::status::render(frame, layout[2], state, theme);
}
