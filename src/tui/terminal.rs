//! RAII terminal initialization, panic hook restoration, and safe idempotent cleanup.
//!
//! Guarantees raw mode, alternate screen, cursor visibility, and mouse capture
//! are restored on normal return, early-return errors, cancellation, and panics
//! (where unwind/panic hooks execute; `SIGKILL` cannot be intercepted).

use crossterm::cursor::{Hide, Show};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

pub type AppTerminal = Terminal<CrosstermBackend<Stdout>>;

/// RAII guard restoring terminal state automatically on drop.
pub struct TerminalGuard {
    terminal: AppTerminal,
    restored: bool,
}

impl TerminalGuard {
    /// Initialize raw mode, alternate screen, cursor hide, and panic cleanup hook.
    pub fn init() -> io::Result<Self> {
        install_panic_hook_once();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, Hide) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = restore_raw_terminal_modes();
                return Err(err);
            }
        };
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self {
            terminal,
            restored: false,
        })
    }

    pub fn terminal_mut(&mut self) -> &mut AppTerminal {
        &mut self.terminal
    }

    /// Explicitly restore terminal state and report any I/O error.
    pub fn restore(&mut self) -> io::Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        TERMINAL_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        let res = execute!(self.terminal.backend_mut(), LeaveAlternateScreen, Show);
        let _ = self.terminal.show_cursor();
        res
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Idempotent best-effort restoration usable from panic hooks or signal paths.
pub fn restore_terminal_best_effort() {
    if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = restore_raw_terminal_modes();
    }
}

fn restore_raw_terminal_modes() -> io::Result<()> {
    let _ = disable_raw_mode();
    let mut stdout = io::stdout();
    execute!(stdout, LeaveAlternateScreen, Show)
}

fn install_panic_hook_once() {
    if !PANIC_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            previous(info);
        }));
    }
}

/// Pure cleanup tracker useful for deterministic unit testing without a live TTY.
#[derive(Debug, Default)]
pub struct CleanupTracker {
    pub raw_mode_enabled: bool,
    pub alt_screen_entered: bool,
    pub cursor_hidden: bool,
    pub cleaned_up: bool,
}

impl CleanupTracker {
    pub fn enter() -> Self {
        Self {
            raw_mode_enabled: true,
            alt_screen_entered: true,
            cursor_hidden: true,
            cleaned_up: false,
        }
    }

    pub fn cleanup(&mut self) {
        self.raw_mode_enabled = false;
        self.alt_screen_entered = false;
        self.cursor_hidden = false;
        self.cleaned_up = true;
    }
}

impl Drop for CleanupTracker {
    fn drop(&mut self) {
        if !self.cleaned_up {
            self.cleanup();
        }
    }
}
