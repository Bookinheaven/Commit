//! Schema-versioned TOML configuration management with strict safety precedence.
//!
//! Precedence:
//! 1. Application `HardSafetyLimits`
//! 2. Global user configuration (`config.toml` in platform config dir)
//! 3. Repository overrides (`.commit.toml` — tighten-only; never weakens safety)
//! 4. Explicit CLI overrides (still clamped by `HardSafetyLimits`)
//!
//! Never stores credentials, never silently overwrites malformed config files,
//! and writes updates atomically with restrictive `0600` permissions on Unix.

use crate::environment::sanitize_text;
use crate::generation::{
    CommitConvention, CommitConventionRules, GenerationOptions, MAX_CANDIDATE_COUNT, MessageStyle,
};
use crate::policy::{
    CustomWorkloadLimits, EffectivePolicyInputs, HardSafetyLimits, PolicyPreferences,
    ResolvedWorkloadLimits, ResourceProfile, WorkloadMode, WorkloadSafetyCeilings,
    resolve_workload_limits,
};
use crate::provider::{DEFAULT_OLLAMA_ENDPOINT, validate_loopback_endpoint};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use thiserror::Error;

/// Current configuration schema version.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Repository-level optional config filename inside the Git repository root.
pub const REPO_CONFIG_FILENAME: &str = ".commit.toml";

static CONFIG_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors emitted during configuration loading, validation, or saving.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error on configuration file '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("malformed TOML in configuration file '{path}': {message}")]
    MalformedToml { path: String, message: String },

    #[error("unsupported config schema_version {found} in '{path}' (expected {expected})")]
    UnsupportedSchemaVersion {
        path: String,
        found: u32,
        expected: u32,
    },

    #[error("invalid configuration value: {0}")]
    InvalidValue(String),

    #[error("refusing to overwrite existing configuration file: {0}")]
    AlreadyExists(String),
}

/// Provider settings inside global user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub provider: String,
    pub endpoint: String,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub preferred_model: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            provider: "ollama".to_string(),
            endpoint: DEFAULT_OLLAMA_ENDPOINT.to_string(),
            connect_timeout_secs: 5,
            request_timeout_secs: 120,
            stream_idle_timeout_secs: 30,
            preferred_model: None,
        }
    }
}

/// Configurable commit convention settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConventionConfig {
    pub convention: CommitConvention,
    pub allowed_types: Vec<String>,
    pub allow_scope: bool,
    pub require_scope: bool,
    #[serde(default)]
    pub scope_aliases: std::collections::BTreeMap<String, String>,
    pub allow_breaking_change_marker: bool,
    pub require_breaking_footer_for_bang: bool,
    pub required_footer_tokens: Vec<String>,
    pub allowed_footer_tokens: Option<Vec<String>>,
    pub custom_subject_prefix_required: Option<String>,
    pub max_subject_chars: Option<usize>,
    pub enforce_subject_length_as_error: bool,
    pub max_body_line_chars: Option<usize>,
    pub enforce_body_wrap_as_error: bool,
}

impl Default for ConventionConfig {
    fn default() -> Self {
        Self::from_rules(&CommitConventionRules::default())
    }
}

impl ConventionConfig {
    pub fn from_rules(rules: &CommitConventionRules) -> Self {
        Self {
            convention: rules.convention,
            allowed_types: rules.allowed_types.clone(),
            allow_scope: rules.allow_scope,
            require_scope: rules.require_scope,
            scope_aliases: rules.scope_aliases.clone(),
            allow_breaking_change_marker: rules.allow_breaking_change_marker,
            require_breaking_footer_for_bang: rules.require_breaking_footer_for_bang,
            required_footer_tokens: rules.required_footer_tokens.clone(),
            allowed_footer_tokens: rules.allowed_footer_tokens.clone(),
            custom_subject_prefix_required: rules.custom_subject_prefix_required.clone(),
            max_subject_chars: rules.max_subject_chars,
            enforce_subject_length_as_error: rules.enforce_subject_length_as_error,
            max_body_line_chars: rules.max_body_line_chars,
            enforce_body_wrap_as_error: rules.enforce_body_wrap_as_error,
        }
    }

    pub fn to_rules(&self) -> CommitConventionRules {
        CommitConventionRules {
            convention: self.convention,
            allowed_types: self.allowed_types.clone(),
            allow_scope: self.allow_scope,
            require_scope: self.require_scope,
            scope_aliases: self.scope_aliases.clone(),
            allow_breaking_change_marker: self.allow_breaking_change_marker,
            require_breaking_footer_for_bang: self.require_breaking_footer_for_bang,
            required_footer_tokens: self.required_footer_tokens.clone(),
            allowed_footer_tokens: self.allowed_footer_tokens.clone(),
            custom_subject_prefix_required: self.custom_subject_prefix_required.clone(),
            max_subject_chars: self.max_subject_chars,
            enforce_subject_length_as_error: self.enforce_subject_length_as_error,
            max_body_line_chars: self.max_body_line_chars,
            enforce_body_wrap_as_error: self.enforce_body_wrap_as_error,
        }
    }
}

/// Generation preference defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationConfig {
    pub candidate_count: usize,
    #[serde(default)]
    pub style: MessageStyle,
    pub include_body: bool,
    pub temperature: Option<f32>,
    pub default_developer_context: Option<String>,
}

impl Default for GenerationConfig {
    fn default() -> Self {
        Self {
            candidate_count: 1,
            style: MessageStyle::Detailed,
            include_body: true,
            temperature: Some(0.2),
            default_developer_context: None,
        }
    }
}

/// Optional partial generation overrides allowed in `.commit.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialGenerationConfig {
    pub candidate_count: Option<usize>,
    pub style: Option<MessageStyle>,
    pub include_body: Option<bool>,
    pub temperature: Option<f32>,
    pub default_developer_context: Option<String>,
}

/// Resource and safety preference overrides (never stores credentials).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_serialized_bytes: Option<usize>,
    pub max_request_timeout_secs: Option<u64>,
    pub max_selected_files: Option<usize>,
    pub max_evidence_units: Option<usize>,
    pub max_concurrency: Option<usize>,
    pub gpu_temp_stop_c: Option<f64>,
    pub allow_remote_endpoint: Option<bool>,
    pub require_secret_scan: Option<bool>,
}

impl LimitsConfig {
    pub fn to_policy_prefs(&self, profile: Option<ResourceProfile>) -> PolicyPreferences {
        PolicyPreferences {
            profile,
            max_input_tokens: self.max_input_tokens,
            max_output_tokens: self.max_output_tokens,
            max_serialized_bytes: self.max_serialized_bytes,
            max_request_timeout: self.max_request_timeout_secs.map(Duration::from_secs),
            max_selected_files: self.max_selected_files,
            max_evidence_units: self.max_evidence_units,
            max_concurrency: self.max_concurrency,
            gpu_temp_stop_c: self.gpu_temp_stop_c,
            allow_remote_endpoint: self.allow_remote_endpoint,
            require_secret_scan: self.require_secret_scan,
        }
    }
}

/// Schema-versioned workload policy configuration (`[workload]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkloadConfig {
    #[serde(default)]
    pub mode: WorkloadMode,
    #[serde(default)]
    pub extended: Option<CustomWorkloadLimits>,
    #[serde(default)]
    pub custom: Option<CustomWorkloadLimits>,
}

/// Optional tighten-only workload overrides allowed in `.commit.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoWorkloadConfig {
    pub mode: Option<WorkloadMode>,
    pub extended: Option<CustomWorkloadLimits>,
    pub custom: Option<CustomWorkloadLimits>,
}

/// Schema-versioned global user configuration (`config.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    pub schema_version: u32,
    pub profile: ResourceProfile,
    pub provider: ProviderConfig,
    pub convention: ConventionConfig,
    pub generation: GenerationConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub workload: WorkloadConfig,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            profile: ResourceProfile::Balanced,
            provider: ProviderConfig::default(),
            convention: ConventionConfig::default(),
            generation: GenerationConfig::default(),
            limits: LimitsConfig::default(),
            workload: WorkloadConfig::default(),
        }
    }
}

/// Optional repository-specific configuration (`.commit.toml`).
///
/// Repository settings may ONLY tighten safety/resource limits; they can never
/// enable remote endpoints, disable secret scanning, or raise hard ceilings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoConfig {
    pub schema_version: u32,
    pub profile: Option<ResourceProfile>,
    pub preferred_model: Option<String>,
    pub convention: Option<ConventionConfig>,
    pub generation: Option<PartialGenerationConfig>,
    pub limits: Option<LimitsConfig>,
    #[serde(default)]
    pub workload: Option<RepoWorkloadConfig>,
}

/// Explicit command-line overrides applied subject to `HardSafetyLimits`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CliOverrides {
    pub model: Option<String>,
    pub profile: Option<ResourceProfile>,
    pub candidate_count: Option<usize>,
    pub message_style: Option<MessageStyle>,
    pub developer_context: Option<String>,
    pub convention: Option<CommitConvention>,
    pub workload_mode: Option<WorkloadMode>,
    pub custom_workload: Option<CustomWorkloadLimits>,
    pub approve_extended_workload: bool,
}

/// Origin of an effective configuration setting for transparent diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConfigValueSource {
    Default,
    UserConfig,
    RepoConfig,
    CliOverride,
    SessionOverride,
}

impl ConfigValueSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::UserConfig => "user config",
            Self::RepoConfig => "repo config",
            Self::CliOverride => "CLI override",
            Self::SessionOverride => "session override",
        }
    }
}

/// Source tracking for primary user-configurable generation settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigSources {
    pub profile: ConfigValueSource,
    pub message_style: ConfigValueSource,
    pub preferred_model: ConfigValueSource,
    pub convention: ConfigValueSource,
    pub candidate_count: ConfigValueSource,
    pub workload_mode: ConfigValueSource,
}

impl Default for ConfigSources {
    fn default() -> Self {
        Self {
            profile: ConfigValueSource::Default,
            message_style: ConfigValueSource::Default,
            preferred_model: ConfigValueSource::Default,
            convention: ConfigValueSource::Default,
            candidate_count: ConfigValueSource::Default,
            workload_mode: ConfigValueSource::Default,
        }
    }
}

/// Resolved effective configuration ready for application execution.
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub schema_version: u32,
    pub profile: ResourceProfile,
    pub workload: ResolvedWorkloadLimits,
    pub approve_extended_workload: bool,
    pub provider_name: String,
    pub provider_endpoint: String,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub stream_idle_timeout: Duration,
    pub preferred_model: Option<String>,
    pub convention_rules: CommitConventionRules,
    pub generation_options: GenerationOptions,
    pub policy_inputs: EffectivePolicyInputs,
    pub sources: ConfigSources,
    pub global_config_path: Option<PathBuf>,
    pub repo_config_path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// Privacy-sanitized snapshot of effective configuration for diagnostic display.
#[derive(Debug, Clone, Serialize)]
pub struct SanitizedConfigView {
    pub schema_version: u32,
    pub profile: ResourceProfile,
    pub workload_mode: WorkloadMode,
    pub workload_max_input_tokens: u64,
    pub workload_max_output_tokens: u64,
    pub workload_max_duration_secs: u64,
    pub workload_max_analysis_units: usize,
    pub workload_max_batches: usize,
    pub provider_name: String,
    pub provider_endpoint: String,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub preferred_model: Option<String>,
    pub convention: CommitConvention,
    pub candidate_count: usize,
    pub message_style: MessageStyle,
    pub include_body: bool,
    pub allow_remote_endpoint: bool,
    pub require_secret_scan: bool,
    pub sources: ConfigSources,
    pub global_config_path: Option<String>,
    pub repo_config_path: Option<String>,
    pub warnings: Vec<String>,
}

impl EffectiveConfig {
    pub fn sanitized_view(&self) -> SanitizedConfigView {
        let global_remote = self.policy_inputs.hard_limits.allow_remote_endpoint
            && self
                .policy_inputs
                .global_prefs
                .allow_remote_endpoint
                .unwrap_or(false);
        let resolved_remote = match self.policy_inputs.repo_prefs.allow_remote_endpoint {
            Some(false) => false,
            _ => global_remote,
        };
        let global_scan = self.policy_inputs.hard_limits.require_secret_scan
            || self
                .policy_inputs
                .global_prefs
                .require_secret_scan
                .unwrap_or(true);
        let resolved_scan = match self.policy_inputs.repo_prefs.require_secret_scan {
            Some(true) => true,
            _ => global_scan,
        };
        SanitizedConfigView {
            schema_version: self.schema_version,
            profile: self.profile,
            workload_mode: self.workload.mode,
            workload_max_input_tokens: self.workload.max_input_tokens,
            workload_max_output_tokens: self.workload.max_output_tokens,
            workload_max_duration_secs: self.workload.max_duration_secs,
            workload_max_analysis_units: self.workload.max_analysis_units,
            workload_max_batches: self.workload.max_batches,
            provider_name: self.provider_name.clone(),
            provider_endpoint: self.provider_endpoint.clone(),
            connect_timeout_secs: self.connect_timeout.as_secs(),
            request_timeout_secs: self.request_timeout.as_secs(),
            stream_idle_timeout_secs: self.stream_idle_timeout.as_secs(),
            preferred_model: self.preferred_model.clone(),
            convention: self.convention_rules.convention,
            candidate_count: self.generation_options.candidate_count,
            message_style: self.generation_options.message_style,
            include_body: self.generation_options.include_body,
            allow_remote_endpoint: resolved_remote,
            require_secret_scan: resolved_scan,
            sources: self.sources.clone(),
            global_config_path: self
                .global_config_path
                .as_ref()
                .map(|p| sanitize_text(&p.display().to_string())),
            repo_config_path: self
                .repo_config_path
                .as_ref()
                .map(|p| sanitize_text(&p.display().to_string())),
            warnings: self.warnings.clone(),
        }
    }
}

/// Resolve the platform-appropriate global configuration file path without hardcoding homes.
pub fn default_global_config_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("commit").join("config.toml"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("commit")
                .join("config.toml"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join("commit").join("config.toml"));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(home) = std::env::var_os("HOME") {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("commit")
                .join("config.toml"),
        );
    }
    None
}

/// Resolve the platform-appropriate directory for recoverable operation checkpoints.
pub fn default_checkpoint_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("commit").join("checkpoints"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("commit")
                .join("checkpoints"),
        );
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return Some(PathBuf::from(appdata).join("commit").join("checkpoints"));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(home) = std::env::var_os("HOME") {
        return Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("commit")
                .join("checkpoints"),
        );
    }
    None
}

/// Load a global configuration file (`Ok(None)` when absent; never silently ignores malformed files).
pub fn load_global_config(path: &Path) -> Result<Option<GlobalConfig>, ConfigError> {
    let display = sanitize_text(&path.display().to_string());
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::Io {
                path: display,
                source,
            });
        }
    };

    let cfg: GlobalConfig = toml::from_str(&raw).map_err(|err| ConfigError::MalformedToml {
        path: display.clone(),
        message: err.to_string(),
    })?;
    if cfg.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            path: display,
            found: cfg.schema_version,
            expected: CONFIG_SCHEMA_VERSION,
        });
    }
    validate_global_config(&cfg)?;
    Ok(Some(cfg))
}

/// Load optional repository configuration (`.commit.toml` inside `repo_root`).
pub fn load_repo_config(repo_root: &Path) -> Result<Option<(PathBuf, RepoConfig)>, ConfigError> {
    let path = repo_root.join(REPO_CONFIG_FILENAME);
    let display = sanitize_text(&path.display().to_string());
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ConfigError::Io {
                path: display,
                source,
            });
        }
    };

    let cfg: RepoConfig = toml::from_str(&raw).map_err(|err| ConfigError::MalformedToml {
        path: display.clone(),
        message: err.to_string(),
    })?;
    if cfg.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            path: display,
            found: cfg.schema_version,
            expected: CONFIG_SCHEMA_VERSION,
        });
    }
    Ok(Some((path, cfg)))
}

/// Atomically write a global configuration file with `0600` permissions on Unix.
///
/// Refuses to overwrite an existing file unless `overwrite` is `true`.
pub fn save_global_config(
    path: &Path,
    config: &GlobalConfig,
    overwrite: bool,
) -> Result<(), ConfigError> {
    validate_global_config(config)?;
    let display = sanitize_text(&path.display().to_string());
    if path.exists() && !overwrite {
        return Err(ConfigError::AlreadyExists(display));
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: display.clone(),
            source,
        })?;
    }

    let serialized = toml::to_string_pretty(config)
        .map_err(|e| ConfigError::InvalidValue(format!("failed to serialize TOML: {e}")))?;

    let seq = CONFIG_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".tmp-config-{}-{seq}", std::process::id());
    let tmp_path = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(serialized.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io {
            path: display,
            source,
        });
    }

    if let Err(source) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io {
            path: display,
            source,
        });
    }

    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(df) = std::fs::File::open(parent)
    {
        let _ = df.sync_all();
    }

    Ok(())
}

/// Merge defaults, global config, repo config, and CLI overrides under strict precedence.
pub fn resolve_effective_config(
    global: Option<GlobalConfig>,
    global_path: Option<PathBuf>,
    repo: Option<(PathBuf, RepoConfig)>,
    cli: &CliOverrides,
    hard_limits: HardSafetyLimits,
) -> Result<EffectiveConfig, ConfigError> {
    let mut warnings = Vec::new();
    let has_global = global.is_some();
    let base = global.unwrap_or_default();
    validate_global_config(&base)?;
    let mut sources = ConfigSources {
        profile: if has_global {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
        message_style: if has_global {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
        preferred_model: if has_global && base.provider.preferred_model.is_some() {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
        convention: if has_global {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
        candidate_count: if has_global {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
        workload_mode: if has_global {
            ConfigValueSource::UserConfig
        } else {
            ConfigValueSource::Default
        },
    };

    let (repo_path, repo_cfg) = match repo {
        Some((p, c)) => (Some(p), Some(c)),
        None => (None, None),
    };

    // Convention rules: repo may override, CLI may override convention mode.
    let mut rules = base.convention.to_rules();
    if let Some(rc) = &repo_cfg
        && let Some(r_conv) = &rc.convention
    {
        rules = r_conv.to_rules();
        sources.convention = ConfigValueSource::RepoConfig;
    }
    if let Some(cli_conv) = cli.convention {
        rules.convention = cli_conv;
        sources.convention = ConfigValueSource::CliOverride;
    }

    // Generation options (`MessageStyle` is independent of resource profiles and conventions).
    let mut gen_opts = GenerationOptions {
        candidate_count: base.generation.candidate_count,
        message_style: base.generation.style,
        include_body: base.generation.include_body,
        temperature: base.generation.temperature,
        developer_context: base.generation.default_developer_context.clone(),
        revision: None,
    };
    if let Some(rc) = &repo_cfg
        && let Some(rg) = &rc.generation
    {
        if let Some(c) = rg.candidate_count {
            gen_opts.candidate_count = c;
            sources.candidate_count = ConfigValueSource::RepoConfig;
        }
        if let Some(s) = rg.style {
            gen_opts.message_style = s;
            sources.message_style = ConfigValueSource::RepoConfig;
        }
        if let Some(b) = rg.include_body {
            gen_opts.include_body = b;
        }
        if let Some(t) = rg.temperature {
            gen_opts.temperature = Some(t);
        }
        if let Some(ctx) = &rg.default_developer_context {
            gen_opts.developer_context = Some(ctx.clone());
        }
    }
    if let Some(c) = cli.candidate_count {
        gen_opts.candidate_count = c;
        sources.candidate_count = ConfigValueSource::CliOverride;
    }
    if let Some(s) = cli.message_style {
        gen_opts.message_style = s;
        sources.message_style = ConfigValueSource::CliOverride;
    }
    if let Some(ctx) = &cli.developer_context {
        gen_opts.developer_context = Some(ctx.clone());
    }

    if gen_opts.candidate_count == 0 || gen_opts.candidate_count > MAX_CANDIDATE_COUNT {
        return Err(ConfigError::InvalidValue(format!(
            "candidate_count ({}) must be between 1 and {MAX_CANDIDATE_COUNT}",
            gen_opts.candidate_count
        )));
    }

    // Preferred model: CLI > repo > global.
    let preferred_model = if let Some(m) = &cli.model {
        sources.preferred_model = ConfigValueSource::CliOverride;
        Some(m.clone())
    } else if let Some(m) = repo_cfg.as_ref().and_then(|r| r.preferred_model.clone()) {
        sources.preferred_model = ConfigValueSource::RepoConfig;
        Some(m)
    } else {
        base.provider.preferred_model.clone()
    };

    // Build layered PolicyPreferences (strict safety precedence enforced by policy evaluator).
    let global_profile = if let Some(p) = cli.profile {
        sources.profile = ConfigValueSource::CliOverride;
        p
    } else {
        base.profile
    };
    let global_prefs = base.limits.to_policy_prefs(Some(global_profile));
    let repo_prefs = repo_cfg
        .as_ref()
        .map(|r| {
            let mut prefs = r
                .limits
                .as_ref()
                .map(|l| l.to_policy_prefs(r.profile))
                .unwrap_or_else(|| PolicyPreferences {
                    profile: r.profile,
                    ..Default::default()
                });
            // If user explicitly passed --profile on CLI, don't let repo override the CLI choice upward.
            if cli.profile.is_some() {
                prefs.profile = None;
            }
            prefs
        })
        .unwrap_or_default();

    // Emit explicit warnings if repo attempted to weaken remote/scan privacy flags.
    if let Some(rc) = &repo_cfg
        && let Some(rl) = &rc.limits
    {
        if rl.allow_remote_endpoint == Some(true) {
            warnings.push(
                "repository config attempted allow_remote_endpoint=true; ignored for safety"
                    .to_string(),
            );
        }
        if rl.require_secret_scan == Some(false) {
            warnings.push(
                "repository config attempted require_secret_scan=false; ignored for safety"
                    .to_string(),
            );
        }
    }

    // Validate global provider endpoint is strictly loopback-only in local-first mode.
    if !hard_limits.allow_remote_endpoint {
        validate_loopback_endpoint(&base.provider.endpoint)
            .map_err(|e| ConfigError::InvalidValue(e.to_string()))?;
    }

    let effective_profile = match repo_prefs.profile {
        Some(rp) if profile_weight(rp) < profile_weight(global_profile) => {
            sources.profile = ConfigValueSource::RepoConfig;
            rp
        }
        Some(rp) if profile_weight(rp) > profile_weight(global_profile) => {
            warnings.push(format!(
                "repository profile {:?} ignored because it exceeds global/CLI profile {:?}",
                rp, global_profile
            ));
            global_profile
        }
        _ => global_profile,
    };

    // Resolve independent workload policy (`Standard` default; `.commit.toml` may only tighten).
    let base_mode = if let Some(m) = cli.workload_mode {
        sources.workload_mode = ConfigValueSource::CliOverride;
        m
    } else {
        base.workload.mode
    };
    let mut workload_mode = base_mode;
    if let Some(rc) = &repo_cfg
        && let Some(rw) = &rc.workload
        && let Some(rm) = rw.mode
    {
        if rm != WorkloadMode::Standard && base_mode == WorkloadMode::Standard {
            warnings.push(
                "repository config attempted to enable Extended/Custom workload mode; ignored for safety"
                    .to_string(),
            );
        } else if rm == WorkloadMode::Standard && cli.workload_mode.is_none() {
            workload_mode = WorkloadMode::Standard;
            sources.workload_mode = ConfigValueSource::RepoConfig;
        }
    }
    let workload_overrides = match workload_mode {
        WorkloadMode::Standard => cli.custom_workload.as_ref(),
        WorkloadMode::Extended => cli
            .custom_workload
            .as_ref()
            .or(base.workload.extended.as_ref()),
        WorkloadMode::Custom => cli
            .custom_workload
            .as_ref()
            .or(base.workload.custom.as_ref()),
    };
    let workload_ceilings = WorkloadSafetyCeilings::default();
    let mut workload = resolve_workload_limits(
        workload_mode,
        effective_profile,
        workload_overrides,
        &workload_ceilings,
    )
    .map_err(|e| ConfigError::InvalidValue(e.to_string()))?;
    // Allow repo `[workload]` to tighten limits strictly downward (never raise).
    if let Some(rc) = &repo_cfg
        && let Some(rw) = &rc.workload
        && let Some(rl) = match workload.mode {
            WorkloadMode::Extended => rw.extended.as_ref(),
            WorkloadMode::Custom => rw.custom.as_ref(),
            WorkloadMode::Standard => None,
        }
    {
        if let Some(v) = rl.max_input_tokens {
            workload.max_input_tokens = workload.max_input_tokens.min(v.max(1));
        }
        if let Some(v) = rl.max_output_tokens {
            workload.max_output_tokens = workload.max_output_tokens.min(v.max(1));
        }
        if let Some(v) = rl.max_duration_seconds {
            workload.max_duration_secs = workload.max_duration_secs.min(v.max(1));
        }
        if let Some(v) = rl.max_analysis_units {
            workload.max_analysis_units = workload.max_analysis_units.min(v.max(1));
        }
        if let Some(v) = rl.max_batches {
            workload.max_batches = workload.max_batches.min(v.max(1));
        }
        if let Some(v) = rl.max_requests {
            workload.max_requests = workload.max_requests.min(v.max(1));
        }
    }

    let policy_inputs = EffectivePolicyInputs {
        hard_limits,
        global_prefs,
        repo_prefs,
    };

    Ok(EffectiveConfig {
        schema_version: CONFIG_SCHEMA_VERSION,
        profile: effective_profile,
        workload,
        approve_extended_workload: cli.approve_extended_workload,
        provider_name: base.provider.provider,
        provider_endpoint: base.provider.endpoint,
        connect_timeout: Duration::from_secs(base.provider.connect_timeout_secs),
        request_timeout: Duration::from_secs(base.provider.request_timeout_secs),
        stream_idle_timeout: Duration::from_secs(base.provider.stream_idle_timeout_secs),
        preferred_model,
        convention_rules: rules,
        generation_options: gen_opts,
        policy_inputs,
        sources,
        global_config_path: global_path,
        repo_config_path: repo_path,
        warnings,
    })
}

fn validate_global_config(cfg: &GlobalConfig) -> Result<(), ConfigError> {
    if cfg.schema_version != CONFIG_SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedSchemaVersion {
            path: "in-memory".to_string(),
            found: cfg.schema_version,
            expected: CONFIG_SCHEMA_VERSION,
        });
    }
    if cfg.provider.provider.trim().is_empty() {
        return Err(ConfigError::InvalidValue(
            "provider.provider must not be empty".to_string(),
        ));
    }
    if cfg.provider.provider != "ollama" {
        return Err(ConfigError::InvalidValue(format!(
            "unsupported provider '{}'; only 'ollama' is supported in this release",
            cfg.provider.provider
        )));
    }
    validate_loopback_endpoint(&cfg.provider.endpoint)
        .map_err(|e| ConfigError::InvalidValue(e.to_string()))?;
    if cfg.provider.connect_timeout_secs == 0
        || cfg.provider.request_timeout_secs == 0
        || cfg.provider.stream_idle_timeout_secs == 0
    {
        return Err(ConfigError::InvalidValue(
            "provider timeouts must be greater than zero seconds".to_string(),
        ));
    }
    if cfg.generation.candidate_count == 0 || cfg.generation.candidate_count > MAX_CANDIDATE_COUNT {
        return Err(ConfigError::InvalidValue(format!(
            "generation.candidate_count ({}) must be between 1 and {MAX_CANDIDATE_COUNT}",
            cfg.generation.candidate_count
        )));
    }
    if cfg.convention.convention == CommitConvention::ConventionalCommits
        && cfg.convention.allowed_types.is_empty()
    {
        return Err(ConfigError::InvalidValue(
            "convention.allowed_types must not be empty for Conventional Commits".to_string(),
        ));
    }
    Ok(())
}

/// Update one supported global configuration preference by key/value name.
///
/// Produces clear, actionable errors listing allowed values for invalid keys or values.
pub fn set_global_config_value(
    cfg: &mut GlobalConfig,
    key: &str,
    value: &str,
) -> Result<String, ConfigError> {
    let norm_key = key.trim().to_ascii_lowercase();
    let trimmed = value.trim();
    match norm_key.as_str() {
        "profile" => {
            let parsed = match trimmed.to_ascii_lowercase().as_str() {
                "simple" => ResourceProfile::Simple,
                "balanced" => ResourceProfile::Balanced,
                "quality" => ResourceProfile::Quality,
                _ => {
                    return Err(ConfigError::InvalidValue(format!(
                        "invalid profile '{trimmed}'; supported values: simple, balanced, quality"
                    )));
                }
            };
            cfg.profile = parsed;
            Ok(format!("profile = {parsed:?}"))
        }
        "style" | "message_style" => {
            let parsed = match trimmed.to_ascii_lowercase().as_str() {
                "detailed" => MessageStyle::Detailed,
                "concise" => MessageStyle::Concise,
                _ => {
                    return Err(ConfigError::InvalidValue(format!(
                        "invalid style '{trimmed}'; supported values: detailed, concise"
                    )));
                }
            };
            cfg.generation.style = parsed;
            Ok(format!("style = {parsed:?}"))
        }
        "model" | "preferred_model" => {
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed.eq_ignore_ascii_case("auto")
            {
                cfg.provider.preferred_model = None;
                Ok("preferred_model = (auto/select)".to_string())
            } else {
                cfg.provider.preferred_model = Some(trimmed.to_string());
                Ok(format!("preferred_model = {trimmed}"))
            }
        }
        "convention" => {
            let parsed = match trimmed.to_ascii_lowercase().as_str() {
                "conventional" | "conventionalcommits" => CommitConvention::ConventionalCommits,
                "custom" => CommitConvention::Custom,
                _ => {
                    return Err(ConfigError::InvalidValue(format!(
                        "invalid convention '{trimmed}'; supported values: conventional, custom"
                    )));
                }
            };
            cfg.convention.convention = parsed;
            Ok(format!("convention = {parsed:?}"))
        }
        "count" | "candidate_count" => {
            let n: usize = trimmed.parse().map_err(|_| {
                ConfigError::InvalidValue(format!(
                    "invalid count '{trimmed}'; expected an integer between 1 and {MAX_CANDIDATE_COUNT}"
                ))
            })?;
            if n == 0 || n > MAX_CANDIDATE_COUNT {
                return Err(ConfigError::InvalidValue(format!(
                    "invalid count '{n}'; expected an integer between 1 and {MAX_CANDIDATE_COUNT}"
                )));
            }
            cfg.generation.candidate_count = n;
            Ok(format!("candidate_count = {n}"))
        }
        "workload" | "workload_mode" => {
            let parsed = match trimmed.to_ascii_lowercase().as_str() {
                "standard" => WorkloadMode::Standard,
                "extended" => WorkloadMode::Extended,
                "custom" => WorkloadMode::Custom,
                _ => {
                    return Err(ConfigError::InvalidValue(format!(
                        "invalid workload '{trimmed}'; supported values: standard, extended, custom"
                    )));
                }
            };
            cfg.workload.mode = parsed;
            Ok(format!("workload.mode = {parsed:?}"))
        }
        _ => Err(ConfigError::InvalidValue(format!(
            "unknown setting '{key}'; supported keys: profile, style, model, convention, count, workload"
        ))),
    }
}

fn profile_weight(p: ResourceProfile) -> u8 {
    match p {
        ResourceProfile::Simple => 0,
        ResourceProfile::Balanced => 1,
        ResourceProfile::Quality => 2,
    }
}
