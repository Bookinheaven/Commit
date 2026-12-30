//! On-demand resource observer and read-only Ollama environment integration.
//!
//! Does NOT start an unbounded background polling loop, and never downloads,
//! loads, or unloads models during environment discovery.

use crate::environment::model::{
    EnvironmentAssessment, InstalledModelSummary, ObservationStatus, Observed, OllamaEnvironment,
    RuntimeResourceSnapshot, sanitize_text,
};
use crate::environment::probe::{
    SystemProbe, derive_capability_profile, discover_hardware, sample_cpu_temperature,
    sample_runtime_resources,
};
use crate::provider::AiProvider;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Default timeout for a single read-only system probe command such as `nvidia-smi`.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Default age after which runtime telemetry is considered stale.
pub const DEFAULT_MAX_OBSERVATION_AGE: Duration = Duration::from_secs(30);

/// Bounded, on-demand environment and runtime resource observer.
#[derive(Debug, Clone)]
pub struct ResourceMonitor<S: SystemProbe> {
    probe: S,
    cmd_timeout: Duration,
    max_observation_age: Duration,
}

impl<S: SystemProbe> ResourceMonitor<S> {
    pub fn new(probe: S) -> Self {
        Self {
            probe,
            cmd_timeout: DEFAULT_PROBE_TIMEOUT,
            max_observation_age: DEFAULT_MAX_OBSERVATION_AGE,
        }
    }

    pub fn with_timeouts(mut self, cmd_timeout: Duration, max_observation_age: Duration) -> Self {
        self.cmd_timeout = cmd_timeout;
        self.max_observation_age = max_observation_age;
        self
    }

    /// Perform an initial read-only environment assessment with optional provider inspection.
    pub async fn assess_environment<P: AiProvider>(
        &self,
        provider: Option<&P>,
        cancel: &CancellationToken,
    ) -> EnvironmentAssessment {
        let hardware = discover_hardware(&self.probe, self.cmd_timeout).await;
        let ollama = match provider {
            Some(p) => Some(collect_ollama_environment(p, cancel).await),
            None => None,
        };
        let (active_models, active_status) = match &ollama {
            Some(env) => (env.loaded_models.clone(), env.loaded_status.clone()),
            None => (Vec::new(), ObservationStatus::Unavailable),
        };
        let runtime =
            sample_runtime_resources(&self.probe, self.cmd_timeout, active_models, active_status)
                .await;
        let capability = derive_capability_profile(&hardware, &runtime);

        EnvironmentAssessment {
            hardware,
            runtime,
            capability,
            ollama,
            privacy_sanitized: true,
        }
    }

    /// Sample one fresh runtime resource snapshot (for bounded-interval execution checks).
    pub async fn observe_runtime<P: AiProvider>(
        &self,
        provider: Option<&P>,
        cancel: &CancellationToken,
    ) -> RuntimeResourceSnapshot {
        let (active_models, active_status) = match provider {
            Some(p) => match p.list_loaded_models(cancel).await {
                Ok(models) => (models, ObservationStatus::Available),
                Err(err) => (
                    Vec::new(),
                    ObservationStatus::Error(sanitize_text(&err.message)),
                ),
            },
            None => (Vec::new(), ObservationStatus::Unavailable),
        };
        sample_runtime_resources(&self.probe, self.cmd_timeout, active_models, active_status).await
    }

    /// Sample only the host CPU temperature sensor for lightweight active-stage thermal checks.
    pub fn sample_cpu_temperature(&self) -> Observed<f64> {
        sample_cpu_temperature(&self.probe)
    }

    /// Check whether `snapshot` is older than the configured freshness threshold.
    pub fn is_stale(&self, snapshot: &RuntimeResourceSnapshot) -> bool {
        snapshot.is_stale(self.probe.now(), self.max_observation_age)
    }
}

/// Inspect a local Ollama provider strictly read-only via M5.1 [`AiProvider`].
///
/// Never downloads, loads, unloads, or modifies models.
pub async fn collect_ollama_environment<P: AiProvider>(
    provider: &P,
    cancel: &CancellationToken,
) -> OllamaEnvironment {
    let health = match provider.health_check(cancel).await {
        Ok(h) => h,
        Err(err) => {
            return OllamaEnvironment {
                available: false,
                version: None,
                status: ObservationStatus::Error(sanitize_text(&err.message)),
                installed_models: Vec::new(),
                loaded_models: Vec::new(),
                loaded_status: ObservationStatus::Unavailable,
            };
        }
    };

    if !health.available {
        return OllamaEnvironment {
            available: false,
            version: health.version,
            status: ObservationStatus::Unavailable,
            installed_models: Vec::new(),
            loaded_models: Vec::new(),
            loaded_status: ObservationStatus::Unavailable,
        };
    }

    let mut installed_models = Vec::new();
    let mut final_status = ObservationStatus::Available;
    match provider.list_models(cancel).await {
        Ok(models) => {
            for m in models {
                if cancel.is_cancelled() {
                    final_status = ObservationStatus::Error("cancelled".to_string());
                    break;
                }
                let info = provider.inspect_model(&m.name, cancel).await.ok();
                installed_models.push(InstalledModelSummary {
                    name: m.name,
                    digest: m
                        .digest
                        .or_else(|| info.as_ref().and_then(|i| i.digest.clone())),
                    size_bytes: m.size_bytes,
                    parameter_size: m
                        .parameter_size
                        .or_else(|| info.as_ref().and_then(|i| i.parameter_size.clone())),
                    quantization_level: m
                        .quantization_level
                        .or_else(|| info.as_ref().and_then(|i| i.quantization_level.clone())),
                    family: m
                        .family
                        .or_else(|| info.as_ref().and_then(|i| i.family.clone())),
                    capabilities: info.as_ref().map(|i| i.capabilities.clone()),
                    thinking_controls: info.as_ref().and_then(|i| i.thinking_controls.clone()),
                    architecture_context_length: info
                        .as_ref()
                        .and_then(|i| i.architecture_context_length),
                    configured_context_length: info
                        .as_ref()
                        .and_then(|i| i.configured_context_length),
                });
            }
        }
        Err(err) => {
            final_status = ObservationStatus::Error(sanitize_text(&err.message));
        }
    }

    let (loaded_models, loaded_status) = match provider.list_loaded_models(cancel).await {
        Ok(loaded) => (loaded, ObservationStatus::Available),
        Err(err) => (
            Vec::new(),
            ObservationStatus::Error(sanitize_text(&err.message)),
        ),
    };

    OllamaEnvironment {
        available: true,
        version: health.version,
        status: final_status,
        installed_models,
        loaded_models,
        loaded_status,
    }
}
