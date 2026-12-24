//! Provider-neutral inference contracts for Commit (ADR-003, ADR-004).
//!
//! Keeps Ollama-specific fields (such as `num_ctx` and `keep_alive`) strictly
//! outside generic request/response types.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::future::Future;
use std::time::Duration;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Role of a message inside an ordered chat request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    System,
    User,
    Assistant,
}

/// Single ordered message in a [`ProviderRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMessage {
    pub role: MessageRole,
    pub content: String,
}

impl ProviderMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
        }
    }
}

/// Optional opaque provider-specific options.
///
/// Adapters inspect only options tagged with their own [`AiProvider::provider_id`]
/// (e.g., `"ollama"`). Generic code must not assume provider-specific keys exist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSpecificOptions {
    pub provider_id: String,
    pub values: Map<String, Value>,
}

/// Provider-neutral chat inference request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRequest {
    pub model: String,
    pub messages: Vec<ProviderMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
    /// Optional provider-neutral JSON Schema constraining structured responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<Value>,
    /// Optional provider-neutral requested context-window size (input + output tokens).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u64>,
    /// Optional provider-neutral thinking-mode control (`Some(false)` disables thinking when supported).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_options: Option<ProviderSpecificOptions>,
}

impl ProviderRequest {
    /// Construct a new provider-neutral request for `model` and ordered `messages`.
    pub fn new(model: impl Into<String>, messages: Vec<ProviderMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            max_output_tokens: None,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            response_schema: None,
            context_window_tokens: None,
            thinking_mode: None,
            provider_options: None,
        }
    }

    pub fn with_max_output_tokens(mut self, tokens: u64) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_top_p(mut self, top_p: f32) -> Self {
        self.top_p = Some(top_p);
        self
    }

    pub fn with_stop(mut self, stop: Vec<String>) -> Self {
        self.stop = stop;
        self
    }

    pub fn with_response_schema(mut self, schema: Value) -> Self {
        self.response_schema = Some(schema);
        self
    }

    pub fn with_context_window_tokens(mut self, tokens: u64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }

    pub fn with_thinking_mode(mut self, mode: Option<bool>) -> Self {
        self.thinking_mode = mode;
        self
    }

    pub fn with_provider_options(mut self, options: ProviderSpecificOptions) -> Self {
        self.provider_options = Some(options);
        self
    }
}

/// Availability and optional version returned by a provider health probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub available: bool,
    pub version: Option<String>,
}

/// Advertised capabilities of a model (unknown capabilities stay `None`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub supports_streaming: bool,
    pub supports_completion: Option<bool>,
    pub supports_thinking: Option<bool>,
    pub supports_tools: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_embedding: Option<bool>,
    pub raw_capabilities: Vec<String>,
}

/// Thinking-control metadata reported only when explicitly advertised by the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingControlInfo {
    pub advertised: bool,
    pub supported_levels: Vec<String>,
    pub note: Option<String>,
}

/// Summary of an installed model discovered from the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModel {
    pub name: String,
    pub model: Option<String>,
    pub digest: Option<String>,
    pub size_bytes: Option<u64>,
    pub modified_at: Option<String>,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
    pub family: Option<String>,
    pub families: Vec<String>,
    pub format: Option<String>,
}

/// Detailed model metadata returned by per-model inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelInfo {
    pub name: String,
    pub digest: Option<String>,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
    pub family: Option<String>,
    pub families: Vec<String>,
    pub format: Option<String>,
    pub capabilities: ProviderCapabilities,
    pub thinking_controls: Option<ThinkingControlInfo>,
    /// Model architecture maximum context length (distinct from runtime loaded context).
    pub architecture_context_length: Option<u64>,
    /// Model-configured context option if reported by the provider (distinct from runtime loaded).
    pub configured_context_length: Option<u64>,
}

/// Runtime state of a model currently loaded by the provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedModel {
    pub name: String,
    pub digest: Option<String>,
    pub size_bytes: Option<u64>,
    pub size_vram_bytes: Option<u64>,
    /// Effective context length of the currently loaded runtime instance.
    pub runtime_context_length: Option<u64>,
    pub expires_at: Option<String>,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
    pub family: Option<String>,
}

/// Normalized token usage reported by a provider (`None` when omitted, never zero-filled).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_metadata: Option<Map<String, Value>>,
}

/// Normalized timing metrics preserving nanosecond resolution (`None` when unavailable).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderMetrics {
    /// Total provider-reported request duration in nanoseconds.
    pub total_duration_ns: Option<u64>,
    /// Provider-reported model load duration in nanoseconds.
    pub load_duration_ns: Option<u64>,
    /// Provider-reported prompt evaluation duration in nanoseconds.
    pub prompt_eval_duration_ns: Option<u64>,
    /// Provider-reported generation evaluation duration in nanoseconds.
    pub eval_duration_ns: Option<u64>,
    /// Client-measured elapsed nanoseconds from dispatch to first HTTP body chunk.
    pub first_byte_latency_ns: Option<u64>,
    /// Client-measured elapsed nanoseconds from dispatch to first non-empty generated text delta.
    pub first_text_latency_ns: Option<u64>,
    /// Client-measured total elapsed nanoseconds from dispatch to completion/failure/cancel.
    pub client_elapsed_ns: Option<u64>,
}

impl ProviderMetrics {
    pub fn total_duration(&self) -> Option<Duration> {
        self.total_duration_ns.map(Duration::from_nanos)
    }

    pub fn load_duration(&self) -> Option<Duration> {
        self.load_duration_ns.map(Duration::from_nanos)
    }

    pub fn prompt_eval_duration(&self) -> Option<Duration> {
        self.prompt_eval_duration_ns.map(Duration::from_nanos)
    }

    pub fn eval_duration(&self) -> Option<Duration> {
        self.eval_duration_ns.map(Duration::from_nanos)
    }

    pub fn first_byte_latency(&self) -> Option<Duration> {
        self.first_byte_latency_ns.map(Duration::from_nanos)
    }

    pub fn first_text_latency(&self) -> Option<Duration> {
        self.first_text_latency_ns.map(Duration::from_nanos)
    }

    pub fn client_elapsed(&self) -> Option<Duration> {
        self.client_elapsed_ns.map(Duration::from_nanos)
    }

    /// Output generation throughput (tokens/sec), or `None` if counts or duration are absent/zero.
    pub fn output_tokens_per_second(&self, usage: &ProviderUsage) -> Option<f64> {
        let out = usage.output_tokens?;
        let ns = self.eval_duration_ns?;
        if ns == 0 {
            return None;
        }
        Some((out as f64) / (ns as f64 / 1_000_000_000.0))
    }
}

/// Complete normalized response returned on successful completion of a chat request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub provider: String,
    pub model: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub done_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<ProviderMetrics>,
}

/// Normalized lifecycle events emitted during streaming inference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    Started {
        provider: String,
        model: String,
    },
    TextDelta {
        text: String,
    },
    Usage(ProviderUsage),
    Metrics(ProviderMetrics),
    Completed {
        response: ProviderResponse,
    },
    Warning {
        code: &'static str,
        message: String,
    },
    Failed {
        error: ProviderErrorKind,
        message: String,
        partial_text: String,
        usage: Option<ProviderUsage>,
        metrics: Option<ProviderMetrics>,
    },
}

/// Stable error classification distinguishing cancellation, timeout, network, and provider errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderErrorKind {
    InvalidEndpoint,
    InvalidRequest,
    ConnectionFailed,
    ConnectionTimeout,
    RequestTimeout,
    StreamIdleTimeout,
    Cancelled,
    HttpError,
    ModelNotFound,
    MalformedResponse,
    PrematureStreamEnd,
    BufferLimitExceeded,
    ProviderFailure,
}

/// Provider error preserving any partial text, usage, and metrics received before failure.
#[derive(Debug, Clone, Error)]
#[error("{kind:?}: {message}")]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    pub http_status: Option<u16>,
    pub partial_text: String,
    pub partial_thinking: Option<String>,
    pub usage: Option<Box<ProviderUsage>>,
    pub metrics: Option<Box<ProviderMetrics>>,
}

impl ProviderError {
    pub fn simple(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: None,
            partial_text: String::new(),
            partial_thinking: None,
            usage: None,
            metrics: None,
        }
    }

    pub fn with_http_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    pub fn with_partial(
        mut self,
        partial_text: String,
        partial_thinking: Option<String>,
        usage: Option<ProviderUsage>,
        metrics: Option<ProviderMetrics>,
    ) -> Self {
        self.partial_text = partial_text;
        self.partial_thinking = partial_thinking;
        self.usage = usage.map(Box::new);
        self.metrics = metrics.map(Box::new);
        self
    }
}

/// Typed, static-dispatch provider interface (no runtime plugin framework).
pub trait AiProvider: Send + Sync {
    /// Stable provider identifier (e.g., `"ollama"`).
    fn provider_id(&self) -> &'static str;

    /// Check provider availability and optional server version.
    fn health_check(
        &self,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<ProviderHealth, ProviderError>> + Send;

    /// List installed models available on the provider.
    fn list_models(
        &self,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Vec<ProviderModel>, ProviderError>> + Send;

    /// Inspect detailed metadata and capabilities of a single model.
    fn inspect_model(
        &self,
        model_id: &str,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<ProviderModelInfo, ProviderError>> + Send;

    /// List models currently loaded in runtime memory.
    fn list_loaded_models(
        &self,
        cancel: &CancellationToken,
    ) -> impl Future<Output = Result<Vec<LoadedModel>, ProviderError>> + Send;

    /// Execute a streaming chat request emitting normalized [`ProviderEvent`]s.
    fn stream_chat(
        &self,
        request: &ProviderRequest,
        cancel: &CancellationToken,
        on_event: impl FnMut(ProviderEvent) + Send,
    ) -> impl Future<Output = Result<ProviderResponse, ProviderError>> + Send;
}
