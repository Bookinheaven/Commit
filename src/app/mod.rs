//! Headless application workflow composition separated cleanly from Clap CLI parsing.
//!
//! Connects M4.1–M5.5 subsystems into deterministic commands with predictable
//! exit codes, clean JSON stdout purity, and zero automatic Git mutation.

use crate::analysis::{Language, detect_language};
use crate::config::{EffectiveConfig, SanitizedConfigView};
use crate::diff::parse_snapshot_diff;
use crate::environment::{ResourceMonitor, SystemProbe, collect_ollama_environment, sanitize_text};
use crate::generation::{
    GenerationRequest, GenerationResult, estimate_prompt_envelope_tokens, generate_candidates,
};
use crate::git::{GitBackend, GitError, HeadState, StagedObjectType};
use crate::provider::AiProvider;
use crate::routing::{RouteDecision, RoutingPreferences, TaskPurpose, TaskRequirements};
use crate::supervisor::{
    ExecutionControls, ExecutionFailureKind, ExecutionSupervisor, OperationState, SupervisorConfig,
};
use serde::Serialize;
use std::path::Path;
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

/// Stable deterministic exit codes for headless CLI usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum AppExitCode {
    Success = 0,
    GenerationFailed = 1,
    UsageOrConfigError = 2,
    NotAGitRepoOrNoChanges = 3,
    ProviderUnavailable = 4,
    SelectionRequired = 5,
    Cancelled = 6,
    Invalidated = 7,
}

impl AppExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Supported CLI output formats.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

/// Rendered CLI outcome separating stdout payload, stderr diagnostics, and exit code.
#[derive(Debug, Clone)]
pub struct CliOutcome {
    pub exit_code: AppExitCode,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Serialize)]
struct SnapshotFileJson {
    status: String,
    path: String,
    old_path: Option<String>,
    object_type: String,
    additions: Option<u64>,
    deletions: Option<u64>,
    structural_parsing_supported: bool,
    language: String,
}

#[derive(Debug, Serialize)]
struct SnapshotJson {
    valid_repository: bool,
    head: String,
    fingerprint: String,
    staged_file_count: usize,
    total_additions: u64,
    total_deletions: u64,
    hunk_count: usize,
    raw_diff_bytes: u64,
    storage_mode: String,
    files: Vec<SnapshotFileJson>,
}

/// Run the `snapshot` diagnostic command without calling any AI provider.
pub fn run_snapshot<G: GitBackend>(git: &G, repo_path: &Path, format: OutputFormat) -> CliOutcome {
    let snapshot = match git.capture_snapshot(repo_path) {
        Ok(s) => s,
        Err(err) => {
            return format_error_outcome(
                format,
                match err {
                    GitError::NotAGitRepository(_) | GitError::UnmergedPaths => {
                        AppExitCode::NotAGitRepoOrNoChanges
                    }
                    _ => AppExitCode::GenerationFailed,
                },
                "snapshot_error",
                &sanitize_text(&err.to_string()),
            );
        }
    };

    let parsed = match parse_snapshot_diff(&snapshot) {
        Ok(p) => p,
        Err(err) => {
            return format_error_outcome(
                format,
                AppExitCode::GenerationFailed,
                "diff_parse_error",
                &sanitize_text(&err.to_string()),
            );
        }
    };

    let storage_mode = if parsed.is_spooled {
        "spooled"
    } else {
        "in-memory"
    };
    let head_str = match &snapshot.head_state {
        HeadState::Normal { oid, branch_ref } => format!("{branch_ref} ({oid})"),
        HeadState::Detached { oid } => format!("detached ({oid})"),
        HeadState::Unborn { branch_ref } => format!("unborn ({branch_ref})"),
    };

    let files: Vec<SnapshotFileJson> = snapshot
        .manifest
        .entries
        .iter()
        .map(|entry| {
            let lang = detect_language(&entry.path);
            let supported =
                entry.object_type == StagedObjectType::RegularFile && lang != Language::Unsupported;
            SnapshotFileJson {
                status: entry.status.as_code().to_string(),
                path: entry.path.display_lossy(),
                old_path: entry.old_path.as_ref().map(|p| p.display_lossy()),
                object_type: format!("{:?}", entry.object_type),
                additions: entry.additions,
                deletions: entry.deletions,
                structural_parsing_supported: supported,
                language: lang.as_str().to_string(),
            }
        })
        .collect();

    if format == OutputFormat::Json {
        let json = SnapshotJson {
            valid_repository: true,
            head: head_str,
            fingerprint: snapshot.fingerprint.to_string(),
            staged_file_count: snapshot.manifest.entries.len(),
            total_additions: snapshot.manifest.total_additions,
            total_deletions: snapshot.manifest.total_deletions,
            hunk_count: parsed.total_hunks,
            raw_diff_bytes: parsed.raw_byte_len,
            storage_mode: storage_mode.to_string(),
            files,
        };
        return CliOutcome {
            exit_code: AppExitCode::Success,
            stdout: serde_json::to_string_pretty(&json).unwrap_or_default(),
            stderr: String::new(),
        };
    }

    let mut out = String::new();
    out.push_str(&format!("HEAD:        {head_str}\n"));
    out.push_str(&format!("Fingerprint: {}\n", snapshot.fingerprint));
    out.push_str(&format!(
        "Staged:      {} file(s) (+{}, -{}), {} hunk(s), {} bytes ({})\n",
        snapshot.manifest.entries.len(),
        snapshot.manifest.total_additions,
        snapshot.manifest.total_deletions,
        parsed.total_hunks,
        parsed.raw_byte_len,
        storage_mode
    ));

    if files.is_empty() {
        out.push_str("\nNo staged changes.\n");
    } else {
        out.push('\n');
        for f in &files {
            let ast_flag = if f.structural_parsing_supported {
                format!("ast:{}", f.language)
            } else {
                "diff-only".to_string()
            };
            let stats = match (f.additions, f.deletions) {
                (Some(a), Some(d)) => format!("+{a}/-{d}"),
                _ => f.object_type.clone(),
            };
            match &f.old_path {
                Some(old) => out.push_str(&format!(
                    "  {}  {} -> {} ({}, {})\n",
                    f.status, old, f.path, stats, ast_flag
                )),
                None => out.push_str(&format!(
                    "  {}  {} ({}, {})\n",
                    f.status, f.path, stats, ast_flag
                )),
            }
        }
    }

    CliOutcome {
        exit_code: AppExitCode::Success,
        stdout: out,
        stderr: String::new(),
    }
}

/// Run the read-only `models` discovery command (never loads, unloads, or downloads models).
pub async fn run_models<P: AiProvider>(
    provider: &P,
    format: OutputFormat,
    cancel: &CancellationToken,
) -> CliOutcome {
    let env = collect_ollama_environment(provider, cancel).await;
    let exit_code = if env.available {
        AppExitCode::Success
    } else {
        AppExitCode::ProviderUnavailable
    };

    if format == OutputFormat::Json {
        return CliOutcome {
            exit_code,
            stdout: serde_json::to_string_pretty(&env).unwrap_or_default(),
            stderr: String::new(),
        };
    }

    let mut out = String::new();
    out.push_str(&format!(
        "Provider:    {} (available: {}, version: {})\n",
        provider.provider_id(),
        env.available,
        env.version.as_deref().unwrap_or("unknown")
    ));
    if !env.available {
        out.push_str(&format!("Status:      {:?}\n", env.status));
        return CliOutcome {
            exit_code,
            stdout: String::new(),
            stderr: out,
        };
    }

    out.push_str(&format!(
        "\nInstalled models ({}):\n",
        env.installed_models.len()
    ));
    if env.installed_models.is_empty() {
        out.push_str("  (none installed; Commit does not download models automatically)\n");
    } else {
        for m in &env.installed_models {
            out.push_str(&format!(
                "  - {} [size={} quant={} arch_ctx={:?} cfg_ctx={:?}]\n",
                m.name,
                m.parameter_size.as_deref().unwrap_or("unknown"),
                m.quantization_level.as_deref().unwrap_or("unknown"),
                m.architecture_context_length,
                m.configured_context_length
            ));
            if let Some(caps) = &m.capabilities {
                out.push_str(&format!(
                    "    capabilities: completion={:?} thinking={:?} tools={:?} vision={:?}\n",
                    caps.supports_completion,
                    caps.supports_thinking,
                    caps.supports_tools,
                    caps.supports_vision
                ));
            }
        }
    }

    out.push_str(&format!("\nLoaded models ({}):\n", env.loaded_models.len()));
    if env.loaded_models.is_empty() {
        out.push_str("  (none currently loaded)\n");
    } else {
        for l in &env.loaded_models {
            out.push_str(&format!(
                "  - {} [runtime_ctx={:?} vram_bytes={:?}]\n",
                l.name, l.runtime_context_length, l.size_vram_bytes
            ));
        }
    }

    CliOutcome {
        exit_code,
        stdout: out,
        stderr: String::new(),
    }
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    app_version: String,
    git_available: bool,
    git_status: String,
    ollama_available: bool,
    ollama_version: Option<String>,
    installed_model_count: usize,
    loaded_model_count: usize,
    telemetry_reliability: String,
    has_reported_gpu: bool,
    gpu_count: usize,
    effective_profile: String,
    config_warnings: Vec<String>,
    hardware_notes: Vec<String>,
}

/// Run the sanitized `doctor` environment diagnostics command.
pub async fn run_doctor<G: GitBackend, P: AiProvider, S: SystemProbe>(
    git: &G,
    repo_path: &Path,
    effective_cfg: &EffectiveConfig,
    provider: &P,
    probe: S,
    format: OutputFormat,
    cancel: &CancellationToken,
) -> CliOutcome {
    let (git_available, git_status) = match git.capture_snapshot(repo_path) {
        Ok(s) => (
            true,
            format!("ok ({} staged file(s))", s.manifest.entries.len()),
        ),
        Err(GitError::NotAGitRepository(_)) => (true, "not a git repository".to_string()),
        Err(GitError::UnmergedPaths) => (true, "unmerged index conflicts".to_string()),
        Err(err) => (false, sanitize_text(&err.to_string())),
    };

    let monitor = ResourceMonitor::new(probe);
    let assessment = monitor.assess_environment(Some(provider), cancel).await;
    let ollama = assessment.ollama.as_ref();

    let report = DoctorReport {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        git_available,
        git_status,
        ollama_available: ollama.is_some_and(|o| o.available),
        ollama_version: ollama.and_then(|o| o.version.clone()),
        installed_model_count: ollama.map(|o| o.installed_models.len()).unwrap_or(0),
        loaded_model_count: ollama.map(|o| o.loaded_models.len()).unwrap_or(0),
        telemetry_reliability: format!("{:?}", assessment.capability.telemetry_reliability),
        has_reported_gpu: assessment.capability.has_reported_gpu,
        gpu_count: assessment.capability.gpu_count,
        effective_profile: format!("{:?}", effective_cfg.profile),
        config_warnings: effective_cfg.warnings.clone(),
        hardware_notes: assessment
            .hardware
            .telemetry_notes
            .iter()
            .map(|n| sanitize_text(n))
            .collect(),
    };

    if format == OutputFormat::Json {
        return CliOutcome {
            exit_code: AppExitCode::Success,
            stdout: serde_json::to_string_pretty(&report).unwrap_or_default(),
            stderr: String::new(),
        };
    }

    let mut out = String::new();
    out.push_str(&format!("Commit version:    {}\n", report.app_version));
    out.push_str(&format!(
        "Git:               {} ({})\n",
        if report.git_available {
            "available"
        } else {
            "unavailable"
        },
        report.git_status
    ));
    out.push_str(&format!(
        "Ollama:            {} (version: {}, installed: {}, loaded: {})\n",
        if report.ollama_available {
            "available"
        } else {
            "unavailable"
        },
        report.ollama_version.as_deref().unwrap_or("unknown"),
        report.installed_model_count,
        report.loaded_model_count
    ));
    out.push_str(&format!(
        "Telemetry:         {} (gpus: {})\n",
        report.telemetry_reliability, report.gpu_count
    ));
    out.push_str(&format!(
        "Effective profile: {}\n",
        report.effective_profile
    ));
    for w in &report.config_warnings {
        out.push_str(&format!("Warning:           {w}\n"));
    }
    for n in &report.hardware_notes {
        out.push_str(&format!("Note:              {n}\n"));
    }

    CliOutcome {
        exit_code: AppExitCode::Success,
        stdout: out,
        stderr: String::new(),
    }
}

/// Format sanitized effective configuration for `commit config show`.
pub fn run_config_show(effective_cfg: &EffectiveConfig, format: OutputFormat) -> CliOutcome {
    let view: SanitizedConfigView = effective_cfg.sanitized_view();
    if format == OutputFormat::Json {
        return CliOutcome {
            exit_code: AppExitCode::Success,
            stdout: serde_json::to_string_pretty(&view).unwrap_or_default(),
            stderr: String::new(),
        };
    }

    let mut out = String::new();
    out.push_str(&format!("schema_version:   {}\n", view.schema_version));
    out.push_str(&format!("profile:          {:?}\n", view.profile));
    out.push_str(&format!(
        "provider:         {} ({})\n",
        view.provider_name, view.provider_endpoint
    ));
    out.push_str(&format!(
        "preferred_model:  {}\n",
        view.preferred_model.as_deref().unwrap_or("(auto/select)")
    ));
    out.push_str(&format!("convention:       {:?}\n", view.convention));
    out.push_str(&format!("candidate_count:  {}\n", view.candidate_count));
    out.push_str(&format!(
        "remote_allowed:   {}\n",
        view.allow_remote_endpoint
    ));
    out.push_str(&format!("secret_scan:      {}\n", view.require_secret_scan));
    if let Some(gp) = &view.global_config_path {
        out.push_str(&format!("global_config:    {gp}\n"));
    }
    if let Some(rp) = &view.repo_config_path {
        out.push_str(&format!("repo_config:      {rp}\n"));
    }
    for w in &view.warnings {
        out.push_str(&format!("warning:          {w}\n"));
    }

    CliOutcome {
        exit_code: AppExitCode::Success,
        stdout: out,
        stderr: String::new(),
    }
}

/// Primary end-to-end headless generation workflow reusing M4.1–M5.5.
#[allow(clippy::too_many_arguments)]
pub async fn run_generate<G, P, S>(
    git: G,
    provider: P,
    probe: S,
    repo_path: &Path,
    effective_cfg: &EffectiveConfig,
    format: OutputFormat,
    controls: &ExecutionControls,
    operation_id: &str,
    now: SystemTime,
) -> CliOutcome
where
    G: GitBackend,
    P: AiProvider,
    S: SystemProbe,
{
    // Pre-check Git repository and staged changes so exit code is precise.
    let snap = match git.capture_snapshot(repo_path) {
        Ok(s) => s,
        Err(err) => {
            return format_error_outcome(
                format,
                match err {
                    GitError::NotAGitRepository(_) | GitError::UnmergedPaths => {
                        AppExitCode::NotAGitRepoOrNoChanges
                    }
                    _ => AppExitCode::GenerationFailed,
                },
                "snapshot_error",
                &sanitize_text(&err.to_string()),
            );
        }
    };
    if snap.manifest.entries.is_empty() {
        return format_error_outcome(
            format,
            AppExitCode::NotAGitRepoOrNoChanges,
            "no_staged_changes",
            "No staged changes found. Stage changes with `git add` before running `commit generate`.",
        );
    }

    let primary_task = TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator);
    let mut sup_cfg = SupervisorConfig::new(primary_task.clone());
    sup_cfg.policy_inputs = effective_cfg.policy_inputs.clone();
    sup_cfg.overall_deadline = effective_cfg.request_timeout;
    sup_cfg.prompt_envelope_tokens = estimate_prompt_envelope_tokens(
        &effective_cfg.convention_rules,
        &effective_cfg.generation_options,
        snap.manifest.entries.len(),
    );
    sup_cfg.routing_preferences = RoutingPreferences {
        pinned_model: effective_cfg.preferred_model.clone(),
        prefer_loaded_tie_breaker: true,
        enable_multi_model: false,
        sequential_stages: Vec::new(),
    };

    let monitor = ResourceMonitor::new(probe);
    let supervisor = ExecutionSupervisor::new(git, provider, monitor, None, sup_cfg);

    // Inspect route decision upfront for precise SelectionRequired / ProviderUnavailable messaging.
    let prepared = match supervisor
        .prepare(operation_id, repo_path, controls, None, now)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            let code = if err.to_string().to_ascii_lowercase().contains("cancel") {
                AppExitCode::Cancelled
            } else {
                AppExitCode::GenerationFailed
            };
            return format_error_outcome(
                format,
                code,
                "prepare_failed",
                &sanitize_text(&err.to_string()),
            );
        }
    };

    match &prepared.route_decision {
        RouteDecision::RequiresSelection { candidates, .. } => {
            let ids: Vec<String> = candidates.iter().map(|c| c.model_id.clone()).collect();
            let msg = format!(
                "Multiple equally eligible models found ({}). Re-run with `--model <name>`.",
                ids.join(", ")
            );
            if format == OutputFormat::Json {
                let payload = serde_json::json!({
                    "status": "selection_required",
                    "message": msg,
                    "candidates": ids,
                });
                return CliOutcome {
                    exit_code: AppExitCode::SelectionRequired,
                    stdout: serde_json::to_string_pretty(&payload).unwrap_or_default(),
                    stderr: String::new(),
                };
            }
            return CliOutcome {
                exit_code: AppExitCode::SelectionRequired,
                stdout: String::new(),
                stderr: format!("Error: {msg}\n"),
            };
        }
        RouteDecision::Unavailable {
            reason,
            explanation,
        } => {
            let alts = if explanation.fallback_alternatives.is_empty() {
                String::new()
            } else {
                format!(
                    " Eligible alternatives: {}.",
                    explanation.fallback_alternatives.join(", ")
                )
            };
            let full = format!("{reason}{alts}");
            return format_error_outcome(
                format,
                AppExitCode::ProviderUnavailable,
                "model_unavailable",
                &full,
            );
        }
        RouteDecision::Selected { .. } => {}
    }

    // Run full generation + validation through supervisor pipeline.
    let gen_req = GenerationRequest {
        operation_id: operation_id.to_string(),
        convention_rules: effective_cfg.convention_rules.clone(),
        options: effective_cfg.generation_options.clone(),
        task_requirements: primary_task,
    };
    let result: GenerationResult =
        generate_candidates(&supervisor, repo_path, &gen_req, controls, None, now).await;

    let exit_code = match result.final_state {
        OperationState::Completed if !result.candidates.is_empty() => AppExitCode::Success,
        OperationState::Cancelled => AppExitCode::Cancelled,
        OperationState::Invalidated => AppExitCode::Invalidated,
        _ => match result.failures.first().map(|f| f.kind) {
            Some(ExecutionFailureKind::Cancelled) => AppExitCode::Cancelled,
            Some(ExecutionFailureKind::Invalidated) => AppExitCode::Invalidated,
            Some(ExecutionFailureKind::ModelUnavailable) => AppExitCode::ProviderUnavailable,
            _ => AppExitCode::GenerationFailed,
        },
    };

    if format == OutputFormat::Json {
        let stdout = match serde_json::to_string_pretty(&result) {
            Ok(s) => s,
            Err(e) => {
                return format_error_outcome(
                    OutputFormat::Json,
                    AppExitCode::GenerationFailed,
                    "json_serialize_error",
                    &e.to_string(),
                );
            }
        };
        let stderr = if !effective_cfg.warnings.is_empty() {
            effective_cfg
                .warnings
                .iter()
                .map(|w| format!("warning: {w}"))
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        } else {
            String::new()
        };
        return CliOutcome {
            exit_code,
            stdout,
            stderr,
        };
    }

    let mut out = String::new();
    let mut err_out = String::new();
    for w in &effective_cfg.warnings {
        err_out.push_str(&format!("Warning: {w}\n"));
    }

    for (i, cand) in result.candidates.iter().enumerate() {
        if result.candidates.len() > 1 {
            out.push_str(&format!(
                "=== Candidate {} ({}) ===\n",
                i + 1,
                cand.candidate_id
            ));
        }
        out.push_str(&cand.message.format_plain());
        out.push('\n');

        err_out.push_str(&format!(
            "[{}] model={} validation={:?} convention_compliant={} verified_refs={} review_required={}\n",
            cand.candidate_id,
            cand.provider_model_id,
            cand.validation.status,
            cand.validation.convention_compliant,
            cand.validation.verified_evidence_count,
            cand.review_required
        ));
        if let Some(dup) = &cand.is_duplicate_of {
            err_out.push_str(&format!("  note: duplicate of {dup}\n"));
        }
        for issue in &cand.validation.issues {
            err_out.push_str(&format!("  error [{}]: {}\n", issue.code, issue.message));
        }
        for warn in &cand.validation.warnings {
            err_out.push_str(&format!("  warning [{}]: {}\n", warn.code, warn.message));
        }
    }

    for fail in &result.failures {
        err_out.push_str(&format!(
            "Error ({:?}): {}\n",
            fail.kind,
            sanitize_text(&fail.message)
        ));
    }

    if result.candidates.is_empty() && err_out.is_empty() {
        err_out.push_str(&format!(
            "Generation ended in state {:?}\n",
            result.final_state
        ));
    }

    CliOutcome {
        exit_code,
        stdout: out,
        stderr: err_out,
    }
}

fn format_error_outcome(
    format: OutputFormat,
    code: AppExitCode,
    kind: &str,
    message: &str,
) -> CliOutcome {
    if format == OutputFormat::Json {
        let payload = serde_json::json!({
            "error": kind,
            "message": message,
        });
        CliOutcome {
            exit_code: code,
            stdout: serde_json::to_string_pretty(&payload).unwrap_or_default(),
            stderr: String::new(),
        }
    } else {
        CliOutcome {
            exit_code: code,
            stdout: String::new(),
            stderr: format!("Error: {message}\n"),
        }
    }
}
