//! Thin CLI binary entry point for Commit.
//!
//! Parses arguments via [`cli::args`], initializes the async runtime, dispatches
//! commands to library modules (`commit::app`, `commit::generation`, `commit::hierarchical`,
//! `commit::tui`), and delegates Git-workflow subcommands to [`cli::git_cmd`].

mod cli;

use clap::Parser;
use cli::args::{Cli, Commands, ConfigCommands, FormatArg, StrategyArg};
use cli::git_cmd::run_git_command;
use commit::app::{
    AppExitCode, CliOutcome, OutputFormat, run_config_show, run_doctor, run_generate, run_models,
    run_snapshot,
};
use commit::config::{
    CliOverrides, EffectiveConfig, GlobalConfig, default_global_config_path, load_global_config,
    load_repo_config, resolve_effective_config, save_global_config,
};
use commit::environment::LocalSystemProbe;
use commit::git::SubprocessGitBackend;
use commit::policy::HardSafetyLimits;
use commit::provider::{OllamaConfig, OllamaProvider};
use commit::supervisor::ExecutionControls;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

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
            ConfigCommands::Set { key, value } => {
                let Some(cfg_path) = default_global_config_path() else {
                    return CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: "Error: could not determine platform config directory\n"
                            .to_string(),
                    };
                };
                let mut cfg = match commit::config::load_global_config(&cfg_path) {
                    Ok(Some(c)) => c,
                    Ok(None) => GlobalConfig::default(),
                    Err(err) => {
                        return CliOutcome {
                            exit_code: AppExitCode::UsageOrConfigError,
                            stdout: String::new(),
                            stderr: format!(
                                "Error: could not load existing config before updating: {err}\n"
                            ),
                        };
                    }
                };
                match commit::config::set_global_config_value(&mut cfg, &key, &value) {
                    Ok(summary) => match save_global_config(&cfg_path, &cfg, true) {
                        Ok(()) => CliOutcome {
                            exit_code: AppExitCode::Success,
                            stdout: format!("Saved {summary} to {}\n", cfg_path.display()),
                            stderr: String::new(),
                        },
                        Err(err) => CliOutcome {
                            exit_code: AppExitCode::UsageOrConfigError,
                            stdout: String::new(),
                            stderr: format!("Error: failed to save config: {err}\n"),
                        },
                    },
                    Err(err) => CliOutcome {
                        exit_code: AppExitCode::UsageOrConfigError,
                        stdout: String::new(),
                        stderr: format!("Error: {err}\n"),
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
            workload,
            approve_extended_workload,
            max_workload_input_tokens,
            max_workload_output_tokens,
            max_workload_duration_secs,
            max_workload_units,
            max_workload_batches,
            count,
            context,
            convention,
            style,
            strategy,
            dry_run_plan,
            resume,
            format,
        } => {
            let has_custom_flags = max_workload_input_tokens.is_some()
                || max_workload_output_tokens.is_some()
                || max_workload_duration_secs.is_some()
                || max_workload_units.is_some()
                || max_workload_batches.is_some();
            let custom_workload = if has_custom_flags {
                Some(commit::policy::CustomWorkloadLimits {
                    max_input_tokens: max_workload_input_tokens,
                    max_output_tokens: max_workload_output_tokens,
                    max_duration_seconds: max_workload_duration_secs,
                    max_analysis_units: max_workload_units,
                    max_batches: max_workload_batches,
                    max_requests: None,
                })
            } else {
                None
            };
            let overrides = CliOverrides {
                model,
                profile: profile.map(Into::into),
                candidate_count: count,
                message_style: style.map(Into::into),
                developer_context: context,
                convention: convention.map(Into::into),
                workload_mode: workload.map(Into::into),
                custom_workload,
                approve_extended_workload,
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
                let cancel = CancellationToken::new();
                // Reuse the exact same planner helper used by `--strategy auto` and `commit tui`
                // so dry-run plans and runtime strategy selection never diverge.
                let dry_provider = build_ollama_provider(&eff).ok();
                let plan = match commit::app::plan_generation_strategy(
                    &SubprocessGitBackend,
                    dry_provider.as_ref(),
                    LocalSystemProbe,
                    &path,
                    &eff,
                    &cancel,
                    SystemTime::now(),
                )
                .await
                {
                    Ok(p) => p,
                    Err(msg) => {
                        return CliOutcome {
                            exit_code: AppExitCode::NotAGitRepoOrNoChanges,
                            stdout: String::new(),
                            stderr: format!("Error: {msg}\n"),
                        };
                    }
                };
                let out = match format.into() {
                    OutputFormat::Json => serde_json::to_string_pretty(&plan).unwrap_or_default(),
                    OutputFormat::Text => {
                        let mut txt = format!(
                            "Strategy: {:?}\nWorkload mode: {:?} (requires_approval={})\nStaged files: {}\nAnalysis units: {} (max={})\nEstimated requests: {}\nEstimated prompt tokens: {} (approx, not provider-reported)\nMax input tokens: {}\nOperation input budget cap: {}\nOutput budget cap: {}\nPressure: {:?}\nWarnings: {}\nOmissions: {}\n",
                            plan.strategy,
                            plan.workload_mode,
                            plan.requires_workload_approval,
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
                        );
                        if let Some(prev) = &plan.approval_preview {
                            txt.push_str(&format!(
                                "Approval preview ({:?} + {:?}): units={} partitions={} batches={} est_in={} est_out={} limits=(in<={}, out<={}, dur<={}s, units<={}, batches<={})\nTo approve explicitly: re-run with `--workload {} --approve-extended-workload`\n",
                                prev.generation_profile,
                                prev.requested_mode,
                                prev.analysis_unit_count,
                                prev.planned_partitions,
                                prev.batch_count,
                                prev.estimated_total_input_tokens,
                                prev.estimated_total_output_tokens,
                                prev.envelope.max_input_tokens,
                                prev.envelope.max_output_tokens,
                                prev.envelope.max_duration_secs,
                                prev.envelope.max_analysis_units,
                                prev.envelope.max_batches,
                                prev.requested_mode.as_str(),
                            ));
                        }
                        txt
                    }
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
            let is_resuming = resume.is_some();
            let op_id = resume.unwrap_or_else(|| {
                format!(
                    "op-{}",
                    now.duration_since(UNIX_EPOCH)
                        .unwrap_or(Duration::ZERO)
                        .as_millis()
                )
            });

            let use_hierarchical = if is_resuming {
                true
            } else {
                match strategy {
                    StrategyArg::Hierarchical => true,
                    StrategyArg::Single => false,
                    StrategyArg::Auto => {
                        // Only auto-switch to hierarchical when a single model is pinned/available
                        // and the shared planner recommends HierarchicalSequential.
                        if eff.preferred_model.is_some() {
                            match commit::app::plan_generation_strategy(
                                &SubprocessGitBackend,
                                Some(&provider),
                                LocalSystemProbe,
                                &path,
                                &eff,
                                &controls.operation_token(),
                                now,
                            )
                            .await
                            {
                                Ok(p) => p.strategy
                                    == commit::hierarchical::ProcessingStrategy::HierarchicalSequential,
                                Err(msg) => {
                                    return CliOutcome {
                                        exit_code: AppExitCode::GenerationFailed,
                                        stdout: String::new(),
                                        stderr: format!("Error: generation planning failed: {msg}\n"),
                                    };
                                }
                            }
                        } else {
                            false
                        }
                    }
                }
            };

            if use_hierarchical {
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
                let h_limits =
                    commit::hierarchical::HierarchicalBudgetLimits::for_profile_and_workload(
                        eff.profile,
                        &eff.workload,
                    );
                let approval = if eff.approve_extended_workload
                    && eff.workload.mode.requires_explicit_approval()
                {
                    match commit::git::GitBackend::capture_snapshot(&SubprocessGitBackend, &path) {
                        Ok(snap) => {
                            let env = eff
                                .workload
                                .to_envelope(&model_id, snap.fingerprint.as_str());
                            let ts = commit::supervisor::system_time_to_epoch_ms(now);
                            Some(commit::policy::WorkloadApproval::new(
                                format!("cli-appr-{ts}"),
                                ts,
                                "cli:--approve-extended-workload",
                                env,
                            ))
                        }
                        Err(e) => {
                            return CliOutcome {
                                exit_code: AppExitCode::NotAGitRepoOrNoChanges,
                                stdout: String::new(),
                                stderr: format!(
                                    "Error: failed to snapshot repository for approval binding: {e}\n"
                                ),
                            };
                        }
                    }
                } else {
                    None
                };
                let h_req = commit::hierarchical::HierarchicalAnalysisRequest {
                    operation_id: op_id,
                    model_id,
                    convention_rules: eff.convention_rules.clone(),
                    options: eff.generation_options.clone(),
                    limits: h_limits,
                    policy_inputs: eff.policy_inputs.clone(),
                };
                let res = if is_resuming {
                    svc.execute_resume_with_approval(
                        &path,
                        &h_req,
                        approval.as_ref(),
                        &controls,
                        now,
                    )
                    .await
                } else {
                    svc.execute_with_approval(&path, &h_req, approval.as_ref(), &controls, now)
                        .await
                };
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
                                "{}\n\nUnits: {}/{}  Batches: {}/{}  Partitions: {}/{}  Requests: {}  Tokens: in={} out={}  Incomplete: {}\n",
                                cand.message.format_plain(),
                                res.coverage_report.summarized_units,
                                res.coverage_report.total_units,
                                res.coverage_report.completed_batches,
                                res.coverage_report.batch_count,
                                res.coverage_report.analyzed_partitions,
                                res.coverage_report.planned_partitions,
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
                let mut stderr = res
                    .failure_message
                    .as_ref()
                    .map(|m| format!("Error: {m}\n"))
                    .unwrap_or_default();
                if matches!(format.into(), OutputFormat::Text)
                    && res.final_state != commit::supervisor::OperationState::Completed
                {
                    let c = &res.coverage_report;
                    stderr.push_str(&format!(
                        "Operation: {}  State: {:?}  Pressure: {:?}  Interruption: {:?}\n",
                        res.operation_id,
                        res.final_state,
                        res.current_pressure_level,
                        res.interruption_classification,
                    ));
                    stderr.push_str(&format!(
                        "Units: {}/{} done ({} failed, {} interrupted, {} pending)  Reused: {}  New: {}\n",
                        c.summarized_units,
                        c.total_units,
                        c.failed_units,
                        c.interrupted_units,
                        c.pending_units,
                        res.reused_units_from_checkpoint,
                        res.newly_executed_units,
                    ));
                    stderr.push_str(&format!(
                        "Batches: {}/{} done ({} partial, {} paused, {} failed, {} pending)  Partitions: {}/{} analyzed ({} failed)  Synthesis pending: {}\n",
                        c.completed_batches,
                        c.batch_count,
                        c.partially_completed_batches,
                        c.paused_batches,
                        c.failed_batches,
                        c.pending_batches,
                        c.analyzed_partitions,
                        c.planned_partitions,
                        c.failed_partitions,
                        c.pending_synthesis,
                    ));
                    stderr.push_str(&format!(
                        "Tokens: in={} (rem={:?})  out={} (rem={:?})  Checkpoint retained: {}\n",
                        res.total_input_tokens,
                        res.remaining_input_token_budget,
                        res.total_output_tokens,
                        res.remaining_output_token_budget,
                        res.checkpoint_retained,
                    ));
                    stderr.push_str(&format!(
                        "Coverage: hunks full={} partial={} omitted={}  changed_lines={}/{} omitted={} gaps={} dups={}\n",
                        c.fully_represented_hunks,
                        c.partially_represented_hunks,
                        c.omitted_hunks,
                        c.represented_changed_lines,
                        c.total_changed_lines,
                        c.omitted_changed_lines,
                        c.changed_line_gap_count,
                        c.duplicate_changed_line_assignments,
                    ));
                    if res.checkpoint_retained {
                        stderr.push_str(&format!(
                            "Resume hint: commit generate --resume {} --model {} --profile {} --workload {} (pass matching --max-workload-* flags for custom mode).\n",
                            res.operation_id,
                            h_req.model_id,
                            format!("{:?}", h_req.limits.profile).to_ascii_lowercase(),
                            h_req.limits.workload_mode.as_str(),
                        ));
                    }
                }
                if matches!(format.into(), OutputFormat::Text)
                    && res.final_state == commit::supervisor::OperationState::Completed
                    && res.incomplete_coverage
                {
                    let c = &res.coverage_report;
                    stderr.push_str(&format!(
                        "Warning: incomplete evidence coverage (omitted_hunks={}, omitted_changed_lines={}, gaps={}, dups={}) — Git commit approval is blocked.\n",
                        c.omitted_hunks,
                        c.omitted_changed_lines,
                        c.changed_line_gap_count,
                        c.duplicate_changed_line_assignments,
                    ));
                }
                if matches!(format.into(), OutputFormat::Text)
                    && let Some(generation) = &res.final_generation
                    && let Some(cand) = generation.candidates.first()
                {
                    stderr.push_str(&format!(
                        "[{}] model={} provenance={:?} quality_approved={} validation={:?} review_state={} convention_compliant={} verified_refs={} review_required={}\n",
                        cand.candidate_id,
                        cand.provider_model_id,
                        cand.provenance,
                        cand.quality_approved,
                        cand.validation.status,
                        cand.validation.quality_gate_status(),
                        cand.validation.convention_compliant,
                        cand.validation.verified_evidence_count,
                        cand.review_required
                    ));
                    if !cand.quality_approved
                        && cand.provenance != commit::generation::CandidateProvenance::UserEdited
                    {
                        stderr.push_str(
                            "  note: generated candidate did not satisfy all quality-gate checks; review, revise, or edit before committing.\n",
                        );
                    }
                    for issue in &cand.validation.issues {
                        stderr.push_str(&format!("  error [{}]: {}\n", issue.code, issue.message));
                    }
                    for warn in &cand.validation.warnings {
                        stderr.push_str(&format!("  warning [{}]: {}\n", warn.code, warn.message));
                    }
                }
                if let Some(rec) = &res.profile_recovery {
                    if !rec.profile_matrix.is_empty() {
                        stderr.push_str(
                            "Profile compatibility (effective limits under current pressure):\n",
                        );
                        stderr.push_str("  Profile    Effective In   Est. In   Units   Result\n");
                        for row in &rec.profile_matrix {
                            stderr.push_str(&format!(
                                "  {:<9}  {:>12}  {:>8}  {:>5}   {}\n",
                                format!("{:?}", row.profile),
                                row.effective_input_budget,
                                row.estimated_input_tokens,
                                row.required_units,
                                row.verdict
                            ));
                        }
                    }
                    if let Some(prev) = &rec.extended_approval_preview {
                        stderr.push_str(&format!(
                            "Extended approval available ({:?} + {:?}): est_in={} est_out={} limits=(in<={}, out<={}, dur<={}s, units<={}, batches<={}).\n",
                            prev.generation_profile,
                            prev.requested_mode,
                            prev.estimated_total_input_tokens,
                            prev.estimated_total_output_tokens,
                            prev.envelope.max_input_tokens,
                            prev.envelope.max_output_tokens,
                            prev.envelope.max_duration_secs,
                            prev.envelope.max_analysis_units,
                            prev.envelope.max_batches,
                        ));
                        stderr.push_str(&format!(
                            "Hint: explicitly approve with `--profile {} --workload {} --approve-extended-workload`.\n",
                            format!("{:?}", prev.generation_profile).to_ascii_lowercase(),
                            prev.requested_mode.as_str(),
                        ));
                    } else if let Some(alt) = rec.alternatives.first() {
                        let flag = format!("{:?}", alt.profile).to_ascii_lowercase();
                        stderr.push_str(&format!(
                            "Hint: re-run with `--profile {flag}` (max {} units, ~{} provider requests) or `--strategy single`.\n",
                            alt.max_analysis_units, alt.estimated_request_count
                        ));
                    } else {
                        stderr.push_str(
                            "Hint: no configured profile fits this workload under current resource limits; try `--strategy single` or stage fewer files.\n",
                        );
                    }
                } else if let Some(prev) = &res.workload_approval_preview {
                    stderr.push_str(&format!(
                        "Approval required ({:?} + {:?}): est_in={} est_out={} limits=(in<={}, out<={}, dur<={}s, units<={}, batches<={}).\n",
                        prev.generation_profile,
                        prev.requested_mode,
                        prev.estimated_total_input_tokens,
                        prev.estimated_total_output_tokens,
                        prev.envelope.max_input_tokens,
                        prev.envelope.max_output_tokens,
                        prev.envelope.max_duration_secs,
                        prev.envelope.max_analysis_units,
                        prev.envelope.max_batches,
                    ));
                    stderr.push_str(&format!(
                        "Hint: re-run with `--profile {} --workload {} --approve-extended-workload` to approve this exact finite envelope.\n",
                        format!("{:?}", prev.generation_profile).to_ascii_lowercase(),
                        prev.requested_mode.as_str(),
                    ));
                }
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

fn load_effective_for_path(
    target_path: &Path,
    overrides: &CliOverrides,
) -> Result<EffectiveConfig, String> {
    let global_path = default_global_config_path();
    let global_cfg = match &global_path {
        Some(p) => load_global_config(p).map_err(|e| e.to_string())?,
        None => None,
    };

    // Resolve repo root cheaply via `rev-parse` instead of capturing the full staged diff.
    let repo_cfg = match commit::git::runner::run_git_checked(
        &["rev-parse", "--show-toplevel"],
        target_path,
    ) {
        Ok(bytes) => {
            let root_str = String::from_utf8_lossy(&bytes).trim().to_string();
            if root_str.is_empty() {
                None
            } else {
                load_repo_config(Path::new(&root_str)).map_err(|e| e.to_string())?
            }
        }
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
