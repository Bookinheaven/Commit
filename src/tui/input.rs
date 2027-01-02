//! Context-sensitive keyboard input mapping (pure & independently testable).

use crate::tui::state::TuiScreen;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Logical actions triggered by keyboard input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    None,
    MoveUp,
    MoveDown,
    ScrollDetailUp,
    ScrollDetailDown,
    Confirm,
    Back,
    StartGeneration,
    Regenerate,
    SubmitFeedback,
    CancelFeedback,
    StartEditMessage,
    SaveEditMessage,
    CancelEditMessage,
    CopySelected,
    ToggleValidationDetails,
    ToggleRevisionHistory,
    RequestGitCommit,
    RequestGitCommitPush,
    ConfirmGitOperationYes,
    ConfirmGitOperationNo,
    OpenModelSelection,
    OpenSettings,
    QuickCycleProfile,
    QuickToggleStyle,
    SettingsPrev,
    SettingsNext,
    ApplySettingsSession,
    SaveSettingsDefault,
    CancelSettings,
    OpenRecovery,
    SwitchProfileAndRetry,
    ApproveExtendedAndRetry,
    ResumeCheckpoint,
    RequestDiscardCheckpoint,
    ConfirmDiscardYes,
    ConfirmDiscardNo,
    RequestGracefulPause,
    RequestCancelAndPause,
    RequestCancel,
    ConfirmCancelYes,
    ConfirmCancelNo,
    ToggleHelp,
    Quit,
}

/// Map a Crossterm `KeyEvent` into a context-sensitive [`UiAction`].
pub fn map_key_event(screen: TuiScreen, key: KeyEvent) -> UiAction {
    // Global Ctrl+C handling.
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return match screen {
            TuiScreen::Generating | TuiScreen::ConfirmCancel => UiAction::ConfirmCancelYes,
            _ => UiAction::Quit,
        };
    }

    match screen {
        TuiScreen::Help => match key.code {
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                UiAction::Back
            }
            _ => UiAction::None,
        },
        TuiScreen::ConfirmCancel => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => UiAction::ConfirmCancelYes,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => UiAction::ConfirmCancelNo,
            _ => UiAction::None,
        },
        TuiScreen::Overview => match key.code {
            KeyCode::Enter | KeyCode::Char('g') => UiAction::StartGeneration,
            KeyCode::Char('s') => UiAction::OpenSettings,
            KeyCode::Char('p') => UiAction::QuickCycleProfile,
            KeyCode::Char('t') => UiAction::QuickToggleStyle,
            KeyCode::Char('m') => UiAction::OpenModelSelection,
            KeyCode::Char('R') => UiAction::OpenRecovery,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Char('q') | KeyCode::Esc => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::Settings => {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
                return UiAction::SaveSettingsDefault;
            }
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => UiAction::MoveUp,
                KeyCode::Down | KeyCode::Char('j') => UiAction::MoveDown,
                KeyCode::Left | KeyCode::Char('h') => UiAction::SettingsPrev,
                KeyCode::Right | KeyCode::Char('l') | KeyCode::Char(' ') => UiAction::SettingsNext,
                KeyCode::Enter => UiAction::ApplySettingsSession,
                KeyCode::Char('w') => UiAction::SaveSettingsDefault,
                KeyCode::Esc => UiAction::CancelSettings,
                KeyCode::Char('?') => UiAction::ToggleHelp,
                KeyCode::Char('q') => UiAction::CancelSettings,
                _ => UiAction::None,
            }
        }
        TuiScreen::Recovery => match key.code {
            KeyCode::Up | KeyCode::Char('k') => UiAction::MoveUp,
            KeyCode::Down | KeyCode::Char('j') => UiAction::MoveDown,
            KeyCode::Enter | KeyCode::Char('r') => UiAction::ResumeCheckpoint,
            KeyCode::Char('d') => UiAction::RequestDiscardCheckpoint,
            KeyCode::Char('m') => UiAction::OpenModelSelection,
            KeyCode::Esc => UiAction::Back,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::ConfirmDiscardCheckpoint => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => UiAction::ConfirmDiscardYes,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => UiAction::ConfirmDiscardNo,
            _ => UiAction::None,
        },
        TuiScreen::ModelSelection => match key.code {
            KeyCode::Up | KeyCode::Char('k') => UiAction::MoveUp,
            KeyCode::Down | KeyCode::Char('j') => UiAction::MoveDown,
            KeyCode::Enter => UiAction::Confirm,
            KeyCode::Esc => UiAction::Back,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::Generating => match key.code {
            KeyCode::Char('p') => UiAction::RequestGracefulPause,
            KeyCode::Char('P') => UiAction::RequestCancelAndPause,
            KeyCode::Esc | KeyCode::Char('q') => UiAction::RequestCancel,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            _ => UiAction::None,
        },
        TuiScreen::Review => match key.code {
            KeyCode::Up | KeyCode::Char('k') => UiAction::MoveUp,
            KeyCode::Down | KeyCode::Char('j') => UiAction::MoveDown,
            KeyCode::PageUp | KeyCode::Char('K') => UiAction::ScrollDetailUp,
            KeyCode::PageDown | KeyCode::Char('J') => UiAction::ScrollDetailDown,
            KeyCode::Enter => UiAction::Confirm,
            KeyCode::Char('c') => UiAction::CopySelected,
            KeyCode::Char('a') | KeyCode::Char('C') => UiAction::RequestGitCommit,
            KeyCode::Char('U') => UiAction::RequestGitCommitPush,
            KeyCode::Char('v') => UiAction::ToggleValidationDetails,
            KeyCode::Char('h') => UiAction::ToggleRevisionHistory,
            KeyCode::Char('r') => UiAction::Regenerate,
            KeyCode::Char('e') => UiAction::StartEditMessage,
            KeyCode::Char('s') => UiAction::OpenSettings,
            KeyCode::Char('m') => UiAction::OpenModelSelection,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Esc => UiAction::Back,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::RegenerateFeedback => {
            if (key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('s'))
                || (key.modifiers.contains(crossterm::event::KeyModifiers::ALT)
                    && key.code == KeyCode::Enter)
            {
                UiAction::SubmitFeedback
            } else if key.code == KeyCode::Esc {
                UiAction::CancelFeedback
            } else {
                UiAction::None
            }
        }
        TuiScreen::EditMessage => {
            if (key
                .modifiers
                .contains(crossterm::event::KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('s'))
                || (key.modifiers.contains(crossterm::event::KeyModifiers::ALT)
                    && key.code == KeyCode::Enter)
            {
                UiAction::SaveEditMessage
            } else if key.code == KeyCode::Esc {
                UiAction::CancelEditMessage
            } else {
                UiAction::None
            }
        }
        TuiScreen::GitPreview | TuiScreen::GitPushConfirm => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                UiAction::ConfirmGitOperationYes
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                UiAction::ConfirmGitOperationNo
            }
            _ => UiAction::None,
        },
        TuiScreen::GitResult => match key.code {
            KeyCode::Enter | KeyCode::Esc => UiAction::Back,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::Paused => match key.code {
            KeyCode::Char('r') | KeyCode::Enter => UiAction::ResumeCheckpoint,
            KeyCode::Char('R') => UiAction::OpenRecovery,
            KeyCode::Char('g') => UiAction::StartGeneration,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Esc => UiAction::Back,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
        TuiScreen::Error => match key.code {
            KeyCode::Char('s') => UiAction::SwitchProfileAndRetry,
            KeyCode::Char('e') => UiAction::ApproveExtendedAndRetry,
            KeyCode::Char('r') => UiAction::Regenerate,
            KeyCode::Char('R') => UiAction::OpenRecovery,
            KeyCode::Char('m') => UiAction::OpenModelSelection,
            KeyCode::Esc => UiAction::Back,
            KeyCode::Char('?') => UiAction::ToggleHelp,
            KeyCode::Char('q') => UiAction::Quit,
            _ => UiAction::None,
        },
    }
}
