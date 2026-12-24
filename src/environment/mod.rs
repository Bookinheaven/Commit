//! Read-only, privacy-sanitized environment assessment and resource monitoring.

pub mod model;
pub mod monitor;
pub mod probe;

pub use model::{
    AccelerationBackend, EnvironmentAssessment, GpuHardwareInfo, GpuRuntimeTelemetry,
    HardwareCapabilityProfile, HardwareProfile, InstalledModelSummary, ObservationStatus, Observed,
    OllamaEnvironment, RuntimeResourceSnapshot, TelemetryReliability, sanitize_text,
};
pub use monitor::{
    DEFAULT_MAX_OBSERVATION_AGE, DEFAULT_PROBE_TIMEOUT, ResourceMonitor, collect_ollama_environment,
};
pub use probe::{
    CommandOutput, LocalSystemProbe, ParsedCpuInfo, ParsedMemInfo, ProbeError, SystemProbe,
    derive_capability_profile, discover_hardware, parse_cpu_temp_millicelsius,
    parse_nvidia_smi_hardware, parse_nvidia_smi_runtime, parse_proc_cpuinfo, parse_proc_meminfo,
    sample_cpu_temperature, sample_runtime_resources,
};
