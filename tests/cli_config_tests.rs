//! Comprehensive deterministic tests for M6.1 Configuration Management,
//! End-to-End Headless CLI Workflows, and Non-UTF-8 Evidence ID Uniqueness.

use commit::app::{
    AppExitCode, OutputFormat, run_config_show, run_doctor, run_generate, run_models, run_snapshot,
};
use commit::config::{
    CONFIG_SCHEMA_VERSION, CliOverrides, ConfigError, GlobalConfig, LimitsConfig, RepoConfig,
    load_global_config, load_repo_config, resolve_effective_config, save_global_config,
};
use commit::context::canonical_path_id;
use commit::environment::{CommandOutput, ProbeError, SystemProbe};
use commit::generation::CommitConvention;
use commit::git::{RepoPath, SubprocessGitBackend};
use commit::policy::{HardSafetyLimits, ResourceProfile};
use commit::provider::{
    AiProvider, LoadedModel, OllamaProvider, ProviderCapabilities, ProviderError,
    ProviderErrorKind, ProviderEvent, ProviderHealth, ProviderModel, ProviderModelInfo,
    ProviderRequest, ProviderResponse, ProviderUsage,
};
use commit::supervisor::ExecutionControls;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(700_000)
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m6_1_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_repo(prefix: &str, with_staged: bool) -> PathBuf {
    let dir = make_temp_dir(prefix);
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test User"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("main.rs"), "pub fn run() -> i32 { 1 }\n").unwrap();
    run_git(&dir, &["add", "main.rs"]);
    run_git(&dir, &["commit", "-m", "init"]);
    if with_staged {
        fs::write(dir.join("main.rs"), "pub fn run() -> i32 { 2 }\n").unwrap();
        run_git(&dir, &["add", "main.rs"]);
    }
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[derive(Clone)]
struct MockProbe;
impl SystemProbe for MockProbe {
    fn os_name(&self) -> String {
        "linux".to_string()
    }
    fn os_arch(&self) -> String {
        "x86_64".to_string()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        Some(4)
    }
    fn now(&self) -> SystemTime {
        fixed_time()
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if path == "/proc/meminfo" {
            Ok("MemTotal: 16384000 kB\nMemAvailable: 8192000 kB\n".to_string())
        } else {
            Err(ProbeError::NotFound)
        }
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

#[derive(Clone)]
struct MockCliProvider {
    available: bool,
    models: Vec<String>,
    reply: String,
}

impl AiProvider for MockCliProvider {
    fn provider_id(&self) -> &'static str {
        "ollama"
    }
    async fn health_check(&self, _c: &CancellationToken) -> Result<ProviderHealth, ProviderError> {
        if self.available {
            Ok(ProviderHealth {
                available: true,
                version: Some("0.40.16".to_string()),
            })
        } else {
            Err(ProviderError::simple(
                ProviderErrorKind::ConnectionFailed,
                "unreachable",
            ))
        }
    }
    async fn list_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(self
            .models
            .iter()
            .map(|n| ProviderModel {
                name: n.clone(),
                model: Some(n.clone()),
                digest: None,
                size_bytes: Some(1_000_000_000),
                modified_at: None,
                parameter_size: Some("2B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen2".to_string()),
                families: vec!["qwen2".to_string()],
                format: Some("gguf".to_string()),
            })
            .collect())
    }
    async fn inspect_model(
        &self,
        model_id: &str,
        _c: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        Ok(ProviderModelInfo {
            name: model_id.to_string(),
            digest: None,
            parameter_size: Some("2B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_completion: Some(true),
                ..Default::default()
            },
            thinking_controls: None,
            architecture_context_length: Some(8192),
            configured_context_length: Some(8192),
        })
    }
    async fn list_loaded_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(Vec::new())
    }
    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        _c: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        on_event(ProviderEvent::Started {
            provider: "ollama".to_string(),
            model: request.model.clone(),
        });
        Ok(ProviderResponse {
            provider: "ollama".to_string(),
            model: request.model.clone(),
            text: self.reply.clone(),
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: Some(ProviderUsage {
                input_tokens: Some(40),
                output_tokens: Some(12),
                raw_metadata: None,
            }),
            metrics: None,
        })
    }
}

#[test]
fn test_config_defaults_save_load_schema_and_malformed_handling() {
    let dir = make_temp_dir("cfg_rw");
    let path = dir.join("config.toml");

    // Absent file returns Ok(None).
    assert!(load_global_config(&path).unwrap().is_none());

    let def = GlobalConfig::default();
    save_global_config(&path, &def, false).unwrap();

    // Refuses silent overwrite when overwrite=false.
    assert!(matches!(
        save_global_config(&path, &def, false),
        Err(ConfigError::AlreadyExists(_))
    ));

    let loaded = load_global_config(&path).unwrap().unwrap();
    assert_eq!(loaded, def);

    // Unsupported schema version rejected.
    fs::write(
        &path,
        toml::to_string(&GlobalConfig {
            schema_version: 99,
            ..def.clone()
        })
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        load_global_config(&path),
        Err(ConfigError::UnsupportedSchemaVersion { found: 99, .. })
    ));

    // Malformed TOML rejected clearly.
    fs::write(&path, "not valid = [toml").unwrap();
    assert!(matches!(
        load_global_config(&path),
        Err(ConfigError::MalformedToml { .. })
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_config_precedence_and_repo_cannot_weaken_safety() {
    let global = GlobalConfig {
        profile: ResourceProfile::Balanced,
        limits: LimitsConfig {
            max_input_tokens: Some(6_000),
            allow_remote_endpoint: Some(false),
            require_secret_scan: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    let repo = RepoConfig {
        schema_version: CONFIG_SCHEMA_VERSION,
        profile: Some(ResourceProfile::Quality), // heavier -> ignored!
        preferred_model: Some("repo-model".to_string()),
        convention: None,
        generation: None,
        limits: Some(LimitsConfig {
            max_input_tokens: Some(12_000), // weaker -> ignored by policy evaluator
            allow_remote_endpoint: Some(true), // forbidden -> ignored with warning!
            require_secret_scan: Some(false), // forbidden -> ignored with warning!
            ..Default::default()
        }),
        workload: None,
    };
    let cli = CliOverrides {
        model: Some("cli-model".to_string()),
        convention: Some(CommitConvention::Custom),
        ..Default::default()
    };

    let eff = resolve_effective_config(
        Some(global),
        Some(PathBuf::from("/home/alice/.config/commit/config.toml")),
        Some((PathBuf::from("/home/alice/repo/.commit.toml"), repo)),
        &cli,
        HardSafetyLimits::default(),
    )
    .unwrap();

    assert_eq!(eff.profile, ResourceProfile::Balanced);
    assert_eq!(eff.preferred_model.as_deref(), Some("cli-model"));
    assert_eq!(eff.convention_rules.convention, CommitConvention::Custom);
    assert!(!eff.warnings.is_empty());

    // Sanitized config display redacts usernames in paths.
    let shown = run_config_show(&eff, OutputFormat::Json);
    assert_eq!(shown.exit_code, AppExitCode::Success);
    assert!(!shown.stdout.contains("alice"));
    let _parsed: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
}

#[test]
fn test_repo_config_roundtrip_and_non_utf8_evidence_ids_unique() {
    let repo = make_repo("non_utf8_ids", true);
    fs::write(
        repo.join(".commit.toml"),
        "schema_version = 1\nprofile = \"Simple\"\n",
    )
    .unwrap();
    let loaded = load_repo_config(&repo).unwrap().unwrap();
    assert_eq!(loaded.1.profile, Some(ResourceProfile::Simple));

    // Distinct raw byte paths MUST produce distinct canonical evidence IDs!
    let p_ff = RepoPath::from_bytes(b"weird_\xff.rs".to_vec());
    let p_fe = RepoPath::from_bytes(b"weird_\xfe.rs".to_vec());
    let p_pct = RepoPath::from_bytes(b"weird_%FF.rs".to_vec());
    let id_ff = canonical_path_id(&p_ff);
    let id_fe = canonical_path_id(&p_fe);
    let id_pct = canonical_path_id(&p_pct);
    assert_ne!(id_ff, id_fe);
    assert_ne!(id_ff, id_pct);
    assert_ne!(id_fe, id_pct);
    assert_eq!(id_ff, "weird_%FF.rs");
    assert_eq!(id_fe, "weird_%FE.rs");
    assert_eq!(id_pct, "weird_%25FF.rs");

    #[cfg(unix)]
    {
        use commit::generation::EvidenceCatalog;
        use commit::git::GitBackend;
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        fs::write(
            repo.join(OsStr::from_bytes(b"a_\xff.rs")),
            "pub fn f1() {}\n",
        )
        .unwrap();
        fs::write(
            repo.join(OsStr::from_bytes(b"a_\xfe.rs")),
            "pub fn f2() {}\n",
        )
        .unwrap();
        run_git(&repo, &["add", "."]);
        let backend = SubprocessGitBackend;
        let snap = backend.capture_snapshot(&repo).unwrap();
        let diff = commit::diff::parse_snapshot_diff(&snap).unwrap();
        let analysis = commit::analysis::analyze_staged_changes(&backend, &snap, &diff);
        let budget = commit::context::PreliminaryBudget::new(4000, 16_000);
        let pkg = commit::context::compile_context_with_default_estimator(
            &snap, &diff, &analysis, &budget,
        )
        .unwrap();
        let cat = EvidenceCatalog::from_context_package(&pkg);
        assert!(cat.lookup("file:a_%FF.rs").is_some());
        assert!(cat.lookup("file:a_%FE.rs").is_some());
    }

    let _ = fs::remove_dir_all(&repo);
}

#[tokio::test]
async fn test_cli_snapshot_models_doctor_and_generate_workflows() {
    let repo = make_repo("cli_e2e", true);
    let empty_repo = make_repo("cli_empty", false);
    let eff = resolve_effective_config(
        None,
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();

    // Snapshot command (text & JSON purity).
    let snap_txt = run_snapshot(&SubprocessGitBackend, &repo, OutputFormat::Text);
    assert_eq!(snap_txt.exit_code, AppExitCode::Success);
    assert!(snap_txt.stdout.contains("ast:rust"));

    let snap_json = run_snapshot(&SubprocessGitBackend, &repo, OutputFormat::Json);
    assert_eq!(snap_json.exit_code, AppExitCode::Success);
    assert!(snap_json.stderr.is_empty());
    let snap_v: serde_json::Value = serde_json::from_str(&snap_json.stdout).unwrap();
    assert_eq!(snap_v["staged_file_count"], 1);

    // Empty staged changes -> exit code 3.
    let empty_out = run_generate(
        SubprocessGitBackend,
        MockCliProvider {
            available: true,
            models: vec!["m1".to_string()],
            reply: String::new(),
        },
        MockProbe,
        &empty_repo,
        &eff,
        OutputFormat::Json,
        &ExecutionControls::new(),
        "op-empty",
        fixed_time(),
    )
    .await;
    assert_eq!(empty_out.exit_code, AppExitCode::NotAGitRepoOrNoChanges);

    // Missing Ollama -> exit code 4.
    let down_models = run_models(
        &MockCliProvider {
            available: false,
            models: Vec::new(),
            reply: String::new(),
        },
        OutputFormat::Json,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(down_models.exit_code, AppExitCode::ProviderUnavailable);

    // Doctor JSON output.
    let doc_out = run_doctor(
        &SubprocessGitBackend,
        &repo,
        &eff,
        &MockCliProvider {
            available: true,
            models: vec!["m1".to_string()],
            reply: String::new(),
        },
        MockProbe,
        OutputFormat::Json,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(doc_out.exit_code, AppExitCode::Success);
    let doc_v: serde_json::Value = serde_json::from_str(&doc_out.stdout).unwrap();
    assert_eq!(doc_v["ollama_available"], true);

    // Ambiguous model selection -> exit code 5.
    let ambig = run_generate(
        SubprocessGitBackend,
        MockCliProvider {
            available: true,
            models: vec!["alpha".to_string(), "beta".to_string()],
            reply: String::new(),
        },
        MockProbe,
        &repo,
        &eff,
        OutputFormat::Json,
        &ExecutionControls::new(),
        "op-ambig",
        fixed_time(),
    )
    .await;
    assert_eq!(ambig.exit_code, AppExitCode::SelectionRequired);
    let ambig_v: serde_json::Value = serde_json::from_str(&ambig.stdout).unwrap();
    assert_eq!(ambig_v["candidates"].as_array().unwrap().len(), 2);

    // Explicit model selection + successful workflow + JSON stdout purity + no Git mutation.
    let head_before = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let mut eff_pin = eff.clone();
    eff_pin.preferred_model = Some("beta".to_string());
    let ok = run_generate(
        SubprocessGitBackend,
        MockCliProvider {
            available: true,
            models: vec!["alpha".to_string(), "beta".to_string()],
            reply: r#"{"subject":"feat(main): return 2 from run","body":"Update the CLI entrypoint return value.\n\n- Change run to return 2 instead of 1.","footers":[],"evidence_ids":["file:main.rs"]}"#.to_string(),
        },
        MockProbe,
        &repo,
        &eff_pin,
        OutputFormat::Json,
        &ExecutionControls::new(),
        "op-ok",
        fixed_time(),
    )
    .await;
    assert_eq!(ok.exit_code, AppExitCode::Success);
    assert!(ok.stderr.is_empty());
    let ok_v: serde_json::Value = serde_json::from_str(&ok.stdout).unwrap();
    // M3.8: application-owned deterministic scope resolver strips ungrounded root-file scope `main`.
    assert_eq!(
        ok_v["candidates"][0]["message"]["subject"],
        "feat: return 2 from run"
    );
    assert_eq!(ok_v["candidates"][0]["validation"]["status"], "Valid");
    let head_after = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(head_before.stdout, head_after.stdout);

    // Validation failure reported honestly via JSON stdout.
    let malformed = run_generate(
        SubprocessGitBackend,
        MockCliProvider {
            available: true,
            models: vec!["beta".to_string()],
            reply: "not json".to_string(),
        },
        MockProbe,
        &repo,
        &eff_pin,
        OutputFormat::Json,
        &ExecutionControls::new(),
        "op-bad",
        fixed_time(),
    )
    .await;
    assert_eq!(malformed.exit_code, AppExitCode::GenerationFailed);

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&empty_repo);
}

#[tokio::test]
#[ignore = "optional real-Ollama CLI end-to-end smoke test; requires local Ollama and an already-installed model"]
async fn test_optional_real_ollama_cli_smoke() {
    let Ok(provider) = OllamaProvider::new_default() else {
        return;
    };
    let cancel = CancellationToken::new();
    let Ok(health) = provider.health_check(&cancel).await else {
        eprintln!("skipping optional CLI smoke test: Ollama unavailable");
        return;
    };
    if !health.available {
        return;
    }
    let models = provider.list_models(&cancel).await.unwrap_or_default();
    let Some(first) = models.first() else {
        eprintln!("skipping optional CLI smoke test: no models installed (will not download)");
        return;
    };
    let repo = make_repo("cli_real_smoke", true);
    let mut eff = resolve_effective_config(
        None,
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    eff.preferred_model = Some(first.name.clone());
    let out = run_generate(
        SubprocessGitBackend,
        provider,
        MockProbe,
        &repo,
        &eff,
        OutputFormat::Text,
        &ExecutionControls::new(),
        "op-real-cli",
        SystemTime::now(),
    )
    .await;
    eprintln!(
        "optional real-Ollama smoke model={} exit={:?}\nstdout:\n{}\nstderr:\n{}",
        first.name, out.exit_code, out.stdout, out.stderr
    );
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn config_set_validates_values_persists_and_tracks_sources() {
    use commit::config::{ConfigValueSource, set_global_config_value};
    use commit::generation::MessageStyle;

    // 1. Default provenance.
    let eff_def = resolve_effective_config(
        None,
        None,
        None,
        &CliOverrides::default(),
        HardSafetyLimits::default(),
    )
    .unwrap();
    assert_eq!(eff_def.sources.profile, ConfigValueSource::Default);
    assert_eq!(eff_def.sources.message_style, ConfigValueSource::Default);
    assert_eq!(eff_def.sources.preferred_model, ConfigValueSource::Default);

    // 2. set_global_config_value accepts valid keys/values and rejects invalid ones clearly.
    let mut cfg = GlobalConfig::default();
    set_global_config_value(&mut cfg, "profile", "quality").unwrap();
    set_global_config_value(&mut cfg, "style", "concise").unwrap();
    set_global_config_value(&mut cfg, "model", "qwen2.5-coder:3b").unwrap();
    set_global_config_value(&mut cfg, "count", "2").unwrap();
    assert_eq!(cfg.profile, ResourceProfile::Quality);
    assert_eq!(cfg.generation.style, MessageStyle::Concise);
    assert_eq!(
        cfg.provider.preferred_model.as_deref(),
        Some("qwen2.5-coder:3b")
    );
    assert_eq!(cfg.generation.candidate_count, 2);

    let err_p = set_global_config_value(&mut cfg, "profile", "turbo").unwrap_err();
    assert!(err_p.to_string().contains("simple, balanced, quality"));
    let err_s = set_global_config_value(&mut cfg, "style", "verbose").unwrap_err();
    assert!(err_s.to_string().contains("detailed, concise"));
    let err_k = set_global_config_value(&mut cfg, "bogus", "x").unwrap_err();
    assert!(err_k.to_string().contains("unknown setting"));

    // 3. Atomic persist + reload preserves saved user defaults and reports UserConfig source.
    let dir = std::env::temp_dir().join(format!(
        "commit_cfg_set_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = dir.join("config.toml");
    save_global_config(&path, &cfg, false).unwrap();
    let reloaded = load_global_config(&path).unwrap().unwrap();
    assert_eq!(reloaded.profile, ResourceProfile::Quality);
    assert_eq!(reloaded.generation.style, MessageStyle::Concise);

    // 4. CLI overrides take precedence without altering persisted file.
    let eff_cli = resolve_effective_config(
        Some(reloaded),
        Some(path.clone()),
        None,
        &CliOverrides {
            profile: Some(ResourceProfile::Simple),
            message_style: Some(MessageStyle::Detailed),
            ..Default::default()
        },
        HardSafetyLimits::default(),
    )
    .unwrap();
    assert_eq!(eff_cli.profile, ResourceProfile::Simple);
    assert_eq!(eff_cli.sources.profile, ConfigValueSource::CliOverride);
    assert_eq!(
        eff_cli.generation_options.message_style,
        MessageStyle::Detailed
    );
    assert_eq!(
        eff_cli.sources.message_style,
        ConfigValueSource::CliOverride
    );
    assert_eq!(
        eff_cli.sources.preferred_model,
        ConfigValueSource::UserConfig
    );

    let show_txt = run_config_show(&eff_cli, OutputFormat::Text);
    assert!(show_txt.stdout.contains("[CLI override]"));
    assert!(show_txt.stdout.contains("[user config]"));
    assert!(show_txt.stdout.contains("style:"));

    let show_json = run_config_show(&eff_cli, OutputFormat::Json);
    let parsed: serde_json::Value = serde_json::from_str(&show_json.stdout).unwrap();
    assert_eq!(parsed["sources"]["profile"], "CliOverride");
    assert_eq!(parsed["sources"]["message_style"], "CliOverride");
    assert_eq!(parsed["sources"]["preferred_model"], "UserConfig");

    // Persisted file remains unchanged after CLI overrides.
    let after = load_global_config(&path).unwrap().unwrap();
    assert_eq!(after.profile, ResourceProfile::Quality);
    assert_eq!(after.generation.style, MessageStyle::Concise);

    let _ = fs::remove_dir_all(&dir);
}
