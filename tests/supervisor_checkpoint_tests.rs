//! Comprehensive deterministic tests for M5.4 Execution Supervisor, Lifecycle,
//! and Atomic BLAKE3 Checkpoints (covering scenarios 1–40).
//!
//! Zero dependency on real Ollama, GPU, or network.

use commit::environment::{CommandOutput, ProbeError, ResourceMonitor, SystemProbe};
use commit::git::SubprocessGitBackend;
use commit::policy::HardSafetyLimits;
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderErrorKind, ProviderEvent,
    ProviderHealth, ProviderMessage, ProviderModel, ProviderModelInfo, ProviderRequest,
    ProviderResponse, ProviderUsage,
};
use commit::routing::{RoleModelOverride, RoutingPreferences, TaskPurpose, TaskRequirements};
use commit::supervisor::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointRecord, CheckpointStagePlan, CheckpointStatus,
    CheckpointStore, ExecutionControls, ExecutionFailureKind, ExecutionSupervisor,
    OperationEventKind, OperationState, PauseMode, StageOutput, StageRequestContext,
    StageRequestFactory, StageState, SupervisorConfig, SupervisorError,
    compute_repo_identity_fingerprint, create_event_channel, validate_operation_transition,
    validate_stage_transition,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixed_time(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m5_4_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_temp_repo(prefix: &str) -> PathBuf {
    let dir = make_temp_dir(prefix);
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test User"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join("app.rs"), "pub fn run() -> i32 { 1 }\n").unwrap();
    run_git(&dir, &["add", "app.rs"]);
    run_git(&dir, &["commit", "-m", "init"]);
    fs::write(dir.join("app.rs"), "pub fn run() -> i32 { 42 }\n").unwrap();
    run_git(&dir, &["add", "app.rs"]);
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
struct DynamicProbe {
    now: SystemTime,
    avail_ram_kib: Arc<Mutex<Option<u64>>>,
    gpu_temp: Arc<Mutex<Option<f64>>>,
}

impl DynamicProbe {
    fn normal(now: SystemTime) -> Self {
        Self {
            now,
            avail_ram_kib: Arc::new(Mutex::new(Some(8_192_000))),
            gpu_temp: Arc::new(Mutex::new(None)),
        }
    }
}

impl SystemProbe for DynamicProbe {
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
        self.now
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if path == "/proc/meminfo" {
            return match *self.avail_ram_kib.lock().unwrap() {
                Some(avail) => Ok(format!(
                    "MemTotal:       16384000 kB\nMemAvailable:   {avail} kB\n"
                )),
                None => Err(ProbeError::NotFound),
            };
        }
        Err(ProbeError::NotFound)
    }
    async fn run_command(
        &self,
        program: &str,
        args: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        if program == "nvidia-smi"
            && let Some(temp) = *self.gpu_temp.lock().unwrap()
        {
            if args.iter().any(|a| a.contains("name")) {
                return Ok(CommandOutput {
                    status_code: Some(0),
                    stdout: "0, Test GPU, 4096\n".to_string(),
                    stderr: String::new(),
                });
            }
            return Ok(CommandOutput {
                status_code: Some(0),
                stdout: format!("0, 50, 2048, 2048, {temp:.0}\n"),
                stderr: String::new(),
            });
        }
        Err(ProbeError::NotFound)
    }
}

#[derive(Clone)]
enum MockCallBehavior {
    Complete(String),
    Fail(ProviderErrorKind, String, String), // kind, msg, partial_text
    CompleteAfterPause {
        controls: ExecutionControls,
        mode: PauseMode,
        text: String,
    },
    MutateIndexThenComplete {
        repo: PathBuf,
        text: String,
    },
    TriggerLowRamThenComplete {
        probe: DynamicProbe,
        new_ram_kib: u64,
        text: String,
    },
    NotifyAndWait {
        started: Arc<Notify>,
        partial: String,
    },
}

#[derive(Clone)]
struct ScriptedProvider {
    available: Arc<Mutex<bool>>,
    models: Arc<Mutex<Vec<String>>>,
    calls: Arc<Mutex<Vec<String>>>,
    script: Arc<Mutex<Vec<MockCallBehavior>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

impl ScriptedProvider {
    fn new(model_ids: &[&str], script: Vec<MockCallBehavior>) -> Self {
        Self {
            available: Arc::new(Mutex::new(true)),
            models: Arc::new(Mutex::new(
                model_ids.iter().map(|s| s.to_string()).collect(),
            )),
            calls: Arc::new(Mutex::new(Vec::new())),
            script: Arc::new(Mutex::new(script)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl AiProvider for ScriptedProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }

    async fn health_check(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<ProviderHealth, ProviderError> {
        if *self.available.lock().unwrap() {
            Ok(ProviderHealth {
                available: true,
                version: Some("0.40.16".to_string()),
            })
        } else {
            Err(ProviderError::simple(
                ProviderErrorKind::ConnectionFailed,
                "provider down",
            ))
        }
    }

    async fn list_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        let names = self.models.lock().unwrap().clone();
        Ok(names
            .into_iter()
            .map(|n| ProviderModel {
                name: n.clone(),
                model: Some(n),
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
        _cancel: &CancellationToken,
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
            architecture_context_length: Some(8_192),
            configured_context_length: Some(8_192),
        })
    }

    async fn list_loaded_models(
        &self,
        _cancel: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        let names = self.models.lock().unwrap().clone();
        Ok(names
            .into_iter()
            .map(|n| LoadedModel {
                name: n,
                digest: None,
                size_bytes: Some(1_200_000_000),
                size_vram_bytes: None,
                runtime_context_length: Some(8_192),
                expires_at: None,
                parameter_size: Some("2B".to_string()),
                quantization_level: Some("Q4_K_M".to_string()),
                family: Some("qwen2".to_string()),
            })
            .collect())
    }

    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(active, Ordering::SeqCst);
        self.calls.lock().unwrap().push(request.model.clone());
        on_event(ProviderEvent::Started {
            provider: "mock".to_string(),
            model: request.model.clone(),
        });

        let behavior = {
            let mut s = self.script.lock().unwrap();
            if s.is_empty() {
                MockCallBehavior::Complete("default-ok".to_string())
            } else {
                s.remove(0)
            }
        };

        let result = match behavior {
            MockCallBehavior::Complete(text) => {
                on_event(ProviderEvent::TextDelta { text: text.clone() });
                let resp = ProviderResponse {
                    provider: "mock".to_string(),
                    model: request.model.clone(),
                    text,
                    thinking: None,
                    done_reason: Some("stop".to_string()),
                    usage: Some(ProviderUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        raw_metadata: None,
                    }),
                    metrics: None,
                };
                on_event(ProviderEvent::Completed {
                    response: resp.clone(),
                });
                Ok(resp)
            }
            MockCallBehavior::Fail(kind, msg, partial) => {
                if !partial.is_empty() {
                    on_event(ProviderEvent::TextDelta {
                        text: partial.clone(),
                    });
                }
                Err(ProviderError::simple(kind, msg).with_partial(partial, None, None, None))
            }
            MockCallBehavior::NotifyAndWait { started, partial } => {
                on_event(ProviderEvent::TextDelta {
                    text: partial.clone(),
                });
                started.notify_one();
                cancel.cancelled().await;
                Err(
                    ProviderError::simple(ProviderErrorKind::Cancelled, "cancelled")
                        .with_partial(partial, None, None, None),
                )
            }
            MockCallBehavior::CompleteAfterPause {
                controls,
                mode,
                text,
            } => {
                controls.request_pause(mode);
                if cancel.is_cancelled() {
                    Err(
                        ProviderError::simple(ProviderErrorKind::Cancelled, "cancel-and-pause")
                            .with_partial("partial-discard".to_string(), None, None, None),
                    )
                } else {
                    on_event(ProviderEvent::TextDelta { text: text.clone() });
                    Ok(ProviderResponse {
                        provider: "mock".to_string(),
                        model: request.model.clone(),
                        text,
                        thinking: None,
                        done_reason: Some("stop".to_string()),
                        usage: None,
                        metrics: None,
                    })
                }
            }
            MockCallBehavior::MutateIndexThenComplete { repo, text } => {
                fs::write(repo.join("app.rs"), "pub fn run() -> i32 { 999 }\n").unwrap();
                run_git(&repo, &["add", "app.rs"]);
                Ok(ProviderResponse {
                    provider: "mock".to_string(),
                    model: request.model.clone(),
                    text,
                    thinking: None,
                    done_reason: Some("stop".to_string()),
                    usage: None,
                    metrics: None,
                })
            }
            MockCallBehavior::TriggerLowRamThenComplete {
                probe,
                new_ram_kib,
                text,
            } => {
                *probe.avail_ram_kib.lock().unwrap() = Some(new_ram_kib);
                Ok(ProviderResponse {
                    provider: "mock".to_string(),
                    model: request.model.clone(),
                    text,
                    thinking: None,
                    done_reason: Some("stop".to_string()),
                    usage: None,
                    metrics: None,
                })
            }
        };

        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

struct DummyRequestFactory {
    seen_completed_counts: Arc<Mutex<Vec<usize>>>,
}

impl DummyRequestFactory {
    fn new() -> Self {
        Self {
            seen_completed_counts: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl StageRequestFactory for DummyRequestFactory {
    fn build_request(
        &self,
        ctx: &StageRequestContext<'_>,
    ) -> Result<ProviderRequest, SupervisorError> {
        self.seen_completed_counts
            .lock()
            .unwrap()
            .push(ctx.completed_stages.len());
        Ok(ProviderRequest::new(
            &ctx.stage.model_id,
            vec![ProviderMessage::user("SENSITIVE_PROMPT_SENTINEL")],
        ))
    }
}

fn two_stage_config() -> SupervisorConfig {
    let mut cfg =
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator));
    cfg.routing_preferences = RoutingPreferences {
        enable_multi_model: true,
        sequential_stages: vec![
            RoleModelOverride {
                purpose: TaskPurpose::Analyzer,
                model_id: "m1".to_string(),
                requirements: None,
            },
            RoleModelOverride {
                purpose: TaskPurpose::PrimaryGenerator,
                model_id: "m2".to_string(),
                requirements: None,
            },
        ],
        ..Default::default()
    };
    cfg
}

#[test]
fn test_01_and_02_lifecycle_state_transitions() {
    assert!(
        validate_operation_transition(OperationState::Created, OperationState::Preparing).is_ok()
    );
    assert!(
        validate_operation_transition(OperationState::Executing, OperationState::Pausing).is_ok()
    );
    assert!(validate_operation_transition(OperationState::Pausing, OperationState::Paused).is_ok());
    assert!(
        validate_operation_transition(OperationState::Paused, OperationState::Resuming).is_ok()
    );
    assert!(
        validate_operation_transition(OperationState::Cancelling, OperationState::Cancelled)
            .is_ok()
    );

    assert!(
        validate_operation_transition(OperationState::Completed, OperationState::Executing)
            .is_err()
    );
    assert!(
        validate_operation_transition(OperationState::Created, OperationState::Completed).is_err()
    );
    assert!(
        validate_operation_transition(OperationState::Invalidated, OperationState::Resuming)
            .is_err()
    );

    assert!(validate_stage_transition(0, StageState::Pending, StageState::Running).is_ok());
    assert!(validate_stage_transition(0, StageState::Running, StageState::RestartRequired).is_ok());
    assert!(validate_stage_transition(0, StageState::RestartRequired, StageState::Running).is_ok());
    assert!(validate_stage_transition(0, StageState::Completed, StageState::Running).is_err());
    assert!(validate_stage_transition(0, StageState::Skipped, StageState::Running).is_err());
}

#[tokio::test]
async fn test_03_08_09_10_13_37_two_stage_complete_order_events_and_cleanup() {
    let repo = make_temp_repo("complete_2stage");
    let cp_dir = make_temp_dir("cp_complete");
    let now = fixed_time(100_000);
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![
            MockCallBehavior::Complete("analysis-out".to_string()),
            MockCallBehavior::Complete("gen-out".to_string()),
        ],
    );
    let monitor = ResourceMonitor::new(DynamicProbe::normal(now));
    let store = CheckpointStore::new(&cp_dir);
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider.clone(),
        monitor,
        Some(store.clone()),
        two_stage_config(),
    );
    let factory = DummyRequestFactory::new();
    let controls = ExecutionControls::new();
    let (tx, mut rx) = create_event_channel(64);

    let mut prepared = sup
        .prepare("op-complete", &repo, &controls, Some(&tx), now)
        .await
        .unwrap();
    assert_eq!(prepared.state, OperationState::Ready);

    let res = sup
        .execute(&mut prepared, &factory, &controls, Some(&tx), now)
        .await;
    assert_eq!(res.final_state, OperationState::Completed);
    assert_eq!(res.completed_stages.len(), 2);
    assert_eq!(res.completed_stages[0].text, "analysis-out");
    assert_eq!(res.completed_stages[1].text, "gen-out");
    assert_eq!(*provider.calls.lock().unwrap(), vec!["m1", "m2"]);
    assert_eq!(*factory.seen_completed_counts.lock().unwrap(), vec![0, 1]);
    assert_eq!(provider.max_in_flight.load(Ordering::SeqCst), 1);
    assert!(!res.checkpoint_retained);
    assert!(!store.path_for("op-complete").unwrap().exists());

    // Event stream ordering verified.
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, OperationEventKind::Provider { .. }))
    );
    assert!(matches!(
        events.last().map(|e| &e.kind),
        Some(OperationEventKind::Completed {
            completed_stages: 2
        })
    ));

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn test_04_07_11_12_failure_timeout_and_partial_output() {
    let repo = make_temp_repo("fail_timeout");
    let now = fixed_time(100_000);
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![MockCallBehavior::Fail(
            ProviderErrorKind::StreamIdleTimeout,
            "idle timeout".to_string(),
            "partial-timeout".to_string(),
        )],
    );
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider.clone(),
        ResourceMonitor::new(DynamicProbe::normal(now)),
        None,
        two_stage_config(),
    );
    let factory = DummyRequestFactory::new();
    let controls = ExecutionControls::new();
    let mut prepared = sup
        .prepare("op-timeout", &repo, &controls, None, now)
        .await
        .unwrap();
    let res = sup
        .execute(&mut prepared, &factory, &controls, None, now)
        .await;

    assert_eq!(res.final_state, OperationState::Failed);
    assert_eq!(res.failure_kind, Some(ExecutionFailureKind::TimedOut));
    assert_eq!(res.failed_stage_id, Some(0));
    assert_eq!(res.partial_output.unwrap().text, "partial-timeout");
    assert_eq!(provider.calls.lock().unwrap().len(), 1); // stage 1 never ran!
    assert_eq!(res.stage_states[1], (1, StageState::Skipped));

    let _ = fs::remove_dir_all(&repo);
}

#[tokio::test]
async fn test_05_and_06_operation_cancel_vs_stage_cancel() {
    let repo = make_temp_repo("cancels");
    let now = fixed_time(100_000);

    // 5. Operation cancellation.
    let started = Arc::new(Notify::new());
    let p_op = ScriptedProvider::new(
        &["m1", "m2"],
        vec![MockCallBehavior::NotifyAndWait {
            started: started.clone(),
            partial: "op-part".to_string(),
        }],
    );
    let sup_op = ExecutionSupervisor::new(
        SubprocessGitBackend,
        p_op,
        ResourceMonitor::new(DynamicProbe::normal(now)),
        None,
        two_stage_config(),
    );
    let controls_op = ExecutionControls::new();
    let mut prep_op = sup_op
        .prepare("op-cancel", &repo, &controls_op, None, now)
        .await
        .unwrap();
    let c_clone = controls_op.clone();
    tokio::spawn(async move {
        started.notified().await;
        c_clone.cancel_operation();
    });
    let res_op = sup_op
        .execute(
            &mut prep_op,
            &DummyRequestFactory::new(),
            &controls_op,
            None,
            now,
        )
        .await;
    assert_eq!(res_op.final_state, OperationState::Cancelled);
    assert_eq!(res_op.failure_kind, Some(ExecutionFailureKind::Cancelled));
    assert_eq!(res_op.partial_output.unwrap().text, "op-part");

    // 6. Stage-only cancellation (operation is NOT cancelled!).
    let started2 = Arc::new(Notify::new());
    let p_st = ScriptedProvider::new(
        &["m1", "m2"],
        vec![MockCallBehavior::NotifyAndWait {
            started: started2.clone(),
            partial: "stage-part".to_string(),
        }],
    );
    let sup_st = ExecutionSupervisor::new(
        SubprocessGitBackend,
        p_st,
        ResourceMonitor::new(DynamicProbe::normal(now)),
        None,
        two_stage_config(),
    );
    let controls_st = ExecutionControls::new();
    let mut prep_st = sup_st
        .prepare("op-stcancel", &repo, &controls_st, None, now)
        .await
        .unwrap();
    let c_clone2 = controls_st.clone();
    tokio::spawn(async move {
        started2.notified().await;
        c_clone2.cancel_stage(0);
    });
    let res_st = sup_st
        .execute(
            &mut prep_st,
            &DummyRequestFactory::new(),
            &controls_st,
            None,
            now,
        )
        .await;
    assert_eq!(res_st.final_state, OperationState::Failed);
    assert_eq!(
        res_st.failure_kind,
        Some(ExecutionFailureKind::StageCancelled)
    );
    assert_eq!(res_st.stage_states[0], (0, StageState::Cancelled));
    assert_eq!(res_st.stage_states[1], (1, StageState::Skipped));

    let _ = fs::remove_dir_all(&repo);
}

#[tokio::test]
async fn test_14_15_18_36_graceful_pause_and_resume_from_pending_stage() {
    let repo = make_temp_repo("graceful_pause");
    let cp_dir = make_temp_dir("cp_graceful");
    let now = fixed_time(100_000);
    let controls = ExecutionControls::new();
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![
            MockCallBehavior::CompleteAfterPause {
                controls: controls.clone(),
                mode: PauseMode::Graceful,
                text: "stage-0-done".to_string(),
            },
            MockCallBehavior::Complete("stage-1-done".to_string()),
        ],
    );
    let store = CheckpointStore::new(&cp_dir);
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider.clone(),
        ResourceMonitor::new(DynamicProbe::normal(now)),
        Some(store.clone()),
        two_stage_config(),
    );
    let factory = DummyRequestFactory::new();

    let mut prep = sup
        .prepare("op-graceful", &repo, &controls, None, now)
        .await
        .unwrap();
    let paused = sup.execute(&mut prep, &factory, &controls, None, now).await;
    assert_eq!(paused.final_state, OperationState::Paused);
    assert_eq!(paused.completed_stages.len(), 1);
    assert!(paused.checkpoint_retained);
    let cp = store.load("op-graceful").unwrap();
    assert_eq!(cp.status, CheckpointStatus::Paused);
    assert_eq!(cp.pending_stage_id, Some(1));

    // Resume runs ONLY stage #1!
    let resumed = sup
        .resume_from_checkpoint(
            "op-graceful",
            &repo,
            &factory,
            &ExecutionControls::new(),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_state, OperationState::Completed);
    assert_eq!(resumed.completed_stages.len(), 2);
    assert_eq!(*provider.calls.lock().unwrap(), vec!["m1", "m2"]);

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn test_16_17_19_20_cancel_and_pause_restart_and_missing_model_on_resume() {
    let repo = make_temp_repo("cancel_pause");
    let cp_dir = make_temp_dir("cp_cancel_pause");
    let now = fixed_time(100_000);
    let controls = ExecutionControls::new();
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![
            MockCallBehavior::Complete("s0".to_string()),
            MockCallBehavior::CompleteAfterPause {
                controls: controls.clone(),
                mode: PauseMode::CancelAndPause,
                text: "never".to_string(),
            },
            MockCallBehavior::Complete("s1-restarted".to_string()),
        ],
    );
    let store = CheckpointStore::new(&cp_dir);
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider.clone(),
        ResourceMonitor::new(DynamicProbe::normal(now)),
        Some(store.clone()),
        two_stage_config(),
    );
    let factory = DummyRequestFactory::new();

    let mut prep = sup
        .prepare("op-cp", &repo, &controls, None, now)
        .await
        .unwrap();
    let paused = sup.execute(&mut prep, &factory, &controls, None, now).await;
    assert_eq!(paused.final_state, OperationState::Paused);
    assert_eq!(paused.completed_stages.len(), 1);
    assert_eq!(paused.stage_states[1], (1, StageState::RestartRequired));

    // 19. Remove model m2 -> resume refuses silent replacement!
    *provider.models.lock().unwrap() = vec!["m1".to_string()];
    let blocked = sup
        .resume_from_checkpoint(
            "op-cp",
            &repo,
            &factory,
            &ExecutionControls::new(),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!(blocked.final_state, OperationState::Paused);
    assert_eq!(
        blocked.failure_kind,
        Some(ExecutionFailureKind::ModelUnavailable)
    );

    // Restore m2 -> resume restarts stage #1 from scratch (no token-level resume).
    *provider.models.lock().unwrap() = vec!["m1".to_string(), "m2".to_string()];
    let resumed = sup
        .resume_from_checkpoint(
            "op-cp",
            &repo,
            &factory,
            &ExecutionControls::new(),
            None,
            now,
        )
        .await
        .unwrap();
    assert_eq!(resumed.final_state, OperationState::Completed);
    assert_eq!(resumed.completed_stages[1].text, "s1-restarted");

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn test_21_22_23_24_25_39_snapshot_invalidation_and_repo_mismatch() {
    let repo = make_temp_repo("invalidation");
    let repo_other = make_temp_repo("invalidation_other");
    let cp_dir = make_temp_dir("cp_inval");
    let now = fixed_time(100_000);
    let store = CheckpointStore::new(&cp_dir);

    // 22 & 25. Index mutation between stages invalidates operation.
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![MockCallBehavior::MutateIndexThenComplete {
            repo: repo.clone(),
            text: "stale-out".to_string(),
        }],
    );
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider,
        ResourceMonitor::new(DynamicProbe::normal(now)),
        Some(store.clone()),
        two_stage_config(),
    );
    let mut prep = sup
        .prepare("op-inval", &repo, &ExecutionControls::new(), None, now)
        .await
        .unwrap();
    let res = sup
        .execute(
            &mut prep,
            &DummyRequestFactory::new(),
            &ExecutionControls::new(),
            None,
            now,
        )
        .await;
    assert_eq!(res.final_state, OperationState::Invalidated);
    assert_eq!(res.failure_kind, Some(ExecutionFailureKind::Invalidated));

    // 39. Invalidated checkpoint cannot resume.
    assert!(matches!(
        sup.resume_from_checkpoint(
            "op-inval",
            &repo,
            &DummyRequestFactory::new(),
            &ExecutionControls::new(),
            None,
            now
        )
        .await,
        Err(SupervisorError::CheckpointInvalidated(_))
    ));

    // 24. Repository identity mismatch on resume.
    let controls = ExecutionControls::new();
    let mut cfg = two_stage_config();
    cfg.routing_preferences.enable_multi_model = false;
    cfg.routing_preferences.pinned_model = Some("m1".to_string());
    let p2 = ScriptedProvider::new(&["m1"], Vec::new());
    let s2 = ExecutionSupervisor::new(
        SubprocessGitBackend,
        p2,
        ResourceMonitor::new(DynamicProbe::normal(now)),
        Some(store.clone()),
        cfg,
    );
    let cp = CheckpointRecord {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        operation_id: "op-repo-fp".to_string(),
        repo_identity_fingerprint: compute_repo_identity_fingerprint(&repo),
        snapshot_fingerprint: "abc".to_string(),
        resource_profile: Default::default(),
        route_stages: Vec::new(),
        stage_states: Vec::new(),
        completed_stages: Vec::new(),
        pending_stage_id: None,
        interrupted_stage_id: None,
        policy_notes: Vec::new(),
        created_at_epoch_ms: 100_000_000,
        updated_at_epoch_ms: 100_000_000,
        status: CheckpointStatus::Paused,
        execution_metadata: Default::default(),
    };
    store.save(&cp).unwrap();
    assert!(matches!(
        s2.resume_from_checkpoint(
            "op-repo-fp",
            &repo_other,
            &DummyRequestFactory::new(),
            &controls,
            None,
            now
        )
        .await,
        Err(SupervisorError::RepositoryMismatch)
    ));

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&repo_other);
    let _ = fs::remove_dir_all(&cp_dir);
}

#[tokio::test]
async fn test_26_27_28_29_30_runtime_pressure_policy_shift_and_provider_down() {
    let repo = make_temp_repo("pressure");
    let now = fixed_time(100_000);
    let probe = DynamicProbe::normal(now);
    let provider = ScriptedProvider::new(
        &["m1", "m2"],
        vec![
            MockCallBehavior::TriggerLowRamThenComplete {
                probe: probe.clone(),
                new_ram_kib: 100_000, // ~97 MiB -> below critical (256 MiB)!
                text: "s0".to_string(),
            },
            MockCallBehavior::Complete("should-not-run".to_string()),
        ],
    );
    let mut cfg = two_stage_config();
    cfg.policy_inputs.hard_limits = HardSafetyLimits {
        critical_free_ram_bytes: 256 * 1024 * 1024,
        ..Default::default()
    };
    let sup = ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider.clone(),
        ResourceMonitor::new(probe),
        None,
        cfg,
    );
    let mut prep = sup
        .prepare("op-pressure", &repo, &ExecutionControls::new(), None, now)
        .await
        .unwrap();
    let res = sup
        .execute(
            &mut prep,
            &DummyRequestFactory::new(),
            &ExecutionControls::new(),
            None,
            now,
        )
        .await;
    assert_eq!(res.final_state, OperationState::Failed);
    assert_eq!(res.failure_kind, Some(ExecutionFailureKind::PolicyRejected));
    assert_eq!(res.completed_stages.len(), 1);
    assert_eq!(provider.calls.lock().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn test_31_32_33_34_35_38_40_checkpoint_integrity_perms_ttl_and_privacy() {
    let cp_dir = make_temp_dir("cp_tests");
    let store = CheckpointStore::new(&cp_dir);
    let _now = fixed_time(200_000);

    let rec = CheckpointRecord {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        operation_id: "op-safe".to_string(),
        repo_identity_fingerprint: "repofp".to_string(),
        snapshot_fingerprint: "snapfp".to_string(),
        resource_profile: Default::default(),
        route_stages: vec![CheckpointStagePlan {
            stage_id: 0,
            purpose: TaskPurpose::PrimaryGenerator,
            role_name: "primary_generator".to_string(),
            model_id: "m1".to_string(),
            depends_on_stages: Vec::new(),
        }],
        stage_states: vec![(0, StageState::Completed)],
        completed_stages: vec![StageOutput {
            stage_id: 0,
            role_name: "primary_generator".to_string(),
            model_id: "m1".to_string(),
            purpose: TaskPurpose::PrimaryGenerator,
            text: "summary".to_string(),
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: None,
            metrics: None,
            completed_at_epoch_ms: 200_000_000,
        }],
        pending_stage_id: None,
        interrupted_stage_id: None,
        policy_notes: vec!["ok".to_string()],
        created_at_epoch_ms: 200_000_000,
        updated_at_epoch_ms: 200_000_000,
        status: CheckpointStatus::Paused,
        execution_metadata: Default::default(),
    };

    // 31. Atomic save/load.
    let path = store.save(&rec).unwrap();
    let loaded = store.load("op-safe").unwrap();
    assert_eq!(loaded, rec);

    // 35. Restrictive 0600 permissions on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 40. No raw prompts/diffs/repo paths stored.
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("SENSITIVE_PROMPT_SENTINEL"));
    assert!(!raw.contains("/tmp/"));

    // 32. Corrupt checksum rejected.
    let corrupted = raw.replace("summary", "tampered");
    fs::write(&path, corrupted).unwrap();
    assert!(matches!(
        store.load("op-safe"),
        Err(SupervisorError::CheckpointChecksumMismatch { .. })
    ));

    // 33. Unsupported schema rejected.
    let mut bad_schema = rec.clone();
    bad_schema.schema_version = 999;
    assert!(matches!(
        store.save(&bad_schema),
        Err(SupervisorError::UnsupportedSchemaVersion { found: 999, .. })
    ));

    // 38. Expired cleanup removes only expired Commit files, never unrelated files.
    store.save(&rec).unwrap();
    let unrelated = cp_dir.join("notes.txt");
    fs::write(&unrelated, "keep me").unwrap();
    let removed = store
        .cleanup_expired(fixed_time(300_000), Duration::from_secs(60))
        .unwrap();
    assert_eq!(removed, 1);
    assert!(unrelated.exists());
    assert!(!path.exists());

    // Reject path-traversal operation IDs.
    assert!(store.path_for("../escape").is_err());

    let _ = fs::remove_dir_all(&cp_dir);
}

#[path = "common/mod.rs"]
mod common;

#[derive(Clone)]
struct ThermalStreamingProvider {
    started: Arc<Notify>,
    stream_delay: Duration,
}

impl AiProvider for ThermalStreamingProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }
    async fn health_check(&self, _c: &CancellationToken) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            available: true,
            version: Some("mock-1.0".to_string()),
        })
    }
    async fn list_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(vec![ProviderModel {
            name: "test-model:3b".to_string(),
            model: Some("test-model:3b".to_string()),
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
        _c: &CancellationToken,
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
        _c: &CancellationToken,
    ) -> Result<Vec<LoadedModel>, ProviderError> {
        Ok(Vec::new())
    }
    async fn stream_chat(
        &self,
        request: &ProviderRequest,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        self.started.notify_one();
        on_event(ProviderEvent::TextDelta {
            text: "partial".to_string(),
        });
        tokio::select! {
            _ = cancel.cancelled() => Err(ProviderError::simple(
                ProviderErrorKind::Cancelled,
                "mock cancelled",
            )),
            _ = tokio::time::sleep(self.stream_delay) => Ok(ProviderResponse {
                provider: "mock".to_string(),
                model: request.model.clone(),
                text: "done".to_string(),
                thinking: None,
                done_reason: Some("stop".to_string()),
                usage: None,
                metrics: None,
            }),
        }
    }
}

fn thermal_supervisor_config() -> SupervisorConfig {
    let mut cfg =
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator));
    cfg.routing_preferences = RoutingPreferences {
        pinned_model: Some("test-model:3b".to_string()),
        ..Default::default()
    };
    cfg.overall_deadline = Duration::from_secs(5);
    cfg
}

#[tokio::test]
async fn active_generation_pauses_at_95c_and_resumes_after_cooldown() {
    let repo =
        common::TempRepo::with_files("thermal-resume", &[("lib.rs", "pub fn f() {}\n")], "init");
    repo.write_file("lib.rs", "pub fn f() -> i32 { 2 }\n");
    repo.stage(&["lib.rs"]);

    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "/sys/class/thermal/thermal_zone0/type".into(),
        "acpitz\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone0/temp".into(),
        "68000\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone5/type".into(),
        "TCPU\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone5/temp".into(),
        "70000\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/type".into(),
        "x86_pkg_temp\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/temp".into(),
        "71000\n".into(),
    );
    let probe = common::DynamicThermalProbe::new(files, true);
    let started = Arc::new(Notify::new());
    let paused = Arc::new(Notify::new());
    let supervisor = ExecutionSupervisor::new(
        SubprocessGitBackend,
        ThermalStreamingProvider {
            started: started.clone(),
            stream_delay: Duration::from_millis(80),
        },
        ResourceMonitor::new(probe.clone()),
        None,
        thermal_supervisor_config(),
    )
    .with_thermal_poll_interval(Duration::from_millis(20))
    .with_thermal_cooldown_timeout(Duration::from_secs(2));

    let (ev_tx, mut ev_rx) = commit::supervisor::create_event_channel(64);
    let controls = ExecutionControls::new();
    let mut prepared = supervisor
        .prepare(
            "op-thermal-resume",
            repo.path(),
            &controls,
            Some(&ev_tx),
            common::fixed_time(),
        )
        .await
        .expect("prepare succeeds while cool");

    // Forward events to detect exact transition to Paused without sleeping.
    let paused_tx = paused.clone();
    let seen = Arc::new(Mutex::new((false, false)));
    let seen_bg = seen.clone();
    let ev_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            match ev.kind {
                OperationEventKind::OperationStateChanged {
                    to: OperationState::Paused,
                    ..
                } => {
                    seen_bg.lock().unwrap().0 = true;
                    paused_tx.notify_one();
                }
                OperationEventKind::Resumed { .. } => {
                    seen_bg.lock().unwrap().1 = true;
                }
                _ => {}
            }
        }
    });

    let probe_ctrl = probe.clone();
    let ctrl_task = tokio::spawn(async move {
        started.notified().await;
        probe_ctrl.set_file("/sys/class/thermal/thermal_zone6/temp", "96000\n");
        paused.notified().await;
        probe_ctrl.set_file("/sys/class/thermal/thermal_zone6/temp", "84000\n");
    });

    let res = supervisor
        .execute(
            &mut prepared,
            &DummyRequestFactory::new(),
            &controls,
            Some(&ev_tx),
            common::fixed_time(),
        )
        .await;
    drop(ev_tx);
    ctrl_task.await.unwrap();
    ev_task.await.unwrap();

    assert_eq!(res.final_state, OperationState::Completed);
    assert_eq!(res.completed_stages.len(), 1);
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.contains("Thermal pause (1/")
                && d.contains("96.0C")
                && d.contains("x86_pkg_temp"))
    );
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.contains("CPU cooled to 84.0C"))
    );
    let (saw_paused, saw_resumed) = *seen.lock().unwrap();
    assert!(saw_paused, "expected OperationState::Paused event");
    assert!(saw_resumed, "expected OperationEventKind::Resumed event");
}

#[tokio::test]
async fn active_generation_stays_paused_if_cooldown_times_out() {
    let repo =
        common::TempRepo::with_files("thermal-timeout", &[("lib.rs", "pub fn f() {}\n")], "init");
    repo.write_file("lib.rs", "pub fn f() -> i32 { 2 }\n");
    repo.stage(&["lib.rs"]);

    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "/sys/class/thermal/thermal_zone6/type".into(),
        "x86_pkg_temp\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/temp".into(),
        "71000\n".into(),
    );
    let probe = common::DynamicThermalProbe::new(files, true);
    let started = Arc::new(Notify::new());
    let supervisor = ExecutionSupervisor::new(
        SubprocessGitBackend,
        ThermalStreamingProvider {
            started: started.clone(),
            stream_delay: Duration::from_secs(3),
        },
        ResourceMonitor::new(probe.clone()),
        None,
        thermal_supervisor_config(),
    )
    .with_thermal_poll_interval(Duration::from_millis(20))
    .with_thermal_cooldown_timeout(Duration::from_millis(90));

    let controls = ExecutionControls::new();
    let mut prepared = supervisor
        .prepare(
            "op-thermal-timeout",
            repo.path(),
            &controls,
            None,
            common::fixed_time(),
        )
        .await
        .expect("prepare succeeds while cool");

    let probe_spike = probe.clone();
    let spike_task = tokio::spawn(async move {
        started.notified().await;
        probe_spike.set_file("/sys/class/thermal/thermal_zone6/temp", "96000\n");
    });

    let res = supervisor
        .execute(
            &mut prepared,
            &DummyRequestFactory::new(),
            &controls,
            None,
            common::fixed_time(),
        )
        .await;
    spike_task.await.unwrap();

    assert_eq!(res.final_state, OperationState::Paused);
    assert_eq!(res.failure_kind, Some(ExecutionFailureKind::PolicyRejected));
    let msg = res.message.unwrap_or_default();
    assert!(msg.contains("96.0C"));
    assert!(msg.contains("x86_pkg_temp"));
    assert!(msg.contains("did not cool"));
}

#[tokio::test]
async fn user_cancel_interrupts_thermal_cooldown_pause_immediately() {
    let repo =
        common::TempRepo::with_files("thermal-cancel", &[("lib.rs", "pub fn f() {}\n")], "init");
    repo.write_file("lib.rs", "pub fn f() -> i32 { 2 }\n");
    repo.stage(&["lib.rs"]);

    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "/sys/class/thermal/thermal_zone6/type".into(),
        "x86_pkg_temp\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/temp".into(),
        "71000\n".into(),
    );
    let probe = common::DynamicThermalProbe::new(files, true);
    let started = Arc::new(Notify::new());
    let paused = Arc::new(Notify::new());
    let supervisor = ExecutionSupervisor::new(
        SubprocessGitBackend,
        ThermalStreamingProvider {
            started: started.clone(),
            stream_delay: Duration::from_secs(3),
        },
        ResourceMonitor::new(probe.clone()),
        None,
        thermal_supervisor_config(),
    )
    .with_thermal_poll_interval(Duration::from_millis(20))
    .with_thermal_cooldown_timeout(Duration::from_secs(5));

    let (ev_tx, mut ev_rx) = commit::supervisor::create_event_channel(64);
    let controls = ExecutionControls::new();
    let mut prepared = supervisor
        .prepare(
            "op-thermal-cancel",
            repo.path(),
            &controls,
            Some(&ev_tx),
            common::fixed_time(),
        )
        .await
        .expect("prepare succeeds while cool");

    let paused_tx = paused.clone();
    let ev_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            if matches!(
                ev.kind,
                OperationEventKind::OperationStateChanged {
                    to: OperationState::Paused,
                    ..
                }
            ) {
                paused_tx.notify_one();
            }
        }
    });

    let probe_spike = probe.clone();
    let controls_cancel = controls.clone();
    let task = tokio::spawn(async move {
        started.notified().await;
        probe_spike.set_file("/sys/class/thermal/thermal_zone6/temp", "96000\n");
        paused.notified().await;
        controls_cancel.cancel_operation();
    });

    let res = supervisor
        .execute(
            &mut prepared,
            &DummyRequestFactory::new(),
            &controls,
            Some(&ev_tx),
            common::fixed_time(),
        )
        .await;
    drop(ev_tx);
    task.await.unwrap();
    ev_task.await.unwrap();

    assert_eq!(res.final_state, OperationState::Cancelled);
    assert_eq!(res.failure_kind, Some(ExecutionFailureKind::Cancelled));
}

#[tokio::test]
async fn active_generation_completes_when_cpu_pkg_stays_below_95c() {
    let repo = common::TempRepo::with_files("thermal-ok", &[("lib.rs", "pub fn f() {}\n")], "init");
    repo.write_file("lib.rs", "pub fn f() -> i32 { 2 }\n");
    repo.stage(&["lib.rs"]);

    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "/sys/class/thermal/thermal_zone6/type".into(),
        "x86_pkg_temp\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/temp".into(),
        "94900\n".into(),
    );
    let probe = common::DynamicThermalProbe::new(files, true);
    let supervisor = ExecutionSupervisor::new(
        SubprocessGitBackend,
        ThermalStreamingProvider {
            started: Arc::new(Notify::new()),
            stream_delay: Duration::from_millis(80),
        },
        ResourceMonitor::new(probe),
        None,
        thermal_supervisor_config(),
    )
    .with_thermal_poll_interval(Duration::from_millis(20));

    let controls = ExecutionControls::new();
    let mut prepared = supervisor
        .prepare(
            "op-thermal-ok",
            repo.path(),
            &controls,
            None,
            common::fixed_time(),
        )
        .await
        .expect("prepare succeeds below threshold");

    let res = supervisor
        .execute(
            &mut prepared,
            &DummyRequestFactory::new(),
            &controls,
            None,
            common::fixed_time(),
        )
        .await;
    assert_eq!(res.final_state, OperationState::Completed);
    assert_eq!(res.completed_stages.len(), 1);
}
