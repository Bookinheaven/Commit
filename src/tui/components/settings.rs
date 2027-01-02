//! Dedicated Generation Settings view exposing profile, message style, strategy, model, and workload.

use crate::generation::MessageStyle;
use crate::policy::{ResourceProfile, WorkloadMode};
use crate::tui::state::{TuiState, TuiStrategy};
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

pub fn profile_description(profile: ResourceProfile) -> &'static str {
    match profile {
        ResourceProfile::Simple => "Faster, concise analysis with lower memory and token budgets",
        ResourceProfile::Balanced => "Balanced analysis quality and resource usage (default)",
        ResourceProfile::Quality => "Deeper analysis effort and larger per-request budgets",
    }
}

pub fn style_description(style: MessageStyle) -> &'static str {
    match style {
        MessageStyle::Detailed => "Subject + overview paragraph + implementation bullets",
        MessageStyle::Concise => "Subject + short overview paragraph (no bullet list)",
    }
}

pub fn strategy_description(strategy: TuiStrategy) -> &'static str {
    match strategy {
        TuiStrategy::Auto => "Follow planner (single-pass when small, hierarchical when large)",
        TuiStrategy::Single => "Force single-pass generation",
        TuiStrategy::Hierarchical => "Force sequential multi-unit analysis & synthesis",
    }
}

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let chunks = Layout::vertical([Constraint::Min(9), Constraint::Length(4)]).split(area);
    let draft = &state.settings_draft;
    let model_display = draft.model.as_deref().unwrap_or("auto/select").to_string();

    let rows: Vec<(&str, String, &str, bool)> = vec![
        (
            "Profile",
            format!("{:?}", draft.profile),
            profile_description(draft.profile),
            draft.profile != state.default_profile,
        ),
        (
            "Message Style",
            format!("{:?}", draft.message_style),
            style_description(draft.message_style),
            draft.message_style != state.default_message_style,
        ),
        (
            "Strategy",
            draft.strategy.label().to_string(),
            strategy_description(draft.strategy),
            draft.strategy != TuiStrategy::Auto,
        ),
        (
            "Model",
            model_display,
            "Local Ollama model used for generation (never downloads automatically)",
            draft.model != state.default_model,
        ),
        (
            "Workload Policy",
            format!("{:?}", draft.workload_mode),
            match draft.workload_mode {
                WorkloadMode::Standard => {
                    "Adaptive sequential execution (no arbitrary cumulative limit)"
                }
                WorkloadMode::Extended => "Optional finite session budget (requires approval)",
                WorkloadMode::Custom => "Custom finite session budget (requires approval)",
            },
            draft.workload_mode != state.default_workload_mode,
        ),
    ];

    let mut lines = vec![Line::from(Span::styled(
        "Change values with ←/→ (or h/l/Space). Enter applies to this session only; w or Ctrl+S saves as default.",
        theme.muted,
    ))];
    lines.push(Line::from(""));

    for (idx, (label, value, desc, is_override)) in rows.iter().enumerate() {
        let selected = idx == state.settings_cursor;
        let marker = if selected { "▸ " } else { "  " };
        let origin = if *is_override {
            "  [session]"
        } else {
            "  [default]"
        };
        let label_style = if selected { theme.accent } else { theme.muted };
        let val_style = if selected {
            theme.selected
        } else {
            theme.title
        };
        let origin_style = if *is_override {
            theme.warning
        } else {
            theme.muted
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{marker}{label:<16}"), label_style),
            Span::styled(format!(" ◀ {value} ▶ "), val_style),
            Span::styled(origin, origin_style),
        ]));
        if selected {
            lines.push(Line::from(Span::styled(
                format!("                    {desc}"),
                theme.muted,
            )));
        }
    }

    let config_note = state
        .global_config_path_label
        .as_deref()
        .unwrap_or("platform config.toml");
    let footer_lines = vec![
        Line::from(vec![
            Span::styled("Saved defaults: ", theme.muted),
            Span::raw(format!(
                "profile={:?}  style={:?}  model={}  workload={:?}",
                state.default_profile,
                state.default_message_style,
                state.default_model.as_deref().unwrap_or("auto"),
                state.default_workload_mode,
            )),
        ]),
        Line::from(Span::styled(
            format!("Config file: {config_note}  (updated only when you press w or Ctrl+S)"),
            theme.muted,
        )),
    ];

    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(" Generation Settings ")
                .title_style(theme.section_heading)
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme.border_focus)
                .padding(Padding::horizontal(1)),
        ),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(footer_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .title(" Defaults & Persistence ")
                    .title_style(theme.muted)
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(theme.border)
                    .padding(Padding::horizontal(1)),
            ),
        chunks[1],
    );
}
