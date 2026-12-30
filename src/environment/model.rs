//! Privacy-sanitized environment, hardware capability, and runtime telemetry models.
//!
//! Missing measurements are always represented explicitly as `None` with an
//! [`ObservationStatus`], never as zero. No usernames, hostnames, serial numbers,
//! MAC addresses, credentials, or personal filesystem paths are collected.

use crate::provider::{LoadedModel, ProviderCapabilities, ThinkingControlInfo};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

/// Availability status for any single hardware or runtime observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObservationStatus {
    Available,
    Unavailable,
    Unsupported,
    Timeout,
    PermissionDenied,
    Error(String),
}

/// Wrapper pairing an optional measurement with its provenance and status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Observed<T> {
    pub value: Option<T>,
    pub status: ObservationStatus,
    pub source: Option<String>,
    pub observed_at: Option<SystemTime>,
}

impl<T> Observed<T> {
    pub fn available(value: T, source: impl Into<String>, observed_at: SystemTime) -> Self {
        Self {
            value: Some(value),
            status: ObservationStatus::Available,
            source: Some(source.into()),
            observed_at: Some(observed_at),
        }
    }

    pub fn unavailable(
        status: ObservationStatus,
        source: Option<String>,
        observed_at: Option<SystemTime>,
    ) -> Self {
        Self {
            value: None,
            status,
            source,
            observed_at,
        }
    }

    pub fn is_available(&self) -> bool {
        self.value.is_some() && self.status == ObservationStatus::Available
    }

    pub fn is_stale(&self, now: SystemTime, max_age: Duration) -> bool {
        match self.observed_at {
            Some(at) => now.duration_since(at).map(|d| d > max_age).unwrap_or(false),
            None => true,
        }
    }
}

/// Discoverable hardware acceleration backend category.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AccelerationBackend {
    Cuda,
    Rocm,
    Metal,
    Vulkan,
    CpuOnly,
    Unknown(String),
}

/// Static hardware metadata for one detected GPU.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuHardwareInfo {
    pub index: usize,
    pub vendor: String,
    pub model: String,
    pub total_vram_bytes: Observed<u64>,
    pub source: String,
}

/// Relatively static, privacy-sanitized machine hardware profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HardwareProfile {
    pub os_name: String,
    pub os_arch: String,
    pub cpu_vendor: Observed<String>,
    pub cpu_model: Observed<String>,
    pub physical_cpu_cores: Observed<usize>,
    pub logical_cpu_cores: Observed<usize>,
    /// Total installed system RAM (distinct from currently available RAM).
    pub total_system_ram_bytes: Observed<u64>,
    pub gpus: Vec<GpuHardwareInfo>,
    pub acceleration_backends: Vec<AccelerationBackend>,
    pub telemetry_notes: Vec<String>,
}

/// Dynamic runtime telemetry for one GPU.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuRuntimeTelemetry {
    pub index: usize,
    pub utilization_pct: Observed<f64>,
    pub available_vram_bytes: Observed<u64>,
    pub used_vram_bytes: Observed<u64>,
    pub temperature_c: Observed<f64>,
    pub source: String,
}

/// Dynamic snapshot of system and active-inference runtime resources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeResourceSnapshot {
    pub observed_at: SystemTime,
    pub cpu_utilization_pct: Observed<f64>,
    /// Currently available system RAM (distinct from total installed RAM).
    pub available_system_ram_bytes: Observed<u64>,
    pub used_system_ram_bytes: Observed<u64>,
    pub gpus: Vec<GpuRuntimeTelemetry>,
    pub cpu_temperature_c: Observed<f64>,
    pub active_models: Vec<LoadedModel>,
    pub active_models_status: ObservationStatus,
}

impl RuntimeResourceSnapshot {
    /// Return true when this snapshot is older than `max_age` relative to `now`.
    pub fn is_stale(&self, now: SystemTime, max_age: Duration) -> bool {
        now.duration_since(self.observed_at)
            .map(|age| age > max_age)
            .unwrap_or(false)
    }
}

/// Combined metadata for an installed model (never conflated with loaded runtime state).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledModelSummary {
    pub name: String,
    pub digest: Option<String>,
    pub size_bytes: Option<u64>,
    pub parameter_size: Option<String>,
    pub quantization_level: Option<String>,
    pub family: Option<String>,
    pub capabilities: Option<ProviderCapabilities>,
    pub thinking_controls: Option<ThinkingControlInfo>,
    /// Architecture-level max context reported by model metadata (`/api/show`).
    pub architecture_context_length: Option<u64>,
    /// Configured `num_ctx` option from model parameters (`/api/show`).
    pub configured_context_length: Option<u64>,
}

/// Read-only snapshot of local Ollama availability, installed models, and loaded models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OllamaEnvironment {
    pub available: bool,
    pub version: Option<String>,
    pub status: ObservationStatus,
    /// Models installed on disk (distinct from currently loaded models).
    pub installed_models: Vec<InstalledModelSummary>,
    /// Models currently loaded in runtime memory (`/api/ps`).
    pub loaded_models: Vec<LoadedModel>,
    pub loaded_status: ObservationStatus,
}

/// Qualitative reliability of observed telemetry on the current host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TelemetryReliability {
    Good,
    Partial,
    Minimal,
    Unavailable,
}

/// Derived factual capability profile separating observed facts from policy decisions.
///
/// Explicitly does NOT claim any model fits in VRAM based on parameter count alone,
/// and does NOT invent speed ratings or synthetic benchmark scores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareCapabilityProfile {
    pub has_reported_gpu: bool,
    pub gpu_count: usize,
    pub max_single_gpu_vram_bytes: Option<u64>,
    pub total_system_ram_bytes: Option<u64>,
    pub available_system_ram_bytes: Option<u64>,
    pub logical_cpu_cores: Option<usize>,
    pub acceleration_backends: Vec<AccelerationBackend>,
    pub telemetry_reliability: TelemetryReliability,
    pub unknown_or_unsupported: Vec<String>,
    pub notes: Vec<String>,
}

/// Complete sanitized environment assessment returned by [`crate::environment::ResourceMonitor`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentAssessment {
    pub hardware: HardwareProfile,
    pub runtime: RuntimeResourceSnapshot,
    pub capability: HardwareCapabilityProfile,
    pub ollama: Option<OllamaEnvironment>,
    pub privacy_sanitized: bool,
}

/// Redact common personal path segments and credential-like fragments from tool output/errors.
pub fn sanitize_text(input: &str) -> String {
    let mut out = input.to_string();

    for prefix in ["/home/", "/Users/", "C:\\Users\\"] {
        let replacement = format!("{prefix}<redacted>");
        let mut search_from = 0usize;
        while let Some(rel) = out[search_from..].find(prefix) {
            let start = search_from + rel;
            let after = &out[start + prefix.len()..];
            let sep_len = after
                .find(['/', '\\', ' ', ':', '\n', '\r', '\t', '"', '\''])
                .unwrap_or(after.len());
            let end = start + prefix.len() + sep_len;
            if out[start..end] == replacement {
                search_from = end;
                continue;
            }
            out.replace_range(start..end, &replacement);
            search_from = start + replacement.len();
        }
    }

    let lower = out.to_ascii_lowercase();
    let mut cut_at: Option<usize> = None;
    for marker in ["bearer ", "authorization:"] {
        if let Some(pos) = lower.find(marker) {
            cut_at = Some(cut_at.map_or(pos, |cur| cur.min(pos)));
        }
    }
    if let Some(pos) = cut_at {
        out.truncate(pos);
        out.push_str("[redacted-auth]");
    }

    out
}
