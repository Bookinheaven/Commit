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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StrategyArg {
    Single,
    Hierarchical,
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
        /// Execution strategy (single-pass default or sequential hierarchical analysis).
        #[arg(long, value_enum, default_value_t = StrategyArg::Single)]
        strategy: StrategyArg,
        /// Print the dry-run analysis plan without calling any AI model.
        #[arg(long)]
        dry_run_plan: bool,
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
    /// Human-approved Git workflow operations (status, branches, commit, push, commit-push, merge).
    Git {
        #[command(subcommand)]
        action: GitCommands,
    },
}

#[derive(Subcommand)]
enum GitCommands {
    /// Inspect read-only repository status, remotes, divergence, and recent commits.
    Status {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// List local branches with upstream and ahead/behind counts.
    Branches {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Create a Git commit from the existing staged index (requires explicit approval).
    Commit {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, conflicts_with = "message_file")]
        message: Option<String>,
        #[arg(long, conflicts_with = "message")]
        message_file: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Push existing local commits without force flags (requires explicit approval).
    Push {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Commit staged changes and then separately approve pushing the new commit.
    CommitPush {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, conflicts_with = "message_file")]
        message: Option<String>,
        #[arg(long, conflicts_with = "message")]
        message_file: Option<PathBuf>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Merge <source-branch> into the current branch after clean merge-tree preflight.
    Merge {
        source_branch: String,
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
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
            strategy,
            dry_run_plan,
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

            if dry_run_plan {
                let snap = match SubprocessGitBackend.capture_snapshot(&path) {
                    Ok(s) => s,
                    Err(err) => {
                        return CliOutcome {
                            exit_code: AppExitCode::NotAGitRepoOrNoChanges,
                            stdout: String::new(),
                            stderr: format!("Error: {err}\n"),
                        };
                    }
                };
                let parsed = match commit::diff::parse_snapshot_diff(&snap) {
                    Ok(d) => d,
                    Err(err) => {
                        return CliOutcome {
                            exit_code: AppExitCode::GenerationFailed,
                            stdout: String::new(),
                            stderr: format!("Error: {err}\n"),
                        };
                    }
                };
                let analysis =
                    commit::analysis::analyze_staged_changes(&SubprocessGitBackend, &snap, &parsed);
                let limits =
                    commit::hierarchical::HierarchicalBudgetLimits::for_profile(eff.profile);
                let unit_plan = commit::hierarchical::build_analysis_unit_plan(
                    &snap, &parsed, &analysis, &limits,
                );
                let monitor = commit::environment::ResourceMonitor::new(LocalSystemProbe);
                let cancel = CancellationToken::new();
                // Reuse the exact same provider residency probe as runtime so dry-run
                // and execution agree on effective pressure and max_analysis_units.
                let dry_provider = build_ollama_provider(&eff).ok();
                let assessment = monitor
                    .assess_environment(dry_provider.as_ref(), &cancel)
                    .await;
                let now = SystemTime::now();
                let prelim = commit::policy::evaluate_preliminary_policy_for_model(
                    &eff.policy_inputs,
                    &assessment,
                    eff.preferred_model.as_deref(),
                    now,
                );
                let env_tokens = commit::generation::estimate_prompt_envelope_tokens(
                    &eff.convention_rules,
                    &eff.generation_options,
                    snap.manifest.entries.len().min(32),
                );
                let est_prompt_tokens = commit::context::compile_context_with_default_estimator(
                    &snap,
                    &parsed,
                    &analysis,
                    &prelim
                        .to_preliminary_budget()
                        .with_prompt_envelope(env_tokens),
                )
                .map(|pkg| pkg.cost.estimated_input_tokens.saturating_add(env_tokens))
                .unwrap_or_else(|_| (parsed.raw_byte_len / 4).max(1).saturating_add(env_tokens));
                let plan = commit::hierarchical::build_dry_run_plan(
                    &unit_plan,
                    &limits,
                    prelim.pressure_level,
                    prelim.max_estimated_input_tokens,
                    est_prompt_tokens,
                );
                let out = match format.into() {
                    OutputFormat::Json => serde_json::to_string_pretty(&plan).unwrap_or_default(),
                    OutputFormat::Text => format!(
                        "Strategy: {:?}\nStaged files: {}\nAnalysis units: {} (max={})\nEstimated requests: {}\nEstimated prompt tokens: {} (approx, not provider-reported)\nMax input tokens: {}\nOperation input budget cap: {}\nOutput budget cap: {}\nPressure: {:?}\nWarnings: {}\nOmissions: {}\n",
                        plan.strategy,
                        plan.staged_file_count,
                        plan.analysis_unit_count,
                        plan.max_analysis_units,
                        plan.estimated_request_count,
                        plan.estimated_prompt_tokens,
                        plan.max_input_tokens,
                        plan.estimated_total_input_budget,
                        plan.estimated_total_output_budget,
                        plan.pressure_level,
                        plan.warnings.len(),
                        plan.known_omissions.len()
                    ),
                };
                return CliOutcome {
                    exit_code: AppExitCode::Success,
                    stdout: out,
                    stderr: String::new(),
                };
            }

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

            if matches!(strategy, StrategyArg::Hierarchical) {
                let Some(model_id) = eff.preferred_model.clone() else {
                    return CliOutcome {
                        exit_code: AppExitCode::SelectionRequired,
                        stdout: String::new(),
                        stderr: "Error: hierarchical strategy requires an explicit --model or preferred_model\n".to_string(),
                    };
                };
                let cp_store = commit::config::default_checkpoint_dir()
                    .map(commit::supervisor::CheckpointStore::new);
                let svc = commit::hierarchical::HierarchicalAnalysisService::new(
                    SubprocessGitBackend,
                    provider,
                    commit::environment::ResourceMonitor::new(LocalSystemProbe),
                    cp_store,
                );
                let h_req = commit::hierarchical::HierarchicalAnalysisRequest {
                    operation_id: op_id,
                    model_id,
                    convention_rules: eff.convention_rules.clone(),
                    options: eff.generation_options.clone(),
                    limits: commit::hierarchical::HierarchicalBudgetLimits::for_profile(
                        eff.profile,
                    ),
                    policy_inputs: eff.policy_inputs.clone(),
                };
                let res = svc.execute(&path, &h_req, &controls, now).await;
                let exit = if res.final_state == commit::supervisor::OperationState::Completed
                    && !res.incomplete_coverage
                {
                    AppExitCode::Success
                } else if res.final_state == commit::supervisor::OperationState::Cancelled {
                    AppExitCode::Cancelled
                } else if res.final_state == commit::supervisor::OperationState::Invalidated {
                    AppExitCode::Invalidated
                } else {
                    AppExitCode::GenerationFailed
                };
                let stdout = match format.into() {
                    OutputFormat::Json => serde_json::to_string_pretty(&res).unwrap_or_default(),
                    OutputFormat::Text => {
                        if let Some(generation) = &res.final_generation
                            && let Some(cand) = generation.candidates.first()
                        {
                            format!(
                                "{}\n\nUnits: {}/{}  Requests: {}  Tokens: in={} out={}  Incomplete: {}\n",
                                cand.message.format_plain(),
                                res.coverage_report.summarized_units,
                                res.coverage_report.total_units,
                                res.requests_executed,
                                res.total_input_tokens,
                                res.total_output_tokens,
                                res.incomplete_coverage
                            )
                        } else {
                            String::new()
                        }
                    }
                };
                let stderr = res
                    .failure_message
                    .map(|m| format!("Error: {m}\n"))
                    .unwrap_or_default();
                return CliOutcome {
                    exit_code: exit,
                    stdout,
                    stderr,
                };
            }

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
        Commands::Git { action } => run_git_command(action),
    }
}

fn run_git_command(action: GitCommands) -> CliOutcome {
    use commit::git_workflow::{
        ApprovalSource, CommitRequest, GitOperationApproval, GitWorkflowService, MergeRequest,
        PushRequest, build_preview, inspect_repo_status, list_local_branches, plan_commit,
        plan_merge, plan_push,
    };
    use std::io::IsTerminal;

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let svc = GitWorkflowService;

    let read_message =
        |msg: Option<String>, msg_file: Option<PathBuf>| -> Result<String, CliOutcome> {
            match (msg, msg_file) {
                (Some(m), None) => Ok(m),
                (None, Some(p)) => std::fs::read_to_string(&p).map_err(|e| CliOutcome {
                    exit_code: AppExitCode::UsageOrConfigError,
                    stdout: String::new(),
                    stderr: format!(
                        "Error: failed to read message file '{}': {e}\n",
                        p.display()
                    ),
                }),
                _ => Err(CliOutcome {
                    exit_code: AppExitCode::UsageOrConfigError,
                    stdout: String::new(),
                    stderr: "Error: explicit --message or --message-file is required\n".to_string(),
                }),
            }
        };

    let obtain_approval = |plan: &commit::git_workflow::GitOperationPlan,
                           yes: bool,
                           prompt_label: &str|
     -> Result<GitOperationApproval, CliOutcome> {
        let preview = build_preview(plan);
        if yes {
            return Ok(GitOperationApproval::for_plan(
                plan,
                ApprovalSource::ExplicitYesFlag,
                now_ms,
            ));
        }
        if !std::io::stdin().is_terminal() {
            return Err(CliOutcome {
                exit_code: AppExitCode::UsageOrConfigError,
                stdout: String::new(),
                stderr: format!(
                    "Error: explicit human approval is required for '{prompt_label}' in non-interactive mode; re-run with --yes or --dry-run\n"
                ),
            });
        }
        eprintln!("PREVIEW: {}", preview.summary);
        for d in &preview.details {
            eprintln!("  {d}");
        }
        for w in &preview.warnings {
            eprintln!("  warning: {w}");
        }
        eprint!("Approve '{prompt_label}'? [y/N]: ");
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        let ans = line.trim().to_ascii_lowercase();
        if ans == "y" || ans == "yes" {
            Ok(GitOperationApproval::for_plan(
                plan,
                ApprovalSource::InteractiveCli,
                now_ms,
            ))
        } else {
            Err(CliOutcome {
                exit_code: AppExitCode::Cancelled,
                stdout: String::new(),
                stderr: "Operation cancelled before execution.\n".to_string(),
            })
        }
    };

    match action {
        GitCommands::Status { path, format } => match inspect_repo_status(&path) {
            Ok(report) => {
                let stdout = match format.into() {
                    OutputFormat::Json => serde_json::to_string_pretty(&report).unwrap_or_default(),
                    OutputFormat::Text => {
                        let mut out = format!(
                            "Branch: {}\nHEAD: {}\nChanges: staged={} unstaged={} untracked={} unmerged={}\n",
                            report.branch,
                            report.head_oid.as_deref().unwrap_or("unborn"),
                            report.staged_count,
                            report.unstaged_count,
                            report.untracked_count,
                            report.unmerged_count
                        );
                        if let Some(up) = &report.upstream {
                            out.push_str(&format!(
                                "Upstream: {up} (ahead={} behind={})\n",
                                report.ahead.unwrap_or(0),
                                report.behind.unwrap_or(0)
                            ));
                        }
                        if let Some(op) = report.unfinished_operation {
                            out.push_str(&format!("Unfinished operation: {}\n", op.as_label()));
                        }
                        out
                    }
                };
                CliOutcome {
                    exit_code: AppExitCode::Success,
                    stdout,
                    stderr: String::new(),
                }
            }
            Err(err) => git_err_outcome(err),
        },
        GitCommands::Branches { path, format } => match list_local_branches(&path) {
            Ok(branches) => {
                let stdout = match format.into() {
                    OutputFormat::Json => {
                        serde_json::to_string_pretty(&branches).unwrap_or_default()
                    }
                    OutputFormat::Text => branches
                        .iter()
                        .map(|b| {
                            let mark = if b.is_current { "*" } else { " " };
                            let up = b.upstream.as_deref().unwrap_or("-");
                            format!(
                                "{mark} {}  {}  upstream={up}",
                                b.name,
                                &b.head_oid[..b.head_oid.len().min(8)]
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                CliOutcome {
                    exit_code: AppExitCode::Success,
                    stdout,
                    stderr: String::new(),
                }
            }
            Err(err) => git_err_outcome(err),
        },
        GitCommands::Commit {
            path,
            message,
            message_file,
            dry_run,
            yes,
            format,
        } => {
            let msg = match read_message(message, message_file) {
                Ok(m) => m,
                Err(o) => return o,
            };
            let plan = match plan_commit(
                &path,
                CommitRequest {
                    message: msg,
                    validate_conventional: true,
                },
            ) {
                Ok(p) => p,
                Err(err) => return git_err_outcome(err),
            };
            if dry_run {
                return preview_outcome(&build_preview(&plan), format.into());
            }
            let approval = match obtain_approval(&plan, yes, "git commit") {
                Ok(a) => a,
                Err(o) => return o,
            };
            match svc.execute_commit(&plan, &approval) {
                Ok(res) => result_outcome(&res, format.into()),
                Err(err) => git_err_outcome(err),
            }
        }
        GitCommands::Push {
            path,
            remote,
            branch,
            dry_run,
            yes,
            format,
        } => {
            let plan = match plan_push(
                &path,
                PushRequest {
                    remote,
                    destination_branch: branch,
                },
            ) {
                Ok(p) => p,
                Err(err) => return git_err_outcome(err),
            };
            if dry_run {
                return preview_outcome(&build_preview(&plan), format.into());
            }
            let approval = match obtain_approval(&plan, yes, "git push") {
                Ok(a) => a,
                Err(o) => return o,
            };
            match svc.execute_push(&plan, &approval) {
                Ok(res) => result_outcome(&res, format.into()),
                Err(err) => git_err_outcome(err),
            }
        }
        GitCommands::CommitPush {
            path,
            message,
            message_file,
            remote,
            branch,
            dry_run,
            yes,
            format,
        } => {
            let msg = match read_message(message, message_file) {
                Ok(m) => m,
                Err(o) => return o,
            };
            let c_plan = match plan_commit(
                &path,
                CommitRequest {
                    message: msg,
                    validate_conventional: true,
                },
            ) {
                Ok(p) => p,
                Err(err) => return git_err_outcome(err),
            };
            if dry_run {
                return preview_outcome(&build_preview(&c_plan), format.into());
            }
            // Step 1: separate commit approval.
            let c_approval = match obtain_approval(&c_plan, yes, "git commit (step 1 of 2)") {
                Ok(a) => a,
                Err(o) => return o,
            };
            let c_res = match svc.execute_commit(&c_plan, &c_approval) {
                Ok(r) => r,
                Err(err) => return git_err_outcome(err),
            };
            // Step 2: inspect push target and obtain SEPARATE push approval.
            let p_plan = match plan_push(
                &path,
                PushRequest {
                    remote,
                    destination_branch: branch,
                },
            ) {
                Ok(p) => p,
                Err(err) => {
                    return CliOutcome {
                        exit_code: AppExitCode::GenerationFailed,
                        stdout: match format.into() {
                            OutputFormat::Json => {
                                serde_json::to_string_pretty(&serde_json::json!({
                                    "commit": c_res,
                                    "push_error": err.to_string(),
                                    "local_commit_preserved": true
                                }))
                                .unwrap_or_default()
                            }
                            OutputFormat::Text => format!(
                                "Local commit succeeded ({}) and was preserved.\nPush planning failed: {err}\n",
                                c_res.commit_oid.as_deref().unwrap_or("?")
                            ),
                        },
                        stderr: format!("Error: push planning failed after local commit: {err}\n"),
                    };
                }
            };
            let p_approval = match obtain_approval(&p_plan, yes, "git push (step 2 of 2)") {
                Ok(a) => a,
                Err(mut o) => {
                    o.stderr.push_str(&format!(
                        "Note: local commit {} was created and preserved.\n",
                        c_res.commit_oid.as_deref().unwrap_or("?")
                    ));
                    if OutputFormat::from(format) == OutputFormat::Json {
                        o.stdout = serde_json::to_string_pretty(&serde_json::json!({
                            "commit": c_res,
                            "push_cancelled": true,
                            "local_commit_preserved": true
                        }))
                        .unwrap_or_default();
                    }
                    return o;
                }
            };
            match svc.execute_push(&p_plan, &p_approval) {
                Ok(p_res) => CliOutcome {
                    exit_code: AppExitCode::Success,
                    stdout: match format.into() {
                        OutputFormat::Json => serde_json::to_string_pretty(&serde_json::json!({
                            "commit": c_res,
                            "push": p_res
                        }))
                        .unwrap_or_default(),
                        OutputFormat::Text => format!("{}\n{}\n", c_res.message, p_res.message),
                    },
                    stderr: String::new(),
                },
                Err(err) => CliOutcome {
                    exit_code: AppExitCode::GenerationFailed,
                    stdout: match format.into() {
                        OutputFormat::Json => serde_json::to_string_pretty(&serde_json::json!({
                            "commit": c_res,
                            "push_error": err.to_string(),
                            "local_commit_preserved": true
                        }))
                        .unwrap_or_default(),
                        OutputFormat::Text => format!(
                            "Local commit succeeded ({}) and was preserved.\nPush failed: {err}\n",
                            c_res.commit_oid.as_deref().unwrap_or("?")
                        ),
                    },
                    stderr: format!("Error: push failed after local commit: {err}\n"),
                },
            }
        }
        GitCommands::Merge {
            source_branch,
            path,
            dry_run,
            yes,
            format,
        } => {
            let plan = match plan_merge(&path, MergeRequest { source_branch }) {
                Ok(p) => p,
                Err(err) => return git_err_outcome(err),
            };
            if dry_run {
                return preview_outcome(&build_preview(&plan), format.into());
            }
            let approval = match obtain_approval(&plan, yes, "git merge") {
                Ok(a) => a,
                Err(o) => return o,
            };
            match svc.execute_merge(&plan, &approval) {
                Ok(res) => result_outcome(&res, format.into()),
                Err(err) => git_err_outcome(err),
            }
        }
    }
}

fn preview_outcome(
    preview: &commit::git_workflow::GitOperationPreview,
    format: OutputFormat,
) -> CliOutcome {
    let stdout = match format {
        OutputFormat::Json => serde_json::to_string_pretty(preview).unwrap_or_default(),
        OutputFormat::Text => {
            let mut out = format!("[dry-run] {}\n", preview.summary);
            for d in &preview.details {
                out.push_str(&format!("  {d}\n"));
            }
            for w in &preview.warnings {
                out.push_str(&format!("  warning: {w}\n"));
            }
            out
        }
    };
    CliOutcome {
        exit_code: AppExitCode::Success,
        stdout,
        stderr: String::new(),
    }
}

fn result_outcome(
    res: &commit::git_workflow::GitOperationResult,
    format: OutputFormat,
) -> CliOutcome {
    let stdout = match format {
        OutputFormat::Json => serde_json::to_string_pretty(res).unwrap_or_default(),
        OutputFormat::Text => {
            let mut out = format!("{}\n", res.message);
            for w in &res.warnings {
                out.push_str(&format!("  warning: {w}\n"));
            }
            if let Some(h) = &res.recovery_hint {
                out.push_str(&format!("  hint: {h}\n"));
            }
            out
        }
    };
    CliOutcome {
        exit_code: AppExitCode::Success,
        stdout,
        stderr: String::new(),
    }
}

fn git_err_outcome(err: commit::git_workflow::GitOperationError) -> CliOutcome {
    use commit::git_workflow::GitOperationError;
    let code = match err {
        GitOperationError::Cancelled => AppExitCode::Cancelled,
        GitOperationError::SnapshotChanged(_)
        | GitOperationError::StaleApproval
        | GitOperationError::UnmergedIndex => AppExitCode::Invalidated,
        GitOperationError::ApprovalRequired(_)
        | GitOperationError::MissingCommitMessage
        | GitOperationError::EmptyCommitMessage
        | GitOperationError::InvalidBranch(_)
        | GitOperationError::MissingRemote(_)
        | GitOperationError::AmbiguousUpstream(_) => AppExitCode::UsageOrConfigError,
        _ => AppExitCode::GenerationFailed,
    };
    CliOutcome {
        exit_code: code,
        stdout: String::new(),
        stderr: format!("Error: {err}\n"),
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
