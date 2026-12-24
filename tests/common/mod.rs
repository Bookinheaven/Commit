//! Shared cross-platform test utilities for Commit's layered test suite.
//!
//! Provides RAII temporary directories and Git repositories, deterministic
//! mock `SystemProbe` and `AiProvider` implementations, reusable large-change
//! fixture builders, and common assertion/message helpers.

#![allow(dead_code)]

use commit::analysis::analyze_staged_changes;
use commit::context::{ContextPackage, PreliminaryBudget, compile_context_with_default_estimator};
use commit::diff::parse_snapshot_diff;
use commit::environment::{
    AccelerationBackend, CommandOutput, EnvironmentAssessment, GpuHardwareInfo,
    GpuRuntimeTelemetry, HardwareProfile, InstalledModelSummary, ObservationStatus, Observed,
    OllamaEnvironment, ProbeError, RuntimeResourceSnapshot, SystemProbe, derive_capability_profile,
};
use commit::generation::{CommitMessage, CommitMessageBody};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderErrorKind, ProviderEvent,
    ProviderHealth, ProviderModel, ProviderModelInfo, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Deterministic reference timestamp shared across policy and probe tests.
pub fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(700_000)
}

/// Unique temporary directory removed automatically on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "commit-test-{prefix}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Execute `git` in `repo`, returning raw `Output` without asserting success.
pub fn git_raw(repo: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

/// Execute `git` in `repo` and assert exit status 0.
pub fn git(repo: &Path, args: &[&str]) -> Output {
    let out = git_raw(repo, args);
    assert!(
        out.status.success(),
        "git {:?} failed in {:?}:\nstdout: {}\nstderr: {}",
        args,
        repo,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Execute `git` in `repo` and return trimmed UTF-8 stdout.
pub fn git_stdout(repo: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&git(repo, args).stdout)
        .trim()
        .to_string()
}

/// RAII temporary Git repository configured for deterministic local tests.
pub struct TempRepo {
    dir: TempDir,
}

impl TempRepo {
    pub fn empty(prefix: &str) -> Self {
        let dir = TempDir::new(prefix);
        git(dir.path(), &["init", "-b", "main"]);
        git(dir.path(), &["config", "user.name", "Test Developer"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "commit.gpgsign", "false"]);
        Self { dir }
    }

    pub fn with_files(prefix: &str, files: &[(&str, &str)], initial_msg: &str) -> Self {
        let repo = Self::empty(prefix);
        for (rel, content) in files {
            repo.write_file(rel, content);
        }
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", initial_msg]);
        repo
    }

    /// Repository mirroring the DS-09 fixture: 150 legacy deletions + 2 modifications.
    pub fn ds09_deletion_heavy() -> Self {
        let repo = Self::empty("ds09");
        repo.write_file("README.md", "base readme\n");
        repo.write_file("src/index.py", "import legacy\n");
        for p in 0..10 {
            for f in 0..15 {
                repo.write_file(
                    &format!("legacy/pkg_{p}/mod_{f}.py"),
                    "def old():\n    return 0\n",
                );
            }
        }
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "chore: seed legacy"]);
        git(repo.path(), &["rm", "-r", "-q", "legacy"]);
        repo.write_file("README.md", "updated readme without legacy\n");
        repo.write_file("src/index.py", "# legacy removed\n");
        git(repo.path(), &["add", "README.md", "src/index.py"]);
        repo
    }

    /// Repository mirroring DS-16a: 4 modules × 4 modified Rust files.
    pub fn ds16a_multi_module() -> Self {
        let repo = Self::empty("ds16a");
        for m in 0..4 {
            for f in 0..4 {
                repo.write_file(
                    &format!("src/mod_{m}/file_{f}.rs"),
                    &format!("pub fn f_{m}_{f}() -> usize {{ {f} }}\n"),
                );
            }
        }
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "feat: base"]);
        for m in 0..4 {
            for f in 0..4 {
                let rel = format!("src/mod_{m}/file_{f}.rs");
                let prev = fs::read_to_string(repo.path().join(&rel)).unwrap();
                repo.write_file(
                    &rel,
                    &format!("{prev}pub fn metric_{m}_{f}() -> usize {{ 1 }}\n"),
                );
            }
        }
        git(repo.path(), &["add", "."]);
        repo
    }

    /// Single-file Python fix fixture (`src/calc.py` zero-division guard).
    pub fn ds01_calc_fix() -> Self {
        let repo = Self::with_files(
            "ds01",
            &[(
                "src/calc.py",
                "def compute_ratio(a, b):\n    return a / b\n",
            )],
            "chore: seed",
        );
        repo.write_file(
            "src/calc.py",
            "def compute_ratio(a, b):\n    if b == 0:\n        raise ValueError('zero')\n    return a / b\n",
        );
        git(repo.path(), &["add", "src/calc.py"]);
        repo
    }

    /// 64 staged changes across 6 code subsystems, legacy deletions, and README,
    /// plus an untracked sentinel file verified excluded from staged evidence.
    pub fn multi_subsystem_64_files() -> Self {
        let repo = Self::empty("64-files");
        repo.write_file("README.md", "# Base\n");
        for i in 0..10 {
            repo.write_file(
                &format!("legacy/old_{i}.rs"),
                &format!("pub fn old_{i}() -> i32 {{ {i} }}\n"),
            );
        }
        let subsystems = ["api", "auth", "billing", "cli", "storage"];
        for sub in subsystems {
            for i in 0..8 {
                repo.write_file(
                    &format!("src/{sub}/mod_{i}.rs"),
                    &format!("pub fn {sub}_fn_{i}(x: i32) -> i32 {{ x + {i} }}\n"),
                );
            }
        }
        for i in 0..7 {
            repo.write_file(
                &format!("src/ui/view_{i}.rs"),
                &format!("pub fn render_{i}() -> &'static str {{ \"v{i}\" }}\n"),
            );
        }
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "chore: seed"]);

        git(repo.path(), &["rm", "-r", "-q", "legacy"]);
        repo.write_file(
            "README.md",
            "# Updated\n\nMulti-subsystem refactor and legacy cleanup.\n",
        );
        for sub in subsystems {
            for i in 0..8 {
                let extra = if sub == "api" || sub == "auth" {
                    format!(
                        "// expanded implementation for {sub}_{i}\n{}",
                        (0..45)
                            .map(|k| format!(
                                "pub fn {sub}_helper_{i}_{k}(v: i32) -> i32 {{ v + {k} }}\n"
                            ))
                            .collect::<String>()
                    )
                } else {
                    String::new()
                };
                repo.write_file(
                    &format!("src/{sub}/mod_{i}.rs"),
                    &format!(
                        "pub fn {sub}_fn_{i}(x: i32) -> i32 {{\n    if x < 0 {{ return 0; }}\n    x + {}\n}}\n{extra}",
                        i + 1
                    ),
                );
            }
        }
        for i in 0..7 {
            repo.write_file(
                &format!("src/ui/view_{i}.rs"),
                &format!("pub fn render_{i}() -> &'static str {{ \"updated-v{i}\" }}\n"),
            );
        }
        for i in 7..13 {
            repo.write_file(
                &format!("src/ui/view_{i}.rs"),
                &format!("pub fn render_{i}() -> &'static str {{ \"new-v{i}\" }}\n"),
            );
        }
        git(repo.path(), &["add", "."]);
        repo.write_file("UNTRACKED_NOISE.txt", "DO_NOT_ANALYZE_SENTINEL\n");
        repo
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn write_file(&self, rel: &str, content: &str) {
        let full = self.path().join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(full, content).expect("write file");
    }

    pub fn stage(&self, paths: &[&str]) {
        let mut args = vec!["add", "--"];
        args.extend_from_slice(paths);
        git(self.path(), &args);
    }

    pub fn commit(&self, msg: &str) {
        git(self.path(), &["commit", "-m", msg]);
    }

    pub fn head_sha(&self) -> String {
        git_stdout(self.path(), &["rev-parse", "HEAD"])
    }

    pub fn init_bare_remote(&self, name: &str) -> (TempDir, PathBuf) {
        let remote_dir = TempDir::new(&format!("remote-{name}"));
        let remote_path = remote_dir.path().to_path_buf();
        git(&remote_path, &["init", "--bare", "-b", "main"]);
        git(
            self.path(),
            &["remote", "add", name, remote_path.to_str().unwrap()],
        );
        git(self.path(), &["push", "-u", name, "main"]);
        (remote_dir, remote_path)
    }
}

/// Compile staged context for `repo` using standard Balanced preliminary limits.
pub fn compile_balanced_context(repo: &Path) -> ContextPackage {
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);
    let budget = PreliminaryBudget::new(6_144, 24_576).with_reservations(384, 384);
    compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap()
}

/// Construct a Detailed `CommitMessage` from subject, overview paragraph, and bullets.
pub fn detailed_msg(subject: &str, overview: &str, bullets: &[&str]) -> CommitMessage {
    let mut paragraphs = vec![overview.to_string()];
    if !bullets.is_empty() {
        paragraphs.push(
            bullets
                .iter()
                .map(|b| format!("- {b}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    CommitMessage {
        subject: subject.to_string(),
        body: Some(CommitMessageBody { paragraphs }),
        footers: Vec::new(),
    }
}

/// Thread-safe mock `SystemProbe` supporting dynamic sysfs thermal zone updates.
#[derive(Clone)]
pub struct DynamicThermalProbe {
    files: Arc<Mutex<BTreeMap<String, String>>>,
    include_ram: bool,
}

impl DynamicThermalProbe {
    pub fn new(files: BTreeMap<String, String>, include_ram: bool) -> Self {
        Self {
            files: Arc::new(Mutex::new(files)),
            include_ram,
        }
    }

    pub fn linux_cool() -> Self {
        let mut files = BTreeMap::new();
        files.insert(
            "/sys/class/thermal/thermal_zone6/type".into(),
            "x86_pkg_temp\n".into(),
        );
        files.insert(
            "/sys/class/thermal/thermal_zone6/temp".into(),
            "58000\n".into(),
        );
        Self::new(files, true)
    }

    pub fn set_file(&self, path: &str, value: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_string(), value.to_string());
    }
}

impl SystemProbe for DynamicThermalProbe {
    fn os_name(&self) -> String {
        "linux".to_string()
    }
    fn os_arch(&self) -> String {
        "x86_64".to_string()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        Some(12)
    }
    fn now(&self) -> SystemTime {
        fixed_time()
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if self.include_ram && path == "/proc/meminfo" {
            return Ok("MemTotal:       16384000 kB\nMemAvailable:   10240000 kB\n".to_string());
        }
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or(ProbeError::NotFound)
    }
    async fn run_command(
        &self,
        _p: &str,
        _a: &[&str],
        _t: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        Err(ProbeError::NotFound)
    }
}

/// Build a deterministic `EnvironmentAssessment` for policy/VRAM tests.
pub fn make_gpu_assessment(
    avail_vram_mib: Option<u64>,
    used_vram_mib: Option<u64>,
    loaded_models: Vec<LoadedModel>,
    gpu_temp_c: Option<f64>,
) -> EnvironmentAssessment {
    const MIB: u64 = 1024 * 1024;
    let now = fixed_time();
    let gpu_hw = GpuHardwareInfo {
        index: 0,
        vendor: "NVIDIA".to_string(),
        model: "RTX 2050".to_string(),
        total_vram_bytes: Observed::available(4096 * MIB, "mock", now),
        source: "mock".to_string(),
    };
    let hw = HardwareProfile {
        os_name: "linux".to_string(),
        os_arch: "x86_64".to_string(),
        cpu_vendor: Observed::unavailable(ObservationStatus::Unavailable, None, Some(now)),
        cpu_model: Observed::available("Mock CPU".to_string(), "mock", now),
        physical_cpu_cores: Observed::available(6, "mock", now),
        logical_cpu_cores: Observed::available(12, "mock", now),
        total_system_ram_bytes: Observed::available(16 * 1024 * MIB, "mock", now),
        gpus: vec![gpu_hw],
        acceleration_backends: vec![AccelerationBackend::Cuda],
        telemetry_notes: Vec::new(),
    };
    let rt = RuntimeResourceSnapshot {
        observed_at: now,
        available_system_ram_bytes: Observed::available(10 * 1024 * MIB, "mock", now),
        used_system_ram_bytes: Observed::available(6 * 1024 * MIB, "mock", now),
        cpu_utilization_pct: Observed::available(15.0, "mock", now),
        cpu_temperature_c: Observed::available(55.0, "mock", now),
        gpus: vec![GpuRuntimeTelemetry {
            index: 0,
            utilization_pct: Observed::available(5.0, "mock", now),
            available_vram_bytes: match avail_vram_mib {
                Some(m) => Observed::available(m * MIB, "mock", now),
                None => Observed::unavailable(ObservationStatus::Unavailable, None, Some(now)),
            },
            used_vram_bytes: match used_vram_mib {
                Some(m) => Observed::available(m * MIB, "mock", now),
                None => Observed::unavailable(ObservationStatus::Unavailable, None, Some(now)),
            },
            temperature_c: match gpu_temp_c {
                Some(t) => Observed::available(t, "mock", now),
                None => Observed::unavailable(ObservationStatus::Unavailable, None, Some(now)),
            },
            source: "mock".to_string(),
        }],
        active_models: Vec::new(),
        active_models_status: ObservationStatus::Available,
    };
    let capability = derive_capability_profile(&hw, &rt);
    EnvironmentAssessment {
        hardware: hw,
        runtime: rt,
        capability,
        ollama: Some(OllamaEnvironment {
            available: true,
            version: Some("0.40.16".to_string()),
            status: ObservationStatus::Available,
            installed_models: vec![InstalledModelSummary {
                name: "qwen2.5-coder:7b".to_string(),
                digest: None,
                size_bytes: Some(4_700_000_000),
                parameter_size: Some("7.6B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen2".to_string()),
                capabilities: Some(ProviderCapabilities {
                    supports_completion: Some(true),
                    supports_thinking: Some(false),
                    supports_streaming: true,
                    ..Default::default()
                }),
                thinking_controls: None,
                architecture_context_length: Some(32768),
                configured_context_length: Some(6144),
            }],
            loaded_models,
            loaded_status: ObservationStatus::Available,
        }),
        privacy_sanitized: true,
    }
}

pub fn make_loaded_model(name: &str, vram_mib: u64) -> LoadedModel {
    LoadedModel {
        name: name.to_string(),
        digest: None,
        size_bytes: Some(vram_mib * 1024 * 1024),
        size_vram_bytes: Some(vram_mib * 1024 * 1024),
        runtime_context_length: Some(6144),
        expires_at: None,
        parameter_size: None,
        quantization_level: None,
        family: None,
    }
}

/// Deterministic scripted `AiProvider` recording requests and returning queued responses.
#[derive(Clone)]
pub struct ScriptedProvider {
    model_name: String,
    replies: Arc<Mutex<VecDeque<Result<String, ProviderError>>>>,
    requests: Arc<Mutex<Vec<ProviderRequest>>>,
}

impl ScriptedProvider {
    pub fn new(model_name: &str, replies: Vec<Result<String, ProviderError>>) -> Self {
        Self {
            model_name: model_name.to_string(),
            replies: Arc::new(Mutex::new(VecDeque::from(replies))),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_ok(model_name: &str, reply: &str) -> Self {
        Self::new(model_name, vec![Ok(reply.to_string())])
    }

    pub fn recorded_requests(&self) -> Vec<ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl AiProvider for ScriptedProvider {
    fn provider_id(&self) -> &'static str {
        "ollama"
    }

    async fn health_check(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            available: true,
            version: Some("mock-1.0".to_string()),
        })
    }

    async fn list_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(vec![ProviderModel {
            name: self.model_name.clone(),
            model: Some(self.model_name.clone()),
            size_bytes: Some(2_000_000_000),
            digest: None,
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            modified_at: None,
        }])
    }

    async fn inspect_model(
        &self,
        model: &str,
        _cancel: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        Ok(ProviderModelInfo {
            name: model.to_string(),
            digest: None,
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            architecture_context_length: Some(32_768),
            configured_context_length: Some(8_192),
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_completion: Some(true),
                supports_tools: Some(false),
                supports_thinking: Some(false),
                supports_vision: Some(false),
                ..Default::default()
            },
            thinking_controls: None,
        })
    }

    async fn list_loaded_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(Vec::new())
    }

    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::simple(
                ProviderErrorKind::Cancelled,
                "cancelled before start",
            ));
        }
        self.requests.lock().unwrap().push(request.clone());
        let next = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(ProviderError::simple(
                    ProviderErrorKind::ProviderFailure,
                    "scripted provider ran out of queued replies",
                ))
            })?;
        on_event(ProviderEvent::Started {
            provider: "ollama".to_string(),
            model: request.model.clone(),
        });
        on_event(ProviderEvent::TextDelta { text: next.clone() });
        Ok(ProviderResponse {
            provider: "ollama".to_string(),
            model: request.model.clone(),
            text: next,
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: Some(ProviderUsage {
                input_tokens: Some(120),
                output_tokens: Some(40),
                raw_metadata: None,
            }),
            metrics: None,
        })
    }
}

/// Path to the compiled `commit` binary under test.
pub fn commit_bin() -> &'static str {
    env!("CARGO_BIN_EXE_commit")
}
