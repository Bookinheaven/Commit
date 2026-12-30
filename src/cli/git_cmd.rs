//! Human-approved Git workflow CLI subcommands and preview/result/error formatting.

use super::args::GitCommands;
use commit::app::{AppExitCode, CliOutcome, OutputFormat};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn run_git_command(action: GitCommands) -> CliOutcome {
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
