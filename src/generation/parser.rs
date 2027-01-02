//! Provider-neutral structured JSON parser for commit-message responses.
//!
//! Strictly validates required structure and never manufactures a valid commit
//! message from malformed, empty, or incomplete model output.

use crate::generation::model::{CommitMessage, CommitMessageBody, CommitMessageFooter};
use serde_json::Value;
use thiserror::Error;

/// Successfully parsed structured payload returned by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCandidatePayload {
    pub message: CommitMessage,
    pub evidence_ids: Vec<String>,
}

/// Errors returned when a model response cannot be parsed strictly.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ResponseParseError {
    #[error("model returned an empty response")]
    EmptyResponse,

    /// Model response was truncated before JSON completed (never accepted as valid).
    #[error("truncated structured JSON response ({kind}): {detail}")]
    TruncatedJson { kind: &'static str, detail: String },

    #[error("malformed structured JSON response: {0}")]
    MalformedJson(String),

    #[error("missing required field '{0}'")]
    MissingField(&'static str),

    #[error("invalid field type for '{0}'")]
    InvalidFieldType(&'static str),

    #[error("commit subject must not be empty")]
    EmptySubject,
}

/// Parse a structured JSON candidate response strictly (independent of Ollama APIs).
pub fn parse_candidate_response(raw: &str) -> Result<ParsedCandidatePayload, ResponseParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ResponseParseError::EmptyResponse);
    }

    let json_slice = strip_markdown_code_fence(trimmed);
    let value: Value = serde_json::from_str(json_slice).map_err(|err| {
        let msg = err.to_string();
        if let Some(kind) = classify_json_truncation(&msg) {
            ResponseParseError::TruncatedJson { kind, detail: msg }
        } else {
            ResponseParseError::MalformedJson(msg)
        }
    })?;

    let obj = value
        .as_object()
        .ok_or(ResponseParseError::InvalidFieldType("root object"))?;

    let subject = if let Some(subject_val) = obj.get("subject") {
        let raw_subject = subject_val
            .as_str()
            .ok_or(ResponseParseError::InvalidFieldType("subject"))?
            .trim_matches(|c| c == ' ' || c == '\t')
            .to_string();
        if raw_subject.trim().is_empty() {
            return Err(ResponseParseError::EmptySubject);
        }
        dedupe_repeated_conventional_prefix(&raw_subject)
    } else if obj.contains_key("type")
        || obj.contains_key("title")
        || obj.contains_key("description")
    {
        parse_structured_conventional_subject(obj)?
    } else {
        return Err(ResponseParseError::MissingField("subject"));
    };

    let body = if let Some(body_val) = obj.get("body") {
        match body_val {
            Value::Null => None,
            Value::String(s) => CommitMessageBody::from_raw_text(s),
            Value::Array(arr) => {
                let mut paragraphs = Vec::new();
                for item in arr {
                    let line = item
                        .as_str()
                        .ok_or(ResponseParseError::InvalidFieldType("body[]"))?;
                    if !line.trim().is_empty() {
                        paragraphs.push(line.trim().to_string());
                    }
                }
                if paragraphs.is_empty() {
                    None
                } else {
                    Some(CommitMessageBody { paragraphs })
                }
            }
            _ => return Err(ResponseParseError::InvalidFieldType("body")),
        }
    } else {
        // Accept structured `{ overview, bullets }` format used by Detailed schema decoding.
        let mut paragraphs = Vec::new();
        if let Some(ov_val) = obj.get("overview") {
            match ov_val {
                Value::Null => {}
                Value::String(s) if !s.trim().is_empty() => {
                    paragraphs.push(s.trim().to_string());
                }
                Value::String(_) => {}
                _ => return Err(ResponseParseError::InvalidFieldType("overview")),
            }
        }
        if let Some(bul_val) = obj.get("bullets") {
            match bul_val {
                Value::Null => {}
                Value::Array(arr) => {
                    let mut bullet_lines = Vec::new();
                    for item in arr {
                        let raw = item
                            .as_str()
                            .ok_or(ResponseParseError::InvalidFieldType("bullets[]"))?
                            .trim();
                        if !raw.is_empty() {
                            if raw.starts_with("- ") || raw.starts_with("* ") {
                                bullet_lines.push(raw.to_string());
                            } else {
                                bullet_lines.push(format!("- {raw}"));
                            }
                        }
                    }
                    if !bullet_lines.is_empty() {
                        paragraphs.push(bullet_lines.join("\n"));
                    }
                }
                _ => return Err(ResponseParseError::InvalidFieldType("bullets")),
            }
        }
        if paragraphs.is_empty() {
            None
        } else {
            Some(CommitMessageBody { paragraphs })
        }
    };

    let mut footers = Vec::new();
    if let Some(fval) = obj.get("footers") {
        match fval {
            Value::Null => {}
            Value::Array(arr) => {
                for item in arr {
                    match item {
                        Value::Object(fobj) => {
                            let token = fobj
                                .get("token")
                                .and_then(Value::as_str)
                                .ok_or(ResponseParseError::InvalidFieldType("footers[].token"))?
                                .trim()
                                .to_string();
                            let value = fobj
                                .get("value")
                                .and_then(Value::as_str)
                                .ok_or(ResponseParseError::InvalidFieldType("footers[].value"))?
                                .trim()
                                .to_string();
                            let separator = fobj
                                .get("separator")
                                .and_then(Value::as_str)
                                .unwrap_or(": ")
                                .to_string();
                            footers.push(CommitMessageFooter {
                                token,
                                separator,
                                value,
                            });
                        }
                        Value::String(s) => {
                            if let Some((tok, val)) = s.split_once(": ") {
                                footers.push(CommitMessageFooter {
                                    token: tok.trim().to_string(),
                                    separator: ": ".to_string(),
                                    value: val.trim().to_string(),
                                });
                            } else if let Some((tok, val)) = s.split_once(" #") {
                                footers.push(CommitMessageFooter {
                                    token: tok.trim().to_string(),
                                    separator: " #".to_string(),
                                    value: val.trim().to_string(),
                                });
                            } else {
                                return Err(ResponseParseError::InvalidFieldType("footers[]"));
                            }
                        }
                        _ => return Err(ResponseParseError::InvalidFieldType("footers[]")),
                    }
                }
            }
            _ => return Err(ResponseParseError::InvalidFieldType("footers")),
        }
    }

    let mut evidence_ids = Vec::new();
    if let Some(eval) = obj.get("evidence_ids") {
        match eval {
            Value::Null => {}
            Value::Array(arr) => {
                for item in arr {
                    let id = item
                        .as_str()
                        .ok_or(ResponseParseError::InvalidFieldType("evidence_ids[]"))?
                        .trim();
                    if !id.is_empty() && !evidence_ids.iter().any(|existing| existing == id) {
                        evidence_ids.push(id.to_string());
                    }
                }
            }
            _ => return Err(ResponseParseError::InvalidFieldType("evidence_ids")),
        }
    }

    Ok(ParsedCandidatePayload {
        message: CommitMessage {
            subject,
            body,
            footers,
        },
        evidence_ids,
    })
}

fn parse_structured_conventional_subject(
    obj: &serde_json::Map<String, Value>,
) -> Result<String, ResponseParseError> {
    let commit_type = obj
        .get("type")
        .ok_or(ResponseParseError::MissingField("type"))?
        .as_str()
        .ok_or(ResponseParseError::InvalidFieldType("type"))?
        .trim()
        .trim_end_matches(':')
        .trim();
    if commit_type.is_empty() {
        return Err(ResponseParseError::EmptySubject);
    }

    let scope = match obj.get("scope") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s
                .trim()
                .strip_prefix('(')
                .and_then(|v| v.strip_suffix(')'))
                .unwrap_or_else(|| s.trim())
                .trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => return Err(ResponseParseError::InvalidFieldType("scope")),
    };

    let breaking = match obj.get("breaking") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ResponseParseError::InvalidFieldType("breaking")),
    };

    let (field_name, raw_val) = if let Some(v) = obj.get("title") {
        ("title", v)
    } else if let Some(v) = obj.get("description") {
        ("description", v)
    } else {
        return Err(ResponseParseError::MissingField("title"));
    };
    let raw_desc = raw_val
        .as_str()
        .ok_or(ResponseParseError::InvalidFieldType(field_name))?
        .trim_matches(|c| c == ' ' || c == '\t');
    let description = strip_duplicate_type_prefix(raw_desc, commit_type).trim();
    if description.is_empty() {
        return Err(ResponseParseError::EmptySubject);
    }

    let scope_part = scope.map(|s| format!("({s})")).unwrap_or_default();
    let bang_part = if breaking { "!" } else { "" };
    Ok(format!(
        "{commit_type}{scope_part}{bang_part}: {description}"
    ))
}

/// Strip a leading `<commit_type>[(scope)][!]:` prefix from `desc` when it duplicates `commit_type`.
pub fn strip_duplicate_type_prefix<'a>(desc: &'a str, commit_type: &str) -> &'a str {
    let mut cur = desc.trim_start();
    while let Some((prefix, rest)) = cur.split_once(':') {
        let prefix_no_bang = prefix.strip_suffix('!').unwrap_or(prefix).trim();
        let prefix_type = prefix_no_bang
            .split_once('(')
            .map(|(t, _)| t)
            .unwrap_or(prefix_no_bang);
        if prefix_type.eq_ignore_ascii_case(commit_type)
            && (!prefix_no_bang.contains('(') || prefix_no_bang.ends_with(')'))
        {
            cur = rest.trim_start();
        } else {
            break;
        }
    }
    cur
}

/// Collapse duplicated leading `<type>[(scope)][!]: <type>[(scope)][!]:` in legacy `subject` strings.
pub fn dedupe_repeated_conventional_prefix(subject: &str) -> String {
    let Some((prefix, rest)) = subject.split_once(':') else {
        return subject.to_string();
    };
    let prefix_no_bang = prefix.strip_suffix('!').unwrap_or(prefix).trim();
    let commit_type = prefix_no_bang
        .split_once('(')
        .map(|(t, _)| t)
        .unwrap_or(prefix_no_bang);
    if commit_type.is_empty() {
        return subject.to_string();
    }
    let cleaned_rest = strip_duplicate_type_prefix(rest, commit_type);
    if cleaned_rest.len() == rest.trim_start().len() {
        subject.to_string()
    } else {
        format!("{}: {}", prefix.trim_end(), cleaned_rest)
    }
}

fn classify_json_truncation(err_msg: &str) -> Option<&'static str> {
    if err_msg.contains("EOF while parsing a string") {
        Some("incomplete_string")
    } else if err_msg.contains("EOF while parsing a list") {
        Some("incomplete_array")
    } else if err_msg.contains("EOF while parsing an object") {
        Some("incomplete_object")
    } else if err_msg.contains("EOF while parsing a value") || err_msg.contains("EOF while parsing")
    {
        Some("incomplete_json")
    } else {
        None
    }
}

fn strip_markdown_code_fence(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("```json")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    if let Some(rest) = s.strip_prefix("```")
        && let Some(inner) = rest.strip_suffix("```")
    {
        return inner.trim();
    }
    s
}
