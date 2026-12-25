//! Event types handled inside the TUI's async `tokio::select!` loop.

use crate::generation::GenerationResult;
use crate::supervisor::OperationEvent;
use crossterm::event::Event as CrosstermEvent;

/// Multiplexed events consumed by [`crate::tui::app::TuiApp`].
#[derive(Debug)]
pub enum TuiEvent {
    Terminal(CrosstermEvent),
    Tick,
    Operation(OperationEvent),
    GenerationFinished(GenerationResult),
}
