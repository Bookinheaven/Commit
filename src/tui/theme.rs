//! Centralized restrained default theme for Commit's TUI.
//!
//! Keeps colors and styles out of individual components so future theme
//! customization stays clean without hardcoding palettes everywhere.

use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy)]
pub struct TuiTheme {
    pub header_bg: Style,
    pub accent: Style,
    pub muted: Style,
    pub normal: Style,
    pub selected: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    pub border: Style,
    pub footer_key: Style,
    pub title: Style,
}

impl Default for TuiTheme {
    fn default() -> Self {
        Self {
            header_bg: Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
            accent: Style::default().fg(Color::Cyan),
            muted: Style::default().fg(Color::DarkGray),
            normal: Style::default(),
            selected: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            success: Style::default().fg(Color::Green),
            warning: Style::default().fg(Color::Yellow),
            error: Style::default().fg(Color::Red),
            border: Style::default().fg(Color::DarkGray),
            footer_key: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            title: Style::default().add_modifier(Modifier::BOLD),
        }
    }
}
