use clap::{Parser, Subcommand, ValueEnum};
use commit::app::{
    AppExitCode, CliOutcome, OutputFormat, run_config_show, run_doctor, run_generate, run_models,
    run_snapshot,
};
use commit::config::{
    CliOverrides, EffectiveConfig, GlobalConfig, default_global_config_path, load_global_config,
    load_repo_config, resolve_effective_config, save_global_config,
};
use commit::environment::LocalSystemProbe;
use commit::generation::{CommitConvention, MessageStyle};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::policy::{HardSafetyLimits, ResourceProfile};
use commit::provider::{OllamaConfig, OllamaProvider};
use commit::supervisor::ExecutionControls;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FormatArg {
    Text,
    Json,
}

impl From<FormatArg> for OutputFormat {
    fn from(v: FormatArg) -> Self {
        match v {
            FormatArg::Text => OutputFormat::Text,
            FormatArg::Json => OutputFormat::Json,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ProfileArg {
    Simple,
    Balanced,
    Quality,
}

impl From<ProfileArg> for ResourceProfile {
    fn from(v: ProfileArg) -> Self {
        match v {
            ProfileArg::Simple => ResourceProfile::Simple,
            ProfileArg::Balanced => ResourceProfile::Balanced,
            ProfileArg::Quality => ResourceProfile::Quality,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ConventionArg {
    Conventional,
    Custom,
}

impl From<ConventionArg> for CommitConvention {
    fn from(v: ConventionArg) -> Self {
        match v {
            ConventionArg::Conventional => CommitConvention::ConventionalCommits,
            ConventionArg::Custom => CommitConvention::Custom,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StyleArg {
    Detailed,
    Concise,
}

impl From<StyleArg> for MessageStyle {
    fn from(v: StyleArg) -> Self {
        match v {
            StyleArg::Detailed => MessageStyle::Detailed,
            StyleArg::Concise => MessageStyle::Concise,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "commit",
    version,
    about = "Local-first AI Git commit assistant"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the interactive keyboard-first terminal interface.
    Tui {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Generate commit-message candidate(s) from staged changes without committing.
    Generate {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Explicitly pin a local model identifier.
        #[arg(long)]
        model: Option<String>,
        /// Resource profile controlling analysis effort and budgets.
        #[arg(long, value_enum)]
        profile: Option<ProfileArg>,
        /// Number of sequential candidates to generate (1-5).
        #[arg(long)]
        count: Option<usize>,
        /// Optional developer-supplied context note.
        #[arg(long)]
        context: Option<String>,
        /// Commit convention mode.
        #[arg(long, value_enum)]
        convention: Option<ConventionArg>,
        /// Commit message detail style (default: detailed).
        #[arg(long, value_enum)]
        style: Option<StyleArg>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect the current staged Git snapshot without invoking AI models.
    Snapshot {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect local Ollama availability, installed models, and loaded models.
    Models {
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect or initialize schema-versioned TOML configuration.
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommands>,
        /// Path inside the target Git repository (for resolving `.commit.toml`).
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Run sanitized environment, Git, Ollama, and configuration diagnostics.
    Doctor {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
}

#[derive(Subcommand)]
enum ConfigCommands {
    /// Display sanitized effective configuration.
    Show,
    /// Write a default global configuration file safely.
    Init {
        /// Overwrite an existing configuration file.
        #[arg(long)]
        force: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("Error: failed to initialize async runtime: {err}");
            return ExitCode::from(AppExitCode::GenerationFailed.as_i32() as u8);
        }
    };

    let outcome = rt.block_on(async_main(cli));
    if !outcome.stdout.is_empty() {
        print!("{}", outcome.stdout);
        if !outcome.stdout.ends_with('\n') {
            println!();
        }
    }
    if !outcome.stderr.is_empty() {
        eprint!("{}", outcome.stderr);
        if !outcome.stderr.ends_with('\n') {
            eprintln!();
        }
    }
    ExitCode::from(outcome.exit_code.as_i32() as u8)
}

async fn async_main(cli: Cli) -> CliOutcome {
    let command = cli.command.unwrap_or(Commands::Snapshot {
        path: PathBuf::from("."),
        format: FormatArg::Text,
    });

    match command {
        Commands::Tui { path } => {
            let eff = match load_effective_for_path(&path, &CliOverrides::default()) {
                Ok(c) => c,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            match commit::tui::run_tui(&path, &eff).await {
                Ok(()) => CliOutcome {
                    exit_code: AppExitCode::Success,
                    stdout: String::new(),
                    stderr: String::new(),
                },
                Err(err) => CliOutcome {
                    exit_code: AppExitCode::GenerationFailed,
                    stdout: String::new(),
                    stderr: format!("Error: {err}\n"),
                },
            }
        }
        Commands::Snapshot { path, format } => {
            run_snapshot(&SubprocessGitBackend, &path, format.into())
        }
        Commands::Models { format } => {
            let eff = match load_effective_for_path(Path::new("."), &CliOverrides::default()) {
                Ok(c) => c,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            let provider = match build_ollama_provider(&eff) {
                Ok(p) => p,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            let cancel = CancellationToken::new();
            run_models(&provider, format.into(), &cancel).await
        }
        Commands::Config {
            action,
            path,
            format,
        } => match action.unwrap_or(ConfigCommands::Show) {
            ConfigCommands::Show => {
                match load_effective_for_path(&path, &CliOverrides::default()) {
                    Ok(eff) => run_config_show(&eff, format.into()),
                    Err(msg) => CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    },
                }
            }
            ConfigCommands::Init { force } => {
                let Some(cfg_path) = default_global_config_path() else {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: "Error: could not determine platform config directory\n"
                            .to_string(),
                    };
                };
                match save_global_config(&cfg_path, &GlobalConfig::default(), force) {
                    Ok(()) => CliOutcome {
                        exit_code: AppExitCode::Success,
                        stdout: format!(
                            "Initialized default configuration at {}\n",
                            cfg_path.display()
                        ),
                        stderr: String::new(),
                    },
                    Err(err) => CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {err}\n"),
                    },
                }
            }
        },
        Commands::Doctor { path, format } => {
            let eff = match load_effective_for_path(&path, &CliOverrides::default()) {
                Ok(c) => c,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            let provider = match build_ollama_provider(&eff) {
                Ok(p) => p,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            let cancel = CancellationToken::new();
            run_doctor(
                &SubprocessGitBackend,
                &path,
                &eff,
                &provider,
                LocalSystemProbe,
                format.into(),
                &cancel,
            )
            .await
        }
        Commands::Generate {
            path,
            model,
            profile,
            count,
            context,
            convention,
            style,
            format,
        } => {
            let overrides = CliOverrides {
                model,
                profile: profile.map(Into::into),
                candidate_count: count,
                message_style: style.map(Into::into),
                developer_context: context,
                convention: convention.map(Into::into),
            };
            let eff = match load_effective_for_path(&path, &overrides) {
                Ok(c) => c,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };
            let provider = match build_ollama_provider(&eff) {
                Ok(p) => p,
                Err(msg) => {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {msg}\n"),
                    };
                }
            };

            let controls = ExecutionControls::new();
            let c_ctrl = controls.clone();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    c_ctrl.cancel_operation();
                }
            });

            let now = SystemTime::now();
            let op_id = format!(
                "op-{}",
                now.duration_since(UNIX_EPOCH)
                    .unwrap_or(Duration::ZERO)
                    .as_millis()
            );
            run_generate(
                SubprocessGitBackend,
                provider,
                LocalSystemProbe,
                &path,
                &eff,
                format.into(),
                &controls,
                &op_id,
                now,
            )
            .await
        }
    }
}

fn load_effective_for_path(
    target_path: &Path,
    overrides: &CliOverrides,
) -> Result<EffectiveConfig, String> {
    let global_path = default_global_config_path();
    let global_cfg = match &global_path {
        Some(p) => load_global_config(p).map_err(|e| e.to_string())?,
        None => None,
    };

    let repo_cfg = match SubprocessGitBackend.capture_snapshot(target_path) {
        Ok(snap) => load_repo_config(&snap.repo_root).map_err(|e| e.to_string())?,
        Err(_) => None,
    };

    resolve_effective_config(
        global_cfg,
        global_path,
        repo_cfg,
        overrides,
        HardSafetyLimits::default(),
    )
    .map_err(|e| e.to_string())
}

fn build_ollama_provider(cfg: &EffectiveConfig) -> Result<OllamaProvider, String> {
    OllamaProvider::new(
        OllamaConfig::default()
            .with_endpoint(&cfg.provider_endpoint)
            .with_timeouts(
                cfg.connect_timeout,
                cfg.request_timeout,
                cfg.stream_idle_timeout,
            ),
    )
    .map_err(|e| e.to_string())
}
