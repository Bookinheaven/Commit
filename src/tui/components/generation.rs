//! Active generation progress view (real phases, elapsed time, live preview, no fake percentages).

use crate::tui::state::TuiState;
use crate::tui::theme::TuiTheme;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Wrap};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render(frame: &mut Frame<'_>, area: Rect, state: &TuiState, theme: &TuiTheme) {
    let chunks = Layout::vertical([Constraint::Length(6), Constraint::Min(3)]).split(area);

    let elapsed_secs = state.elapsed.as_secs_f32();
    let is_thermal_pause = state.current_phase.to_ascii_lowercase().contains("thermal");
    let spinner = if is_thermal_pause {
        "⏸"
    } else {
        let idx = ((state.elapsed.as_millis() / 100) as usize) % SPINNER.len();
        SPINNER[idx]
    };
    let phase_style = if is_thermal_pause {
        theme.warning
    } else {
        theme.accent
    };
    let tok_info = match (state.live_input_tokens, state.live_output_tokens) {
        (Some(i), Some(o)) => format!("in={i}  out={o} (provider-reported)"),
        (Some(i), None) => format!("in={i} (provider-reported)"),
        (None, Some(o)) => format!("out={o} (provider-reported)"),
        (None, None) => "awaiting provider metrics".to_string(),
    };
    let cancel_note = if state.cancel_requested {
        "  [cancelling; server-side abort is best-effort]"
    } else {
        ""
    };
    let dropped_note = if state.dropped_events > 0 {
        format!("  [{} display event(s) dropped]", state.dropped_events)
    } else {
        String::new()
    };

    let mut info_lines = vec![
        Line::from(vec![
            Span::styled(format!("{spinner} "), phase_style),
            Span::styled(&state.current_phase, phase_style),
            Span::styled(cancel_note, theme.warning),
        ]),
        Line::from(vec![
            Span::styled("Model   ", theme.muted),
            Span::raw(state.selected_model.as_deref().unwrap_or("auto/evaluating")),
            Span::styled("   Elapsed   ", theme.muted),
            Span::styled(format!("{elapsed_secs:.1}s"), theme.title),
            Span::styled(dropped_note, theme.warning),
        ]),
        Line::from(vec![
            Span::styled("Tokens  ", theme.muted),
            Span::styled(tok_info, theme.muted),
        ]),
    ];
    if is_thermal_pause {
        info_lines.push(Line::from(Span::styled(
            "Cooling down safely — generation restarts automatically once CPU temperature drops.",
            theme.muted,
        )));
    }

    let info_block = Block::default()
        .title(if is_thermal_pause {
            " Thermal Cooldown "
        } else {
            " Generation "
        })
        .title_style(if is_thermal_pause {
            theme.warning
        } else {
            theme.section_heading
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(if is_thermal_pause {
            theme.warning
        } else {
            theme.border_focus
        })
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(info_lines)
            .wrap(Wrap { trim: false })
            .block(info_block),
        chunks[0],
    );

    let preview_lines = if state.streaming_preview.is_empty() {
        vec![Line::from(Span::styled(
            if is_thermal_pause {
                "Waiting for CPU cooldown before restarting stage…"
            } else {
                "Waiting for model stream output…"
            },
            theme.muted,
        ))]
    } else {
        format_stream_preview(&state.streaming_preview, theme)
    };
    let preview_block = Block::default()
        .title(" Live Stream Preview (unvalidated) ")
        .title_style(theme.section_heading)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.border)
        .padding(Padding::horizontal(1));
    frame.render_widget(
        Paragraph::new(preview_lines)
            .wrap(Wrap { trim: false })
            .block(preview_block),
        chunks[1],
    );
}

/// Format an incomplete or complete streamed JSON commit response into readable preview lines.
///
/// Display-only: never alters authoritative parsing or validation.
fn format_stream_preview(raw: &str, theme: &TuiTheme) -> Vec<Line<'static>> {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return raw.lines().map(|l| Line::from(l.to_string())).collect();
    }

    let subject = extract_partial_json_string(trimmed, "subject")
        .or_else(|| {
            let t = extract_partial_json_string(trimmed, "type")?;
            let d = extract_partial_json_string(trimmed, "title")
                .or_else(|| extract_partial_json_string(trimmed, "description"))
                .unwrap_or_default();
            let sc = extract_partial_json_string(trimmed, "scope")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let scope_part = sc.map(|s| format!("({s})")).unwrap_or_default();
            if t.is_empty() && d.is_empty() {
                None
            } else {
                Some(format!("{t}{scope_part}: {d}"))
            }
        })
        .or_else(|| extract_partial_json_string(trimmed, "group_purpose"));
    let overview = extract_partial_json_string(trimmed, "overview");
    let bullets = {
        let b = extract_partial_json_string_array(trimmed, "bullets");
        if !b.is_empty() {
            b
        } else {
            let bt = extract_partial_json_string_array(trimmed, "bullet_texts");
            if !bt.is_empty() {
                bt
            } else {
                extract_partial_json_string_array(trimmed, "changes")
            }
        }
    };
    let body = extract_partial_json_string(trimmed, "body");
    let mut lines = Vec::new();

    if let Some(subj) = subject
        && !subj.is_empty()
    {
        lines.push(Line::from(Span::styled(subj, theme.title)));
    }
    if let Some(ov) = overview
        && !ov.is_empty()
    {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        for line in ov.lines() {
            lines.push(Line::from(line.to_string()));
        }
    }
    if !bullets.is_empty() {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        for item in bullets {
            if item.starts_with("- ") || item.starts_with("* ") {
                lines.push(Line::from(item));
            } else {
                lines.push(Line::from(format!("- {item}")));
            }
        }
    } else if let Some(b) = body
        && !b.is_empty()
    {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        for line in b.lines() {
            lines.push(Line::from(line.to_string()));
        }
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "Receiving structured response...",
            theme.muted,
        )));
    }

    lines
}

/// Extract elements of a JSON string array for top-level `key`, supporting incomplete streams.
fn extract_partial_json_string_array(json: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let Some(key_pos) = json.find(&needle) else {
        return Vec::new();
    };
    let Some(rest) = json[key_pos + needle.len()..]
        .trim_start()
        .strip_prefix(':')
        .map(str::trim_start)
        .and_then(|s| s.strip_prefix('['))
    else {
        return Vec::new();
    };

    let mut items = Vec::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ']' => break,
            '"' => {
                let mut cur = String::new();
                while let Some(sc) = chars.next() {
                    match sc {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => cur.push('\n'),
                            Some('r') => cur.push('\r'),
                            Some('t') => cur.push('\t'),
                            Some('"') => cur.push('"'),
                            Some('\\') => cur.push('\\'),
                            Some('/') => cur.push('/'),
                            Some(other) => cur.push(other),
                            None => break,
                        },
                        other => cur.push(other),
                    }
                }
                if !cur.trim().is_empty() {
                    items.push(cur);
                }
            }
            _ => {}
        }
    }
    items
}

/// Extract a JSON string value for top-level `key`, supporting incomplete streamed strings
/// and decoding standard escapes (`\n`, `\r`, `\t`, `\"`, `\\`).
fn extract_partial_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let key_pos = json.find(&needle)?;
    let mut rest = json[key_pos + needle.len()..].trim_start();
    rest = rest.strip_prefix(':')?.trim_start();
    rest = rest.strip_prefix('"')?;

    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() == 4
                        && let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(decoded) = char::from_u32(code)
                    {
                        out.push(decoded);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    Some(out)
}
