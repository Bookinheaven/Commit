//! Lightweight, non-invasive hardware discovery and command parsing.
//!
//! Never runs shell interpolation, stress tests, synthetic benchmarks, package
//! installs, or privileged commands.

use crate::environment::model::{
    AccelerationBackend, GpuHardwareInfo, GpuRuntimeTelemetry, HardwareCapabilityProfile,
    HardwareProfile, ObservationStatus, Observed, RuntimeResourceSnapshot, TelemetryReliability,
    sanitize_text,
};
use crate::provider::LoadedModel;
use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, SystemTime};

const MIB_BYTES: u64 = 1024 * 1024;
const KIB_BYTES: u64 = 1024;

/// Output captured from a direct subprocess probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Failure modes for lightweight system probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    NotFound,
    PermissionDenied,
    Timeout,
    Failed(String),
}

impl ProbeError {
    pub fn to_observation_status(&self) -> ObservationStatus {
        match self {
            Self::NotFound => ObservationStatus::Unsupported,
            Self::PermissionDenied => ObservationStatus::PermissionDenied,
            Self::Timeout => ObservationStatus::Timeout,
            Self::Failed(msg) => ObservationStatus::Error(sanitize_text(msg)),
        }
    }
}

/// Testable interface for read-only platform probes (no plugin framework).
pub trait SystemProbe: Send + Sync {
    fn os_name(&self) -> String;
    fn os_arch(&self) -> String;
    fn logical_cpu_count(&self) -> Option<usize>;
    fn now(&self) -> SystemTime;
    fn read_text(&self, path: &str) -> Result<String, ProbeError>;
    fn run_command(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> impl Future<Output = Result<CommandOutput, ProbeError>> + Send;
}

/// Default read-only host system probe using direct subprocess argv and bounded timeouts.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalSystemProbe;

impl SystemProbe for LocalSystemProbe {
    fn os_name(&self) -> String {
        std::env::consts::OS.to_string()
    }

    fn os_arch(&self) -> String {
        std::env::consts::ARCH.to_string()
    }

    fn logical_cpu_count(&self) -> Option<usize> {
        std::thread::available_parallelism().ok().map(|n| n.get())
    }

    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        std::fs::read_to_string(path).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => ProbeError::NotFound,
            std::io::ErrorKind::PermissionDenied => ProbeError::PermissionDenied,
            _ => ProbeError::Failed(sanitize_text(&err.to_string())),
        })
    }

    async fn run_command(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let output_fut = cmd.output();
        match tokio::time::timeout(timeout, output_fut).await {
            Err(_) => Err(ProbeError::Timeout),
            Ok(Err(err)) => match err.kind() {
                std::io::ErrorKind::NotFound => Err(ProbeError::NotFound),
                std::io::ErrorKind::PermissionDenied => Err(ProbeError::PermissionDenied),
                _ => Err(ProbeError::Failed(sanitize_text(&err.to_string()))),
            },
            Ok(Ok(out)) => Ok(CommandOutput {
                status_code: out.status.code(),
                stdout: sanitize_text(&String::from_utf8_lossy(&out.stdout)),
                stderr: sanitize_text(&String::from_utf8_lossy(&out.stderr)),
            }),
        }
    }
}

/// Discover relatively static hardware metadata without executing heavy or privileged checks.
pub async fn discover_hardware<P: SystemProbe>(
    probe: &P,
    cmd_timeout: Duration,
) -> HardwareProfile {
    let now = probe.now();
    let os_name = probe.os_name();
    let os_arch = probe.os_arch();
    let mut notes = Vec::new();

    let (cpu_vendor, cpu_model, physical_cpu_cores) = if os_name == "linux" {
        match probe.read_text("/proc/cpuinfo") {
            Ok(txt) => {
                let parsed = parse_proc_cpuinfo(&txt);
                (
                    parsed
                        .vendor
                        .map(|v| Observed::available(v, "/proc/cpuinfo", now))
                        .unwrap_or_else(|| {
                            Observed::unavailable(
                                ObservationStatus::Unavailable,
                                Some("/proc/cpuinfo".to_string()),
                                Some(now),
                            )
                        }),
                    parsed
                        .model
                        .map(|m| Observed::available(m, "/proc/cpuinfo", now))
                        .unwrap_or_else(|| {
                            Observed::unavailable(
                                ObservationStatus::Unavailable,
                                Some("/proc/cpuinfo".to_string()),
                                Some(now),
                            )
                        }),
                    parsed
                        .physical_cores
                        .map(|c| Observed::available(c, "/proc/cpuinfo", now))
                        .unwrap_or_else(|| {
                            Observed::unavailable(
                                ObservationStatus::Unavailable,
                                Some("/proc/cpuinfo".to_string()),
                                Some(now),
                            )
                        }),
                )
            }
            Err(err) => {
                let st = err.to_observation_status();
                (
                    Observed::unavailable(st.clone(), Some("/proc/cpuinfo".to_string()), Some(now)),
                    Observed::unavailable(st.clone(), Some("/proc/cpuinfo".to_string()), Some(now)),
                    Observed::unavailable(st, Some("/proc/cpuinfo".to_string()), Some(now)),
                )
            }
        }
    } else {
        notes.push(format!(
            "detailed /proc hardware discovery unsupported on os '{os_name}'"
        ));
        (
            Observed::unavailable(ObservationStatus::Unsupported, None, Some(now)),
            Observed::unavailable(ObservationStatus::Unsupported, None, Some(now)),
            Observed::unavailable(ObservationStatus::Unsupported, None, Some(now)),
        )
    };

    let logical_cpu_cores = probe
        .logical_cpu_count()
        .map(|n| Observed::available(n, "os::available_parallelism", now))
        .unwrap_or_else(|| {
            Observed::unavailable(
                ObservationStatus::Unavailable,
                Some("os::available_parallelism".to_string()),
                Some(now),
            )
        });

    let total_system_ram_bytes = if os_name == "linux" {
        match probe.read_text("/proc/meminfo") {
            Ok(txt) => match parse_proc_meminfo(&txt).total_bytes {
                Some(b) => Observed::available(b, "/proc/meminfo", now),
                None => Observed::unavailable(
                    ObservationStatus::Unavailable,
                    Some("/proc/meminfo".to_string()),
                    Some(now),
                ),
            },
            Err(err) => Observed::unavailable(
                err.to_observation_status(),
                Some("/proc/meminfo".to_string()),
                Some(now),
            ),
        }
    } else {
        Observed::unavailable(ObservationStatus::Unsupported, None, Some(now))
    };

    let mut gpus = Vec::new();
    let mut acceleration_backends = Vec::new();

    if os_name == "linux" {
        match probe
            .run_command(
                "nvidia-smi",
                &[
                    "--query-gpu=index,name,memory.total",
                    "--format=csv,noheader,nounits",
                ],
                cmd_timeout,
            )
            .await
        {
            Ok(out) if out.status_code == Some(0) => {
                gpus = parse_nvidia_smi_hardware(&out.stdout, now);
                if !gpus.is_empty() {
                    acceleration_backends.push(AccelerationBackend::Cuda);
                } else {
                    notes.push("nvidia-smi returned no parseable GPU entries".to_string());
                }
            }
            Ok(out) => {
                notes.push(format!(
                    "nvidia-smi exited with status {:?}",
                    out.status_code
                ));
            }
            Err(ProbeError::NotFound) => {
                notes.push("nvidia-smi not installed; NVIDIA GPU discovery skipped".to_string());
            }
            Err(ProbeError::Timeout) => {
                notes.push("nvidia-smi hardware discovery timed out".to_string());
            }
            Err(ProbeError::PermissionDenied) => {
                notes.push("nvidia-smi permission denied".to_string());
            }
            Err(ProbeError::Failed(msg)) => {
                notes.push(format!(
                    "nvidia-smi discovery failed: {}",
                    sanitize_text(&msg)
                ));
            }
        }
    } else if os_name == "macos" && os_arch == "aarch64" {
        acceleration_backends.push(AccelerationBackend::Metal);
        notes.push("Apple Silicon detected; unified GPU VRAM telemetry not queried".to_string());
    }

    if acceleration_backends.is_empty() {
        acceleration_backends.push(AccelerationBackend::CpuOnly);
    }

    HardwareProfile {
        os_name,
        os_arch,
        cpu_vendor,
        cpu_model,
        physical_cpu_cores,
        logical_cpu_cores,
        total_system_ram_bytes,
        gpus,
        acceleration_backends,
        telemetry_notes: notes,
    }
}

/// Capture one bounded runtime resource snapshot without launching background polling.
pub async fn sample_runtime_resources<P: SystemProbe>(
    probe: &P,
    cmd_timeout: Duration,
    active_models: Vec<LoadedModel>,
    active_models_status: ObservationStatus,
) -> RuntimeResourceSnapshot {
    let now = probe.now();
    let os_name = probe.os_name();

    let (available_system_ram_bytes, used_system_ram_bytes) = if os_name == "linux" {
        match probe.read_text("/proc/meminfo") {
            Ok(txt) => {
                let parsed = parse_proc_meminfo(&txt);
                let avail = parsed
                    .available_bytes
                    .map(|b| Observed::available(b, "/proc/meminfo", now))
                    .unwrap_or_else(|| {
                        Observed::unavailable(
                            ObservationStatus::Unavailable,
                            Some("/proc/meminfo".to_string()),
                            Some(now),
                        )
                    });
                let used = parsed
                    .used_bytes
                    .map(|b| Observed::available(b, "/proc/meminfo", now))
                    .unwrap_or_else(|| {
                        Observed::unavailable(
                            ObservationStatus::Unavailable,
                            Some("/proc/meminfo".to_string()),
                            Some(now),
                        )
                    });
                (avail, used)
            }
            Err(err) => {
                let st = err.to_observation_status();
                (
                    Observed::unavailable(st.clone(), Some("/proc/meminfo".to_string()), Some(now)),
                    Observed::unavailable(st, Some("/proc/meminfo".to_string()), Some(now)),
                )
            }
        }
    } else {
        (
            Observed::unavailable(ObservationStatus::Unsupported, None, Some(now)),
            Observed::unavailable(ObservationStatus::Unsupported, None, Some(now)),
        )
    };

    // Single-point CPU utilization requires two samples over time; keep unavailable on one-shot reads.
    let cpu_utilization_pct =
        Observed::unavailable(ObservationStatus::Unavailable, None, Some(now));

    let cpu_temperature_c = sample_cpu_temperature(probe);

    let gpus = if os_name == "linux" {
        match probe
            .run_command(
                "nvidia-smi",
                &[
                    "--query-gpu=index,utilization.gpu,memory.free,memory.used,temperature.gpu",
                    "--format=csv,noheader,nounits",
                ],
                cmd_timeout,
            )
            .await
        {
            Ok(out) if out.status_code == Some(0) => parse_nvidia_smi_runtime(&out.stdout, now),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    RuntimeResourceSnapshot {
        observed_at: now,
        cpu_utilization_pct,
        available_system_ram_bytes,
        used_system_ram_bytes,
        gpus,
        cpu_temperature_c,
        active_models,
        active_models_status,
    }
}

/// Derive a factual capability summary from observed hardware and runtime data.
pub fn derive_capability_profile(
    hw: &HardwareProfile,
    rt: &RuntimeResourceSnapshot,
) -> HardwareCapabilityProfile {
    let mut unknown = Vec::new();
    let mut notes = vec![
        "VRAM fit depends on quantization, KV-cache/context size, runtime overhead, and configuration — never parameter count alone.".to_string(),
    ];

    if hw.total_system_ram_bytes.value.is_none() {
        unknown.push("total_system_ram_bytes".to_string());
    }
    if rt.available_system_ram_bytes.value.is_none() {
        unknown.push("available_system_ram_bytes".to_string());
    }
    if hw.logical_cpu_cores.value.is_none() {
        unknown.push("logical_cpu_cores".to_string());
    }
    if rt.cpu_utilization_pct.value.is_none() {
        unknown.push("cpu_utilization_pct".to_string());
    }
    if rt.cpu_temperature_c.value.is_none() {
        unknown.push("cpu_temperature_c".to_string());
    }

    let max_single_gpu_vram_bytes = hw
        .gpus
        .iter()
        .filter_map(|g| g.total_vram_bytes.value)
        .max();
    if hw.gpus.is_empty() {
        unknown.push("gpu_hardware".to_string());
    } else if max_single_gpu_vram_bytes.is_none() {
        unknown.push("gpu_vram_total".to_string());
    }

    let any_gpu_temp = rt.gpus.iter().any(|g| g.temperature_c.value.is_some());
    if !hw.gpus.is_empty() && !any_gpu_temp {
        unknown.push("gpu_temperature_c".to_string());
    }

    let has_ram = rt.available_system_ram_bytes.value.is_some();
    let has_gpu_vram = rt
        .gpus
        .iter()
        .any(|g| g.available_vram_bytes.value.is_some());
    let has_temp = any_gpu_temp || rt.cpu_temperature_c.value.is_some();

    let telemetry_reliability = match (has_ram, has_gpu_vram, has_temp) {
        (true, true, true) => TelemetryReliability::Good,
        (true, _, true) | (true, true, _) | (false, true, true) => TelemetryReliability::Partial,
        (true, false, false) | (false, true, false) | (false, false, true) => {
            TelemetryReliability::Minimal
        }
        (false, false, false) => TelemetryReliability::Unavailable,
    };

    if !hw.gpus.is_empty() {
        notes.push(format!("{} GPU device(s) observed", hw.gpus.len()));
    }

    HardwareCapabilityProfile {
        has_reported_gpu: !hw.gpus.is_empty(),
        gpu_count: hw.gpus.len(),
        max_single_gpu_vram_bytes,
        total_system_ram_bytes: hw.total_system_ram_bytes.value,
        available_system_ram_bytes: rt.available_system_ram_bytes.value,
        logical_cpu_cores: hw.logical_cpu_cores.value,
        acceleration_backends: hw.acceleration_backends.clone(),
        telemetry_reliability,
        unknown_or_unsupported: unknown,
        notes,
    }
}

/// Parsed subset of Linux `/proc/cpuinfo`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedCpuInfo {
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub physical_cores: Option<usize>,
}

/// Parse vendor, model name, and unique physical core count from `/proc/cpuinfo`.
pub fn parse_proc_cpuinfo(content: &str) -> ParsedCpuInfo {
    let mut vendor = None;
    let mut model = None;
    let mut core_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    let mut current_phys = String::new();
    let mut current_core = String::new();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current_core.is_empty() {
                core_pairs.insert((current_phys.clone(), current_core.clone()));
            }
            current_phys.clear();
            current_core.clear();
            continue;
        }
        if let Some((key, val)) = trimmed.split_once(':') {
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim();
            match k.as_str() {
                "vendor_id" if vendor.is_none() && !v.is_empty() => {
                    vendor = Some(v.to_string());
                }
                "model name" if model.is_none() && !v.is_empty() => {
                    model = Some(v.to_string());
                }
                "physical id" => current_phys = v.to_string(),
                "core id" => current_core = v.to_string(),
                _ => {}
            }
        }
    }
    if !current_core.is_empty() {
        core_pairs.insert((current_phys, current_core));
    }

    let physical_cores = if core_pairs.is_empty() {
        None
    } else {
        Some(core_pairs.len())
    };
    ParsedCpuInfo {
        vendor,
        model,
        physical_cores,
    }
}

/// Parsed subset of Linux `/proc/meminfo` (values in bytes).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedMemInfo {
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
}

/// Parse total, available, and derived used memory from `/proc/meminfo`.
pub fn parse_proc_meminfo(content: &str) -> ParsedMemInfo {
    let mut total_kib = None;
    let mut avail_kib = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("MemTotal:") => {
                total_kib = parts.next().and_then(|s| s.parse::<u64>().ok());
            }
            Some("MemAvailable:") => {
                avail_kib = parts.next().and_then(|s| s.parse::<u64>().ok());
            }
            _ => {}
        }
    }

    let total_bytes = total_kib.map(|k| k.saturating_mul(KIB_BYTES));
    let available_bytes = avail_kib.map(|k| k.saturating_mul(KIB_BYTES));
    let used_bytes = match (total_bytes, available_bytes) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a)),
        _ => None,
    };

    ParsedMemInfo {
        total_bytes,
        available_bytes,
        used_bytes,
    }
}

/// Parse `nvidia-smi --query-gpu=index,name,memory.total --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_hardware(stdout: &str, observed_at: SystemTime) -> Vec<GpuHardwareInfo> {
    let mut gpus = Vec::new();
    for (fallback_idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 3 {
            continue;
        }
        let index = cols[0].parse::<usize>().unwrap_or(fallback_idx);
        let model = cols[1].to_string();
        let total_vram_bytes = match parse_optional_f64(cols[2]) {
            Some(mib) if mib >= 0.0 => {
                Observed::available((mib * MIB_BYTES as f64) as u64, "nvidia-smi", observed_at)
            }
            _ => Observed::unavailable(
                ObservationStatus::Unavailable,
                Some("nvidia-smi".to_string()),
                Some(observed_at),
            ),
        };
        gpus.push(GpuHardwareInfo {
            index,
            vendor: "NVIDIA".to_string(),
            model,
            total_vram_bytes,
            source: "nvidia-smi".to_string(),
        });
    }
    gpus
}

/// Parse `nvidia-smi --query-gpu=index,utilization.gpu,memory.free,memory.used,temperature.gpu --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_runtime(stdout: &str, observed_at: SystemTime) -> Vec<GpuRuntimeTelemetry> {
    let mut out = Vec::new();
    for (fallback_idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 5 {
            continue;
        }
        let index = cols[0].parse::<usize>().unwrap_or(fallback_idx);
        let obs_f64 = |raw: &str| match parse_optional_f64(raw) {
            Some(v) => Observed::available(v, "nvidia-smi", observed_at),
            None => Observed::unavailable(
                ObservationStatus::Unavailable,
                Some("nvidia-smi".to_string()),
                Some(observed_at),
            ),
        };
        let obs_mib = |raw: &str| match parse_optional_f64(raw) {
            Some(mib) if mib >= 0.0 => {
                Observed::available((mib * MIB_BYTES as f64) as u64, "nvidia-smi", observed_at)
            }
            _ => Observed::unavailable(
                ObservationStatus::Unavailable,
                Some("nvidia-smi".to_string()),
                Some(observed_at),
            ),
        };

        out.push(GpuRuntimeTelemetry {
            index,
            utilization_pct: obs_f64(cols[1]),
            available_vram_bytes: obs_mib(cols[2]),
            used_vram_bytes: obs_mib(cols[3]),
            temperature_c: obs_f64(cols[4]),
            source: "nvidia-smi".to_string(),
        });
    }
    out
}

fn parse_optional_f64(raw: &str) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty()
        || t.eq_ignore_ascii_case("n/a")
        || t.eq_ignore_ascii_case("[n/a]")
        || t.eq_ignore_ascii_case("[not supported]")
        || t.eq_ignore_ascii_case("not supported")
    {
        return None;
    }
    t.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Sample only the host CPU temperature sensor (fast, non-invasive sysfs read).
///
/// Used both during full runtime assessment and for bounded periodic thermal checks
/// during active generation without invoking external commands (`nvidia-smi`, Ollama).
pub fn sample_cpu_temperature<P: SystemProbe>(probe: &P) -> Observed<f64> {
    let now = probe.now();
    if probe.os_name() == "linux" {
        read_linux_cpu_temperature(probe, now)
    } else {
        Observed::unavailable(ObservationStatus::Unsupported, None, Some(now))
    }
}

fn read_linux_cpu_temperature<P: SystemProbe>(probe: &P, now: SystemTime) -> Observed<f64> {
    // Select the highest-priority identified CPU package sensor across thermal_zone0..15:
    //   0: `x86_pkg_temp` (Intel package die temp matching hwmon/coretemp Package id 0)
    //   1: `coretemp`, `k10temp`, `cpu-thermal`
    //   2: `TCPU` (platform-reported CPU zone; can lag or differ from package die temp)
    //   3: unidentified/generic ACPI fallback (e.g. `acpitz`), explicitly labeled.
    // Never assume `acpitz` is the CPU package sensor or let `TCPU` shadow `x86_pkg_temp`.
    let mut best: Option<(u8, String, String, f64)> = None;
    for zone in 0..16 {
        let temp_path = format!("/sys/class/thermal/thermal_zone{zone}/temp");
        let Ok(raw_temp) = probe.read_text(&temp_path) else {
            continue;
        };
        let Some(temp_c) = parse_cpu_temp_millicelsius(&raw_temp) else {
            continue;
        };
        let type_path = format!("/sys/class/thermal/thermal_zone{zone}/type");
        let zone_type = probe
            .read_text(&type_path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let priority = match zone_type.as_str() {
            "x86_pkg_temp" => 0,
            "coretemp" | "k10temp" | "cpu-thermal" => 1,
            "TCPU" => 2,
            _ => 3,
        };
        let is_better = match &best {
            None => true,
            Some((best_prio, _, _, _)) => priority < *best_prio,
        };
        if is_better {
            best = Some((priority, temp_path, zone_type, temp_c));
            if priority == 0 {
                break;
            }
        }
    }
    if let Some((priority, path, zone_type, temp_c)) = best {
        let source = if priority <= 2 {
            format!("{path} ({zone_type})")
        } else {
            format!("{path} (unidentified thermal zone: {zone_type})")
        };
        return Observed::available(temp_c, source, now);
    }
    Observed::unavailable(ObservationStatus::Unavailable, None, Some(now))
}

/// Parse a Linux sysfs thermal value (millidegrees Celsius) into Celsius.
pub fn parse_cpu_temp_millicelsius(raw: &str) -> Option<f64> {
    let val = raw.trim().parse::<f64>().ok()?;
    let celsius = val / 1000.0;
    if (-40.0..=150.0).contains(&celsius) {
        Some(celsius)
    } else {
        None
    }
}
