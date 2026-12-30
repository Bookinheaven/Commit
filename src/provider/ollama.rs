//! Native local Ollama HTTP adapter implementing [`AiProvider`].
//!
//! Uses only loopback HTTP calls against Ollama's native API:
//! - `GET  /api/version`
//! - `GET  /api/tags`
//! - `POST /api/show`
//! - `GET  /api/ps`
//! - `POST /api/chat` (streaming NDJSON)
//!
//! Never executes shell commands, never calls `/api/pull`, never falls back to
//! remote/cloud endpoints, and never logs prompts, diffs, or auth headers.

use crate::provider::endpoint::{join_api_path, validate_loopback_endpoint};
use crate::provider::model::{
    AiProvider, LoadedModel, MessageRole, ProviderCapabilities, ProviderError, ProviderErrorKind,
    ProviderEvent, ProviderHealth, ProviderMetrics, ProviderModel, ProviderModelInfo,
    ProviderRequest, ProviderResponse, ProviderSpecificOptions, ProviderUsage, ThinkingControlInfo,
};
use futures_util::StreamExt;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use url::Url;

/// Provider identifier used for `ProviderSpecificOptions` and events.
pub const OLLAMA_PROVIDER_ID: &str = "ollama";

/// Default local loopback Ollama endpoint.
pub const DEFAULT_OLLAMA_ENDPOINT: &str = "http://127.0.0.1:11434";

/// Default maximum buffered bytes for a single incomplete NDJSON record (1 MiB).
pub const DEFAULT_MAX_RECORD_BYTES: usize = 1024 * 1024;

/// Configuration for [`OllamaProvider`].
#[derive(Debug, Clone)]
pub struct OllamaConfig {
    pub endpoint: String,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub stream_idle_timeout: Duration,
    pub max_record_bytes: usize,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_OLLAMA_ENDPOINT.to_string(),
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(120),
            stream_idle_timeout: Duration::from_secs(30),
            max_record_bytes: DEFAULT_MAX_RECORD_BYTES,
        }
    }
}

impl OllamaConfig {
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    pub fn with_timeouts(
        mut self,
        connect_timeout: Duration,
        request_timeout: Duration,
        stream_idle_timeout: Duration,
    ) -> Self {
        self.connect_timeout = connect_timeout;
        self.request_timeout = request_timeout;
        self.stream_idle_timeout = stream_idle_timeout;
        self
    }

    pub fn with_max_record_bytes(mut self, max_record_bytes: usize) -> Self {
        self.max_record_bytes = max_record_bytes.max(1);
        self
    }
}

/// Ollama-specific thinking mode control (kept strictly outside generic contracts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OllamaThinkMode {
    Bool(bool),
    Level(String),
}

/// Strongly typed Ollama-only request options convertible into [`ProviderSpecificOptions`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OllamaRequestOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_ctx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub think: Option<OllamaThinkMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
}

impl OllamaRequestOptions {
    pub fn into_provider_options(self) -> ProviderSpecificOptions {
        let mut values = Map::new();
        if let Some(num_ctx) = self.num_ctx {
            values.insert("num_ctx".to_string(), Value::from(num_ctx));
        }
        if let Some(keep_alive) = self.keep_alive {
            values.insert("keep_alive".to_string(), Value::String(keep_alive));
        }
        if let Some(think) = self.think
            && let Ok(v) = serde_json::to_value(think)
        {
            values.insert("think".to_string(), v);
        }
        if let Some(format) = self.format {
            values.insert("format".to_string(), format);
        }
        ProviderSpecificOptions {
            provider_id: OLLAMA_PROVIDER_ID.to_string(),
            values,
        }
    }
}

/// Local loopback Ollama adapter.
#[derive(Debug, Clone)]
pub struct OllamaProvider {
    base_url: Url,
    client: reqwest::Client,
    config: OllamaConfig,
}

/// Non-fatal warning `(code, message)` returned when constructing a payload.
pub type PayloadWarning = (&'static str, String);

impl OllamaProvider {
    /// Construct a provider using [`DEFAULT_OLLAMA_ENDPOINT`].
    pub fn new_default() -> Result<Self, ProviderError> {
        Self::new(OllamaConfig::default())
    }

    /// Construct a provider after strictly validating that `config.endpoint` is loopback-only.
    pub fn new(config: OllamaConfig) -> Result<Self, ProviderError> {
        let base_url = validate_loopback_endpoint(&config.endpoint)?;
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                ProviderError::simple(
                    ProviderErrorKind::ProviderFailure,
                    format!("failed to initialize HTTP client: {err}"),
                )
            })?;

        Ok(Self {
            base_url,
            client,
            config,
        })
    }

    /// Return the validated loopback base URL.
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Build the native Ollama `/api/chat` JSON payload from a provider-neutral request.
    ///
    /// Returns the payload plus any warning when foreign provider options were ignored.
    pub fn build_chat_payload(
        request: &ProviderRequest,
    ) -> Result<(Value, Option<PayloadWarning>), ProviderError> {
        if request.model.trim().is_empty() {
            return Err(ProviderError::simple(
                ProviderErrorKind::InvalidRequest,
                "model identifier must not be empty",
            ));
        }
        if request.messages.is_empty() {
            return Err(ProviderError::simple(
                ProviderErrorKind::InvalidRequest,
                "request must contain at least one message",
            ));
        }

        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|m| {
                let role = match m.role {
                    MessageRole::System => "system",
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                };
                serde_json::json!({
                    "role": role,
                    "content": m.content,
                })
            })
            .collect();

        let mut payload = Map::new();
        payload.insert("model".to_string(), Value::String(request.model.clone()));
        payload.insert("messages".to_string(), Value::Array(messages));
        payload.insert("stream".to_string(), Value::Bool(true));
        if let Some(schema) = &request.response_schema {
            payload.insert("format".to_string(), schema.clone());
        }
        if let Some(think_enabled) = request.thinking_mode {
            payload.insert("think".to_string(), Value::Bool(think_enabled));
        }

        let mut options = Map::new();
        if let Some(ctx_tokens) = request.context_window_tokens {
            options.insert("num_ctx".to_string(), Value::from(ctx_tokens));
        }
        if let Some(max_tokens) = request.max_output_tokens {
            options.insert("num_predict".to_string(), Value::from(max_tokens));
        }
        if let Some(temp) = request.temperature
            && let Some(n) = serde_json::Number::from_f64(f64::from(temp))
        {
            options.insert("temperature".to_string(), Value::Number(n));
        }
        if let Some(top_p) = request.top_p
            && let Some(n) = serde_json::Number::from_f64(f64::from(top_p))
        {
            options.insert("top_p".to_string(), Value::Number(n));
        }
        if !request.stop.is_empty() {
            options.insert(
                "stop".to_string(),
                Value::Array(
                    request
                        .stop
                        .iter()
                        .map(|s| Value::String(s.clone()))
                        .collect(),
                ),
            );
        }

        let mut warning = None;
        if let Some(ext) = &request.provider_options {
            if ext.provider_id == OLLAMA_PROVIDER_ID {
                if let Some(num_ctx) = ext.values.get("num_ctx") {
                    options.insert("num_ctx".to_string(), num_ctx.clone());
                }
                if let Some(keep_alive) = ext.values.get("keep_alive") {
                    payload.insert("keep_alive".to_string(), keep_alive.clone());
                }
                if let Some(think) = ext.values.get("think") {
                    payload.insert("think".to_string(), think.clone());
                }
                if let Some(format) = ext.values.get("format") {
                    payload.insert("format".to_string(), format.clone());
                }
            } else {
                warning = Some((
                    "ignored_foreign_provider_options",
                    format!(
                        "ignored provider_options intended for '{}' on ollama adapter",
                        ext.provider_id
                    ),
                ));
            }
        }

        if !options.is_empty() {
            payload.insert("options".to_string(), Value::Object(options));
        }

        Ok((Value::Object(payload), warning))
    }

    async fn send_with_controls(
        &self,
        builder: reqwest::RequestBuilder,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<reqwest::Response, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::simple(
                ProviderErrorKind::Cancelled,
                "request cancelled before dispatch",
            ));
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                Err(ProviderError::simple(
                    ProviderErrorKind::Cancelled,
                    "request cancelled while awaiting response",
                ))
            }
            _ = tokio::time::sleep_until(deadline) => {
                Err(ProviderError::simple(
                    ProviderErrorKind::RequestTimeout,
                    "overall request deadline exceeded before response headers",
                ))
            }
            res = builder.send() => {
                res.map_err(classify_reqwest_error)
            }
        }
    }

    async fn read_json_body(
        response: reqwest::Response,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<Value, ProviderError> {
        let status = response.status();
        let bytes = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(ProviderError::simple(
                    ProviderErrorKind::Cancelled,
                    "request cancelled while reading response body",
                ));
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(ProviderError::simple(
                    ProviderErrorKind::RequestTimeout,
                    "overall request deadline exceeded while reading response body",
                ));
            }
            body = response.bytes() => {
                body.map_err(classify_reqwest_error)?
            }
        };

        if !status.is_success() {
            return Err(http_status_error(status, &bytes));
        }

        serde_json::from_slice(&bytes).map_err(|err| {
            ProviderError::simple(
                ProviderErrorKind::MalformedResponse,
                format!("failed to parse JSON response: {err}"),
            )
        })
    }
}

impl AiProvider for OllamaProvider {
    fn provider_id(&self) -> &'static str {
        OLLAMA_PROVIDER_ID
    }

    async fn health_check(
        &self,
        cancel: &CancellationToken,
    ) -> Result<ProviderHealth, ProviderError> {
        let url = join_api_path(&self.base_url, "/api/version")?;
        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let resp = self
            .send_with_controls(self.client.get(url), cancel, deadline)
            .await?;
        let json = Self::read_json_body(resp, cancel, deadline).await?;
        let version = json
            .get("version")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Ok(ProviderHealth {
            available: true,
            version,
        })
    }

    async fn list_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        let url = join_api_path(&self.base_url, "/api/tags")?;
        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let resp = self
            .send_with_controls(self.client.get(url), cancel, deadline)
            .await?;
        let json = Self::read_json_body(resp, cancel, deadline).await?;
        parse_tags_response(&json)
    }

    async fn inspect_model(
        &self,
        model_id: &str,
        cancel: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        if model_id.trim().is_empty() {
            return Err(ProviderError::simple(
                ProviderErrorKind::InvalidRequest,
                "model identifier must not be empty",
            ));
        }
        let url = join_api_path(&self.base_url, "/api/show")?;
        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let req = self
            .client
            .post(url)
            .json(&serde_json::json!({ "model": model_id }));
        let resp = self.send_with_controls(req, cancel, deadline).await?;
        let json = Self::read_json_body(resp, cancel, deadline).await?;
        Ok(parse_show_response(model_id, &json))
    }

    async fn list_loaded_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        let url = join_api_path(&self.base_url, "/api/ps")?;
        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let resp = self
            .send_with_controls(self.client.get(url), cancel, deadline)
            .await?;
        let json = Self::read_json_body(resp, cancel, deadline).await?;
        parse_ps_response(&json)
    }

    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        let (payload, warning) = Self::build_chat_payload(request)?;
        if let Some((code, msg)) = warning {
            on_event(ProviderEvent::Warning { code, message: msg });
        }

        let url = join_api_path(&self.base_url, "/api/chat")?;
        let started_at = Instant::now();
        let deadline = tokio::time::Instant::now() + self.config.request_timeout;

        on_event(ProviderEvent::Started {
            provider: OLLAMA_PROVIDER_ID.to_string(),
            model: request.model.clone(),
        });

        let resp = match self
            .send_with_controls(self.client.post(url).json(&payload), cancel, deadline)
            .await
        {
            Ok(r) => r,
            Err(mut err) => {
                let metrics =
                    PartialMetricsTracker::new(started_at).snapshot(None, None, None, None);
                err.metrics = Some(Box::new(metrics.clone()));
                on_event(ProviderEvent::Failed {
                    error: err.kind,
                    message: err.message.clone(),
                    partial_text: String::new(),
                    usage: None,
                    metrics: Some(metrics),
                });
                return Err(err);
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err = tokio::select! {
                biased;
                _ = cancel.cancelled() => ProviderError::simple(
                    ProviderErrorKind::Cancelled,
                    "cancelled while reading HTTP error response",
                ),
                _ = tokio::time::sleep_until(deadline) => ProviderError::simple(
                    ProviderErrorKind::RequestTimeout,
                    "timed out while reading HTTP error response",
                ),
                b = resp.bytes() => {
                    let body = b.map(|v| v.to_vec()).unwrap_or_default();
                    http_status_error(status, &body)
                }
            };
            let mut err = err;
            let metrics = PartialMetricsTracker::new(started_at).snapshot(None, None, None, None);
            err.metrics = Some(Box::new(metrics.clone()));
            on_event(ProviderEvent::Failed {
                error: err.kind,
                message: err.message.clone(),
                partial_text: String::new(),
                usage: None,
                metrics: Some(metrics),
            });
            return Err(err);
        }

        let mut stream = resp.bytes_stream();
        let mut parser = OllamaStreamParser::new(self.config.max_record_bytes);
        let mut timing = PartialMetricsTracker::new(started_at);

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let err = parser.fail(
                    ProviderErrorKind::RequestTimeout,
                    "overall request deadline exceeded during streaming",
                    &timing,
                );
                emit_failed(&mut on_event, &err);
                return Err(err);
            }

            let step_timeout = self.config.stream_idle_timeout.min(remaining);
            let hit_deadline = self.config.stream_idle_timeout >= remaining;

            let next_chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // Drop stream cooperatively on client side; server-side abort is best-effort.
                    drop(stream);
                    let err = parser.fail(
                        ProviderErrorKind::Cancelled,
                        "stream cancelled by caller (server-side abort is best-effort)",
                        &timing,
                    );
                    emit_failed(&mut on_event, &err);
                    return Err(err);
                }
                res = tokio::time::timeout(step_timeout, stream.next()) => res,
            };

            match next_chunk {
                Err(_elapsed) => {
                    drop(stream);
                    let (kind, msg) = if hit_deadline {
                        (
                            ProviderErrorKind::RequestTimeout,
                            "overall request deadline exceeded during streaming",
                        )
                    } else {
                        (
                            ProviderErrorKind::StreamIdleTimeout,
                            "stream idle timeout exceeded while waiting for next chunk",
                        )
                    };
                    let err = parser.fail(kind, msg, &timing);
                    emit_failed(&mut on_event, &err);
                    return Err(err);
                }
                Ok(None) => break,
                Ok(Some(Err(req_err))) => {
                    let base = classify_reqwest_error(req_err);
                    let err = parser.fail(base.kind, base.message, &timing);
                    emit_failed(&mut on_event, &err);
                    return Err(err);
                }
                Ok(Some(Ok(chunk))) => {
                    if !chunk.is_empty() {
                        timing.record_first_byte();
                    }
                    match parser.push_chunk(&chunk, &mut timing) {
                        Ok(deltas) => {
                            for delta in deltas {
                                on_event(ProviderEvent::TextDelta { text: delta });
                            }
                            if parser.is_done() {
                                break;
                            }
                        }
                        Err(err) => {
                            emit_failed(&mut on_event, &err);
                            return Err(err);
                        }
                    }
                }
            }
        }

        // Flush any remaining complete record without trailing newline at EOF.
        match parser.finish(&request.model, &mut timing) {
            Ok((extra_deltas, response)) => {
                for delta in extra_deltas {
                    on_event(ProviderEvent::TextDelta { text: delta });
                }
                if let Some(usage) = &response.usage {
                    on_event(ProviderEvent::Usage(usage.clone()));
                }
                if let Some(metrics) = &response.metrics {
                    on_event(ProviderEvent::Metrics(metrics.clone()));
                }
                on_event(ProviderEvent::Completed {
                    response: response.clone(),
                });
                Ok(response)
            }
            Err(err) => {
                emit_failed(&mut on_event, &err);
                Err(err)
            }
        }
    }
}

fn emit_failed(on_event: &mut impl FnMut(ProviderEvent), err: &ProviderError) {
    on_event(ProviderEvent::Failed {
        error: err.kind,
        message: err.message.clone(),
        partial_text: err.partial_text.clone(),
        usage: err.usage.as_deref().cloned(),
        metrics: err.metrics.as_deref().cloned(),
    });
}

/// Client-side latency tracker separating first-byte from first non-empty text delta.
#[derive(Debug, Clone)]
pub struct PartialMetricsTracker {
    started_at: Instant,
    first_byte_ns: Option<u64>,
    first_text_ns: Option<u64>,
}

impl PartialMetricsTracker {
    pub fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            first_byte_ns: None,
            first_text_ns: None,
        }
    }

    pub fn record_first_byte(&mut self) {
        if self.first_byte_ns.is_none() {
            self.first_byte_ns = Some(duration_to_u64_ns(self.started_at.elapsed()));
        }
    }

    pub fn record_first_text(&mut self) {
        if self.first_text_ns.is_none() {
            self.first_text_ns = Some(duration_to_u64_ns(self.started_at.elapsed()));
        }
    }

    pub fn snapshot(
        &self,
        total_duration_ns: Option<u64>,
        load_duration_ns: Option<u64>,
        prompt_eval_duration_ns: Option<u64>,
        eval_duration_ns: Option<u64>,
    ) -> ProviderMetrics {
        ProviderMetrics {
            total_duration_ns,
            load_duration_ns,
            prompt_eval_duration_ns,
            eval_duration_ns,
            first_byte_latency_ns: self.first_byte_ns,
            first_text_latency_ns: self.first_text_ns,
            client_elapsed_ns: Some(duration_to_u64_ns(self.started_at.elapsed())),
        }
    }
}

fn duration_to_u64_ns(d: Duration) -> u64 {
    d.as_nanos().min(u128::from(u64::MAX)) as u64
}

/// Bounded-memory incremental NDJSON parser for Ollama `/api/chat` streams.
pub struct OllamaStreamParser {
    max_record_bytes: usize,
    buffer: Vec<u8>,
    text: String,
    thinking: String,
    done: bool,
    done_reason: Option<String>,
    usage: Option<ProviderUsage>,
    total_duration_ns: Option<u64>,
    load_duration_ns: Option<u64>,
    prompt_eval_duration_ns: Option<u64>,
    eval_duration_ns: Option<u64>,
}

impl OllamaStreamParser {
    pub fn new(max_record_bytes: usize) -> Self {
        Self {
            max_record_bytes: max_record_bytes.max(1),
            buffer: Vec::new(),
            text: String::new(),
            thinking: String::new(),
            done: false,
            done_reason: None,
            usage: None,
            total_duration_ns: None,
            load_duration_ns: None,
            prompt_eval_duration_ns: None,
            eval_duration_ns: None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Feed an arbitrary HTTP body chunk and return any non-empty text deltas parsed.
    pub fn push_chunk(
        &mut self,
        chunk: &[u8],
        timing: &mut PartialMetricsTracker,
    ) -> Result<Vec<String>, ProviderError> {
        let mut deltas = Vec::new();
        let mut remaining = chunk;

        while let Some(pos) = remaining.iter().position(|&b| b == b'\n') {
            let segment = &remaining[..pos];
            if self.buffer.len().saturating_add(segment.len()) > self.max_record_bytes {
                return Err(self.fail(
                    ProviderErrorKind::BufferLimitExceeded,
                    format!(
                        "streaming JSON record exceeded max_record_bytes ({})",
                        self.max_record_bytes
                    ),
                    timing,
                ));
            }
            self.buffer.extend_from_slice(segment);
            let line = std::mem::take(&mut self.buffer);
            if let Some(delta) = self.process_line(&line, timing)? {
                deltas.push(delta);
            }
            remaining = &remaining[pos + 1..];
        }

        if !remaining.is_empty() {
            if self.buffer.len().saturating_add(remaining.len()) > self.max_record_bytes {
                return Err(self.fail(
                    ProviderErrorKind::BufferLimitExceeded,
                    format!(
                        "incomplete streaming JSON record exceeded max_record_bytes ({})",
                        self.max_record_bytes
                    ),
                    timing,
                ));
            }
            self.buffer.extend_from_slice(remaining);
        }

        Ok(deltas)
    }

    /// Finalize stream at EOF, validating that a terminal `done: true` record arrived.
    pub fn finish(
        mut self,
        model: &str,
        timing: &mut PartialMetricsTracker,
    ) -> Result<(Vec<String>, ProviderResponse), ProviderError> {
        let mut extra_deltas = Vec::new();
        if !self.buffer.is_empty() {
            let leftover = std::mem::take(&mut self.buffer);
            if let Some(delta) = self.process_line(&leftover, timing)? {
                extra_deltas.push(delta);
            }
        }

        if !self.done {
            return Err(self.fail(
                ProviderErrorKind::PrematureStreamEnd,
                "stream ended before receiving terminal done=true record",
                timing,
            ));
        }

        let metrics = timing.snapshot(
            self.total_duration_ns,
            self.load_duration_ns,
            self.prompt_eval_duration_ns,
            self.eval_duration_ns,
        );
        let thinking = if self.thinking.is_empty() {
            None
        } else {
            Some(self.thinking)
        };
        let response = ProviderResponse {
            provider: OLLAMA_PROVIDER_ID.to_string(),
            model: model.to_string(),
            text: self.text,
            thinking,
            done_reason: self.done_reason,
            usage: self.usage,
            metrics: Some(metrics),
        };
        Ok((extra_deltas, response))
    }

    fn process_line(
        &mut self,
        raw_line: &[u8],
        timing: &mut PartialMetricsTracker,
    ) -> Result<Option<String>, ProviderError> {
        let trimmed = trim_ascii_whitespace(raw_line);
        if trimmed.is_empty() {
            return Ok(None);
        }

        let record: Value = serde_json::from_slice(trimmed).map_err(|err| {
            self.fail(
                ProviderErrorKind::MalformedResponse,
                format!("malformed streaming JSON record: {err}"),
                timing,
            )
        })?;

        if let Some(err_msg) = record.get("error").and_then(Value::as_str) {
            let kind = if err_msg.to_ascii_lowercase().contains("not found") {
                ProviderErrorKind::ModelNotFound
            } else {
                ProviderErrorKind::ProviderFailure
            };
            return Err(self.fail(kind, err_msg.to_string(), timing));
        }

        let mut emitted_delta = None;
        if let Some(msg) = record.get("message") {
            if let Some(content) = msg.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                timing.record_first_text();
                self.text.push_str(content);
                emitted_delta = Some(content.to_string());
            }
            if let Some(thinking) = msg.get("thinking").and_then(Value::as_str)
                && !thinking.is_empty()
            {
                self.thinking.push_str(thinking);
            }
        }

        if record.get("done").and_then(Value::as_bool) == Some(true) {
            self.done = true;
            self.done_reason = record
                .get("done_reason")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);

            let input_tokens = record.get("prompt_eval_count").and_then(Value::as_u64);
            let output_tokens = record.get("eval_count").and_then(Value::as_u64);
            if input_tokens.is_some() || output_tokens.is_some() {
                self.usage = Some(ProviderUsage {
                    input_tokens,
                    output_tokens,
                    raw_metadata: None,
                });
            }

            self.total_duration_ns = record.get("total_duration").and_then(Value::as_u64);
            self.load_duration_ns = record.get("load_duration").and_then(Value::as_u64);
            self.prompt_eval_duration_ns =
                record.get("prompt_eval_duration").and_then(Value::as_u64);
            self.eval_duration_ns = record.get("eval_duration").and_then(Value::as_u64);
        }

        Ok(emitted_delta)
    }

    pub fn fail(
        &self,
        kind: ProviderErrorKind,
        message: impl Into<String>,
        timing: &PartialMetricsTracker,
    ) -> ProviderError {
        let thinking = if self.thinking.is_empty() {
            None
        } else {
            Some(self.thinking.clone())
        };
        let metrics = timing.snapshot(
            self.total_duration_ns,
            self.load_duration_ns,
            self.prompt_eval_duration_ns,
            self.eval_duration_ns,
        );
        ProviderError::simple(kind, message).with_partial(
            self.text.clone(),
            thinking,
            self.usage.clone(),
            Some(metrics),
        )
    }
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn classify_reqwest_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        let kind = if err.is_connect() {
            ProviderErrorKind::ConnectionTimeout
        } else {
            ProviderErrorKind::RequestTimeout
        };
        ProviderError::simple(kind, err.to_string())
    } else {
        ProviderError::simple(ProviderErrorKind::ConnectionFailed, err.to_string())
    }
}

fn http_status_error(status: StatusCode, body: &[u8]) -> ProviderError {
    let parsed_msg = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        v.get("error")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });
    let message = parsed_msg.unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    let kind = if status == StatusCode::NOT_FOUND {
        ProviderErrorKind::ModelNotFound
    } else {
        ProviderErrorKind::HttpError
    };
    ProviderError::simple(kind, message).with_http_status(status.as_u16())
}

fn parse_tags_response(json: &Value) -> Result<Vec<ProviderModel>, ProviderError> {
    let models = json
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::simple(
                ProviderErrorKind::MalformedResponse,
                "expected 'models' array in /api/tags response",
            )
        })?;

    let mut out = Vec::with_capacity(models.len());
    for entry in models {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let details = entry.get("details");
        out.push(ProviderModel {
            name: name.to_string(),
            model: entry
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            digest: entry
                .get("digest")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            size_bytes: entry.get("size").and_then(Value::as_u64),
            modified_at: entry
                .get("modified_at")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            parameter_size: details
                .and_then(|d| d.get("parameter_size"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            quantization_level: details
                .and_then(|d| d.get("quantization_level"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            family: details
                .and_then(|d| d.get("family"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            families: parse_string_array(details.and_then(|d| d.get("families"))),
            format: details
                .and_then(|d| d.get("format"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        });
    }
    Ok(out)
}

fn parse_show_response(model_id: &str, json: &Value) -> ProviderModelInfo {
    let details = json.get("details");
    let family = details
        .and_then(|d| d.get("family"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let raw_caps = parse_string_array(json.get("capabilities"));
    let has_caps = !raw_caps.is_empty();
    let cap_flag = |needle: &str| {
        if has_caps {
            Some(raw_caps.iter().any(|c| c.eq_ignore_ascii_case(needle)))
        } else {
            None
        }
    };

    let supports_thinking = cap_flag("thinking");
    let thinking_controls = if supports_thinking == Some(true) {
        Some(ThinkingControlInfo {
            advertised: true,
            supported_levels: Vec::new(),
            note: Some("thinking capability advertised by Ollama".to_string()),
        })
    } else {
        None
    };

    let architecture_context_length =
        extract_architecture_context_length(json.get("model_info"), family.as_deref());
    let configured_context_length = json
        .get("parameters")
        .and_then(Value::as_str)
        .and_then(parse_num_ctx_from_parameters);

    ProviderModelInfo {
        name: model_id.to_string(),
        digest: json
            .get("digest")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        parameter_size: details
            .and_then(|d| d.get("parameter_size"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        quantization_level: details
            .and_then(|d| d.get("quantization_level"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        family,
        families: parse_string_array(details.and_then(|d| d.get("families"))),
        format: details
            .and_then(|d| d.get("format"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        capabilities: ProviderCapabilities {
            supports_streaming: true,
            supports_completion: cap_flag("completion"),
            supports_thinking,
            supports_tools: cap_flag("tools"),
            supports_vision: cap_flag("vision"),
            supports_embedding: cap_flag("embedding"),
            raw_capabilities: raw_caps,
        },
        thinking_controls,
        architecture_context_length,
        configured_context_length,
    }
}

fn extract_architecture_context_length(
    model_info: Option<&Value>,
    family: Option<&str>,
) -> Option<u64> {
    let map = model_info?.as_object()?;
    if let Some(fam) = family {
        let key = format!("{fam}.context_length");
        if let Some(v) = map.get(&key).and_then(Value::as_u64) {
            return Some(v);
        }
    }
    let mut keys: Vec<&String> = map
        .keys()
        .filter(|k| k.ends_with(".context_length"))
        .collect();
    keys.sort();
    for k in keys {
        if let Some(v) = map.get(k).and_then(Value::as_u64) {
            return Some(v);
        }
    }
    None
}

fn parse_num_ctx_from_parameters(parameters: &str) -> Option<u64> {
    for line in parameters.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("num_ctx")
            && let Some(raw_val) = parts.next()
            && let Ok(val) = raw_val.parse::<u64>()
        {
            return Some(val);
        }
    }
    None
}

fn parse_ps_response(json: &Value) -> Result<Vec<LoadedModel>, ProviderError> {
    let models = json
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::simple(
                ProviderErrorKind::MalformedResponse,
                "expected 'models' array in /api/ps response",
            )
        })?;

    let mut out = Vec::with_capacity(models.len());
    for entry in models {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let details = entry.get("details");
        out.push(LoadedModel {
            name: name.to_string(),
            digest: entry
                .get("digest")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            size_bytes: entry.get("size").and_then(Value::as_u64),
            size_vram_bytes: entry.get("size_vram").and_then(Value::as_u64),
            runtime_context_length: entry.get("context_length").and_then(Value::as_u64),
            expires_at: entry
                .get("expires_at")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            parameter_size: details
                .and_then(|d| d.get("parameter_size"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            quantization_level: details
                .and_then(|d| d.get("quantization_level"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            family: details
                .and_then(|d| d.get("family"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        });
    }
    Ok(out)
}

fn parse_string_array(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
