//! Provider-neutral inference abstraction and local Ollama adapter.

pub mod endpoint;
pub mod model;
pub mod ollama;

pub use endpoint::validate_loopback_endpoint;
pub use model::{
    AiProvider, LoadedModel, MessageRole, ProviderCapabilities, ProviderError, ProviderErrorKind,
    ProviderEvent, ProviderHealth, ProviderMessage, ProviderMetrics, ProviderModel,
    ProviderModelInfo, ProviderRequest, ProviderResponse, ProviderSpecificOptions, ProviderUsage,
    ThinkingControlInfo,
};
pub use ollama::{
    DEFAULT_MAX_RECORD_BYTES, DEFAULT_OLLAMA_ENDPOINT, OLLAMA_PROVIDER_ID, OllamaConfig,
    OllamaProvider, OllamaRequestOptions, OllamaStreamParser, OllamaThinkMode,
};
