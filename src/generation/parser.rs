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
    let value: Value = serde_json::from_str(json_slice)
        .map_err(|err| ResponseParseError::MalformedJson(err.to_string()))?;

    let obj = value
        .as_object()
        .ok_or(ResponseParseError::InvalidFieldType("root object"))?;

    let subject_val = obj
        .get("subject")
        .ok_or(ResponseParseError::MissingField("subject"))?;
    let subject = subject_val
        .as_str()
        .ok_or(ResponseParseError::InvalidFieldType("subject"))?
        .trim_matches(|c| c == ' ' || c == '\t')
        .to_string();
    if subject.trim().is_empty() {
        return Err(ResponseParseError::EmptySubject);
    }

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
