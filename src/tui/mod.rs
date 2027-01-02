//! Interactive keyboard-first Ratatui terminal interface (ADR-005).

pub mod app;
pub mod clipboard;
pub mod components;
pub mod event;
pub mod input;
pub mod state;
pub mod terminal;
pub mod theme;
pub mod ui;

pub use app::{handle_edit_message_key, handle_feedback_key, load_repo_summary, run_tui};
pub use clipboard::{ArboardClipboard, ClipboardBackend};
pub use input::{UiAction, map_key_event};
pub use state::{
    BannerKind, GenerationSettingsDraft, StatusBanner, TuiModelItem, TuiRepoSummary, TuiScreen,
    TuiState, TuiStrategy, phase_label,
};
pub use terminal::{CleanupTracker, TerminalGuard, restore_terminal_best_effort};
pub use theme::TuiTheme;
pub use ui::render_app;
