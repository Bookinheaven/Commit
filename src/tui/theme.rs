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
    pub border_focus: Style,
    pub footer_key: Style,
    pub keycap: Style,
    pub title: Style,
    pub section_heading: Style,
    pub badge_ok: Style,
    pub badge_warn: Style,
    pub badge_err: Style,
    pub badge_info: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_mod: Style,
    pub diff_rename: Style,
}

impl Default for TuiTheme {
    fn default() -> Self {
        Self {
            header_bg: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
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
            border_focus: Style::default().fg(Color::Cyan),
            footer_key: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            keycap: Style::default()
                .fg(Color::Black)
                .bg(Color::Gray)
                .add_modifier(Modifier::BOLD),
            title: Style::default().add_modifier(Modifier::BOLD),
            section_heading: Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
            badge_ok: Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
            badge_warn: Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            badge_err: Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
            badge_info: Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            diff_add: Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            diff_del: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            diff_mod: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            diff_rename: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        }
    }
}
