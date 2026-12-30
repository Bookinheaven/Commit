//! Deterministic regression tests for:
//! - Rendered-context-fit unit partitioning (below raw 32 KB cap, pressure tightening, profile caps)
//! - Single-hunk & multi-hunk splitting with zero changed-line gaps and zero duplicate ownership
//! - Indivisible oversized content honesty & `unit_plan_fingerprint` invalidation
//! - Stable `slot_id` Stage-A synthesis (`{results: [{slot_id, bullet}]}`), exact set equality,
//!   deterministic reordering, and model-aware chunk sizing (`4` for <=4B, up to `8` for larger)
//! - Bounded, slot-ID-keyed, checkpointed synthesis corrections (17 corrections split cleanly,
//!   partial failure preserves originals, resume skips completed chunks & preserves cumulative usage)
//!
//! Zero Ollama or network dependency.

use commit::analysis::{EvidenceCategory, analyze_staged_changes};
use commit::diff::parse_snapshot_diff;
use commit::environment::{CommandOutput, ProbeError, ResourceMonitor, SystemProbe};
use commit::generation::prompt::EvidenceCatalog;
use commit::generation::{CommitConventionRules, GenerationOptions};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::hierarchical::{
    HierarchicalAnalysisRequest, HierarchicalAnalysisService, HierarchicalBudgetLimits,
    MAX_SLOTS_PER_SYNTHESIS_GROUP, SMALL_MODEL_SYNTHESIS_CHUNK_SIZE, SubFilePartitionStrategy,
    SynthesisPlan, SynthesisSlot, assemble_multistage_synthesis_output,
    audit_changed_line_assignments, build_analysis_unit_plan, build_dry_run_plan,
    build_group_synthesis_schema, build_slot_id_correction_schema, compute_unit_plan_fingerprint,
    effective_max_diff_bytes_for_rendered_budget, parse_group_synthesis_results,
    parse_slot_id_correction_results, partition_oversized_file,
    refine_unit_plan_for_rendered_budget, select_synthesis_chunk_size,
};
use commit::policy::{
    EffectivePolicyInputs, ResourcePressureLevel, ResourceProfile, WorkloadApproval, WorkloadMode,
    WorkloadSafetyCeilings, resolve_workload_limits,
};
use commit::provider::{
    AiProvider, LoadedModel, ProviderCapabilities, ProviderError, ProviderEvent, ProviderHealth,
    ProviderMetrics, ProviderModel, ProviderModelInfo, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use commit::supervisor::{
    CheckpointStore, ExecutionControls, ExecutionFailureKind, OperationState,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(label: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("commit_lcc_{label}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixed_time() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_760_000_000)
}

#[derive(Clone)]
struct NormalProbe;

impl SystemProbe for NormalProbe {
    fn os_name(&self) -> String {
        "linux".to_string()
    }
    fn os_arch(&self) -> String {
        "x86_64".to_string()
    }
    fn logical_cpu_count(&self) -> Option<usize> {
        Some(8)
    }
    fn now(&self) -> SystemTime {
        fixed_time()
    }
    fn read_text(&self, path: &str) -> Result<String, ProbeError> {
        if path == "/proc/meminfo" {
            Ok("MemTotal: 16384000 kB\nMemAvailable: 10240000 kB\n".to_string())
        } else if path == "/sys/class/thermal/thermal_zone0/temp" {
            Ok("52000\n".to_string())
        } else {
            Err(ProbeError::NotFound)
        }
    }
    async fn run_command(
        &self,
        _program: &str,
        _args: &[&str],
        _timeout: Duration,
    ) -> Result<CommandOutput, ProbeError> {
        Err(ProbeError::NotFound)
    }
}

#[derive(Clone, Default)]
struct RecordedCall {
    is_group_synth: bool,
    is_header_synth: bool,
    max_output_tokens: Option<u64>,
    has_bullet_texts_schema: bool,
    slot_ids: Vec<String>,
}

#[derive(Clone)]
struct MultiStageMockProvider {
    model: String,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    fail_on_group_synth_call: Option<usize>,
    group_synth_seen: Arc<AtomicUsize>,
    in_per_call: u64,
    out_per_call: u64,
}

impl MultiStageMockProvider {
    fn new(model: &str, fail_on_group_synth_call: Option<usize>) -> Self {
        Self {
            model: model.to_string(),
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_on_group_synth_call,
            group_synth_seen: Arc::new(AtomicUsize::new(0)),
            in_per_call: 400,
            out_per_call: 60,
        }
    }
}

impl AiProvider for MultiStageMockProvider {
    fn provider_id(&self) -> &'static str {
        "mock-ms"
    }
    async fn health_check(&self, _c: &CancellationToken) -> Result<ProviderHealth, ProviderError> {
        Ok(ProviderHealth {
            available: true,
            version: Some("0.6.0".to_string()),
        })
    }
    async fn list_models(
        &self,
        _c: &CancellationToken,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        Ok(vec![ProviderModel {
            name: self.model.clone(),
            model: Some(self.model.clone()),
            digest: None,
            size_bytes: Some(2_000_000_000),
            modified_at: None,
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
        }])
    }
    async fn inspect_model(
        &self,
        model_id: &str,
        _c: &CancellationToken,
    ) -> Result<ProviderModelInfo, ProviderError> {
        Ok(ProviderModelInfo {
            name: model_id.to_string(),
            digest: None,
            parameter_size: Some("3B".to_string()),
            quantization_level: Some("Q4_K_M".to_string()),
            family: Some("qwen2".to_string()),
            families: vec!["qwen2".to_string()],
            format: Some("gguf".to_string()),
            architecture_context_length: Some(8_192),
            configured_context_length: None,
            capabilities: ProviderCapabilities {
                supports_streaming: true,
                supports_completion: Some(true),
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
        _c: &CancellationToken,
        mut on_event: impl FnMut(ProviderEvent) + Send,
    ) -> Result<ProviderResponse, ProviderError> {
        let sys = request
            .messages
            .first()
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let user = request
            .messages
            .iter()
            .find(|m| m.role == commit::provider::MessageRole::User)
            .map(|m| m.content.as_str())
            .unwrap_or("");
        let is_group_synth = user.starts_with("group_slot_count:");
        let is_header_synth = sys.contains("final Git commit HEADER");
        let has_bullet_texts_schema = request
            .response_schema
            .as_ref()
            .and_then(|s| s.get("properties"))
            .and_then(|p| p.get("bullet_texts"))
            .is_some();
        let slot_ids: Vec<String> = user
            .lines()
            .find_map(|l| l.strip_prefix("required_slot_ids: "))
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        self.calls.lock().unwrap().push(RecordedCall {
            is_group_synth,
            is_header_synth,
            max_output_tokens: request.max_output_tokens,
            has_bullet_texts_schema,
            slot_ids: slot_ids.clone(),
        });

        let reply = if is_group_synth {
            let g_idx = self.group_synth_seen.fetch_add(1, Ordering::SeqCst);
            if self.fail_on_group_synth_call == Some(g_idx) {
                return Err(ProviderError::simple(
                    commit::provider::ProviderErrorKind::ProviderFailure,
                    "simulated transient error on stage-A chunk",
                ));
            }
            // Return results in reverse order to prove deterministic reordering by slot_id!
            let results: Vec<serde_json::Value> = slot_ids
                .iter()
                .rev()
                .map(|sid| {
                    serde_json::json!({
                        "slot_id": sid,
                        "bullet": format!("add {sid} deterministic arithmetic helper")
                    })
                })
                .collect();
            serde_json::json!({ "results": results }).to_string()
        } else if is_header_synth {
            serde_json::json!({
                "type": "feat",
                "title": "add modular deterministic arithmetic units",
                "overview": "Introduces bounded module helpers across independent source packages."
            })
            .to_string()
        } else {
            let first_ev = user
                .lines()
                .find_map(|l| {
                    let rest = l.strip_prefix("- ")?;
                    let (id, _) = rest.split_once(" [")?;
                    (id.starts_with("hunk:") || id.starts_with("file:")).then(|| id.to_string())
                })
                .unwrap_or_else(|| "file:src/mod_00/lib.rs".to_string());
            let idx = self.calls.lock().unwrap().len();
            serde_json::json!({
                "group_purpose": format!("add run_module_{idx} wrapped calculation function"),
                "changes": [format!("add `run_module_{idx}` wrapped arithmetic helper")],
                "evidence_ids": [first_ev],
            })
            .to_string()
        };

        let response = ProviderResponse {
            provider: "mock-ms".to_string(),
            model: request.model.clone(),
            text: reply,
            thinking: None,
            done_reason: Some("stop".to_string()),
            usage: Some(ProviderUsage {
                input_tokens: Some(self.in_per_call),
                output_tokens: Some(self.out_per_call),
                raw_metadata: None,
            }),
            metrics: Some(ProviderMetrics::default()),
        };
        on_event(ProviderEvent::Started {
            provider: "mock-ms".to_string(),
            model: request.model.clone(),
        });
        on_event(ProviderEvent::Completed {
            response: response.clone(),
        });
        Ok(response)
    }
}

fn make_40_slot_plan() -> (SynthesisPlan, EvidenceCatalog) {
    let mut slots = Vec::with_capacity(40);
    let mut required_group_ids = Vec::with_capacity(40);
    let mut catalog = EvidenceCatalog::default();
    for i in 0..40 {
        let ev_id = format!("summary:group#{i}");
        catalog.insert_entry(ev_id.clone(), EvidenceCategory::HierarchicalSummary);
        required_group_ids.push(i);
        let mut s = SynthesisSlot {
            slot_index: i,
            slot_id: String::new(),
            topic_label: format!("src/mod_{i:02}/lib.rs"),
            group_ids: vec![i],
            purposes: vec![format!("add deterministic handler_{i} logic")],
            key_changes: vec![format!("add `handler_{i}` computation")],
            specificity_anchors: vec![format!("handler_{i}")],
            file_roles: vec!["lib".to_string()],
            evidence_ids: vec![ev_id],
            source_categories: vec![EvidenceCategory::HierarchicalSummary],
            uncertainties: Vec::new(),
        };
        s.slot_id = s.effective_slot_id();
        slots.push(s);
    }
    let plan = SynthesisPlan {
        required_group_ids,
        slots,
    };
    (plan, catalog)
}

#[test]
fn rendered_budget_splits_unit_below_raw_cap_and_pressure_tightens_boundaries() {
    // Derived raw-diff byte ceiling varies cleanly across Simple, Balanced, Quality & pressure.
    let cap_simple = effective_max_diff_bytes_for_rendered_budget(3_072, 320, 384, 900, 3);
    let cap_bal_normal = effective_max_diff_bytes_for_rendered_budget(6_144, 384, 512, 900, 3);
    let cap_bal_elevated = effective_max_diff_bytes_for_rendered_budget(4_608, 384, 512, 900, 3);
    let cap_quality = effective_max_diff_bytes_for_rendered_budget(8_192, 448, 512, 900, 3);
    assert!(cap_simple < cap_bal_elevated);
    assert!(cap_bal_elevated < cap_bal_normal);
    assert!(cap_bal_normal < cap_quality);

    // Create a ~22 KiB file (BELOW Balanced's legacy 32,768 raw cap, ABOVE rendered budget!).
    let dir = make_temp_dir("render_fit");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);
    fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::create_dir_all(dir.join("src")).unwrap();
    let mut body = String::new();
    for i in 0..320 {
        body.push_str(&format!(
            "pub fn compute_step_{i:03}(x: u64) -> u64 {{ x.wrapping_add({i}u64.wrapping_mul(31)) }}\n"
        ));
    }
    assert!(body.len() > 18_000 && body.len() < 32_768);
    fs::write(dir.join("src/medium.rs"), body).unwrap();
    run_git(&dir, &["add", "src/medium.rs"]);

    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);
    let bal = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let raw_plan = build_analysis_unit_plan(&snap, &diff, &analysis, &bal);
    assert_eq!(
        raw_plan.units.len(),
        1,
        "legacy raw cap leaves 22 KB file unsplit"
    );
    let raw_fp = compute_unit_plan_fingerprint(&raw_plan);

    // Under Balanced Elevated (4,608 tok input cap), rendered-fit MUST split it with 0 gaps/dups!
    let (refined_elev, diag_elev) = refine_unit_plan_for_rendered_budget(
        &snap, &diff, &analysis, raw_plan, 4_608, 65_536, 384, 512,
    );
    assert!(
        refined_elev.units.len() >= 3,
        "expected >=3 rendered-fit slices, got {}",
        refined_elev.units.len()
    );
    assert_eq!(diag_elev.duplicate_changed_line_assignments, 0);
    assert_eq!(diag_elev.changed_line_gap_count, 0);
    assert_eq!(
        diag_elev.assigned_changed_lines,
        diag_elev.total_changed_lines
    );
    assert!(diag_elev.indivisible_units.is_empty());
    assert!(diag_elev.max_estimated_request_tokens <= 4_608);
    assert_ne!(
        raw_fp,
        compute_unit_plan_fingerprint(&refined_elev),
        "repartitioning must invalidate previous unit_plan_fingerprint"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn indivisible_oversized_single_line_reported_honestly() {
    let dir = make_temp_dir("indivisible");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);
    fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    // One giant unbroken line (~15 KB) that cannot be split by line ranges.
    let giant_line = format!("const BLOB: &str = \"{}\";\n", "a".repeat(15_000));
    fs::write(dir.join("blob.rs"), giant_line).unwrap();
    run_git(&dir, &["add", "blob.rs"]);

    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);
    let bal = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let raw_plan = build_analysis_unit_plan(&snap, &diff, &analysis, &bal);
    let (_refined, diag) = refine_unit_plan_for_rendered_budget(
        &snap, &diff, &analysis, raw_plan, 3_072, 32_768, 320, 384,
    );
    assert!(
        !diag.indivisible_units.is_empty(),
        "indivisible single line must be reported honestly"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn multi_hunk_file_splits_oversized_hunk_without_gaps_or_duplicates() {
    let dir = make_temp_dir("multi_hunk");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);

    let mut base_lines: Vec<String> = Vec::new();
    for i in 0..160 {
        base_lines.push(format!("// spacer line {i:03} unchanged context\n"));
    }
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/large_multi.rs"), base_lines.concat()).unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "base"]);

    let mut updated: Vec<String> = Vec::new();
    updated.extend(base_lines[..2].iter().cloned());
    updated.push("pub fn small_a() -> usize { 1 }\n".to_string());
    updated.extend(base_lines[2..70].iter().cloned());
    for i in 0..700 {
        if i % 25 == 0 {
            updated.push(format!("pub fn giant_fn_{i}(value: usize) -> usize {{\n"));
        } else if i % 25 == 24 {
            updated.push("}\n".to_string());
        } else {
            updated.push(format!(
                "    let step_{i} = value.wrapping_add({i}usize); // payload line {i}\n"
            ));
        }
    }
    updated.extend(base_lines[70..150].iter().cloned());
    updated.push("pub fn small_b() -> usize { 2 }\n".to_string());
    updated.extend(base_lines[150..].iter().cloned());
    fs::write(dir.join("src/large_multi.rs"), updated.concat()).unwrap();
    run_git(&dir, &["add", "src/large_multi.rs"]);

    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);
    let fd = diff
        .files
        .iter()
        .find(|f| f.change.path.display_lossy() == "src/large_multi.rs")
        .expect("parsed file diff present");
    assert_eq!(fd.hunks.len(), 3);

    let parts = partition_oversized_file(snap.fingerprint.as_str(), fd, None, 12_288);
    assert!(parts.len() >= 4);

    let count = parts.len();
    for (idx, p) in parts.iter().enumerate() {
        assert_eq!(p.part_index, idx);
        assert_eq!(p.part_count, count);
    }

    let giant_slices: Vec<(usize, usize)> = parts
        .iter()
        .filter(|p| {
            p.hunk_indices == vec![1] && p.strategy == SubFilePartitionStrategy::ContiguousLineRange
        })
        .map(|p| p.line_range.unwrap())
        .collect();
    assert!(giant_slices.len() >= 3);
    assert_eq!(giant_slices.first().unwrap().0, 0);
    for pair in giant_slices.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "gap or overlap between {pair:?}");
    }
    assert_eq!(giant_slices.last().unwrap().1, fd.hunks[1].lines.len());

    // Audit changed lines across the full refined plan.
    let bal = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let raw = build_analysis_unit_plan(&snap, &diff, &analysis, &bal);
    let (tot, asgn, dup, gap) = audit_changed_line_assignments(&diff, &raw);
    assert_eq!(asgn, tot);
    assert_eq!(dup, 0);
    assert_eq!(gap, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn slot_id_synthesis_enforces_exact_set_equality_and_model_aware_chunk_size() {
    let (plan, catalog) = make_40_slot_plan();
    let rules = CommitConventionRules::default();

    // Model-aware bounded chunk sizing.
    assert_eq!(
        select_synthesis_chunk_size("qwen2.5-coder:3b", None, 384, ResourcePressureLevel::Normal),
        SMALL_MODEL_SYNTHESIS_CHUNK_SIZE
    );
    assert_eq!(
        select_synthesis_chunk_size("qwen2.5-coder:7b", None, 448, ResourcePressureLevel::Normal),
        6
    );
    assert_eq!(
        select_synthesis_chunk_size(
            "qwen2.5-coder:7b",
            None,
            448,
            ResourcePressureLevel::Elevated
        ),
        4
    );
    assert_eq!(
        select_synthesis_chunk_size(
            "qwen2.5-coder:14b",
            None,
            448,
            ResourcePressureLevel::Normal
        ),
        MAX_SLOTS_PER_SYNTHESIS_GROUP
    );

    // Schema enforces stable slot_id enum & exact count.
    let ids: Vec<String> = plan.slots[..4].iter().map(|s| s.slot_id.clone()).collect();
    let schema = build_group_synthesis_schema(&ids);
    assert_eq!(schema["properties"]["results"]["minItems"], 4);
    assert_eq!(schema["properties"]["results"]["maxItems"], 4);

    // Reversed valid order parses cleanly with exact IDs.
    let rev_json = serde_json::json!({
        "results": ids.iter().rev().map(|sid| serde_json::json!({
            "slot_id": sid,
            "bullet": format!("add {sid} logic")
        })).collect::<Vec<_>>()
    })
    .to_string();
    let parsed = parse_group_synthesis_results(&rev_json, &ids).unwrap();
    for sid in &ids {
        assert_eq!(parsed[sid], format!("add {sid} logic"));
    }

    // Duplicate ID rejected.
    let dup_json = serde_json::json!({
        "results": [
            {"slot_id": ids[0], "bullet": "a"},
            {"slot_id": ids[0], "bullet": "b"},
            {"slot_id": ids[2], "bullet": "c"},
            {"slot_id": ids[3], "bullet": "d"},
        ]
    })
    .to_string();
    assert!(parse_group_synthesis_results(&dup_json, &ids).is_err());

    // Unknown ID rejected.
    let unk_json = serde_json::json!({
        "results": [
            {"slot_id": "unknown_slot_99", "bullet": "a"},
            {"slot_id": ids[1], "bullet": "b"},
            {"slot_id": ids[2], "bullet": "c"},
            {"slot_id": ids[3], "bullet": "d"},
        ]
    })
    .to_string();
    assert!(parse_group_synthesis_results(&unk_json, &ids).is_err());

    // Missing ID rejected.
    let miss_json = serde_json::json!({
        "results": [
            {"slot_id": ids[0], "bullet": "a"},
            {"slot_id": ids[1], "bullet": "b"},
            {"slot_id": ids[2], "bullet": "c"},
        ]
    })
    .to_string();
    assert!(parse_group_synthesis_results(&miss_json, &ids).is_err());

    // 40-slot assembly succeeds with exact 1:1 coverage, rejects missing slot #37.
    let mut bullets = BTreeMap::new();
    for i in 0..40 {
        bullets.insert(i, format!("add handler_{i} deterministic computation"));
    }
    let header = r#"{"type":"feat","title":"add forty handler modules","overview":"Introduces forty deterministic handler modules for independent workloads."}"#;
    let out = assemble_multistage_synthesis_output(header, &plan, &bullets, &catalog, &rules)
        .expect("40-slot assembly must succeed");
    assert_eq!(out.implementation_bullets.len(), 40);
    assert_eq!(out.covered_group_ids.len(), 40);
    let mut missing = bullets;
    missing.remove(&37);
    assert!(
        assemble_multistage_synthesis_output(header, &plan, &missing, &catalog, &rules).is_err()
    );

    // Correction schema & parser enforce exact slot_id set equality for 17 corrections chunked by 4.
    let seventeen_ids: Vec<String> = (0..17).map(|i| format!("corr_{i:02}")).collect();
    let chunks: Vec<&[String]> = seventeen_ids.chunks(4).collect();
    assert_eq!(
        chunks.len(),
        5,
        "17 corrections at 3B cap 4 => 5 bounded chunks"
    );
    assert_eq!(chunks.last().unwrap().len(), 1);
    let c_schema = build_slot_id_correction_schema(chunks[0]);
    assert_eq!(c_schema["properties"]["results"]["maxItems"], 4);
    let c_ok = serde_json::json!({
        "results": chunks[0].iter().map(|sid| serde_json::json!({
            "slot_id": sid,
            "bullet": format!("fix {sid} isolated anchor")
        })).collect::<Vec<_>>()
    })
    .to_string();
    assert_eq!(
        parse_slot_id_correction_results(&c_ok, chunks[0])
            .unwrap()
            .len(),
        4
    );
    let c_dup = serde_json::json!({
        "results": [
            {"slot_id": chunks[0][0], "bullet": "a"},
            {"slot_id": chunks[0][0], "bullet": "b"},
            {"slot_id": chunks[0][2], "bullet": "c"},
            {"slot_id": chunks[0][3], "bullet": "d"},
        ]
    })
    .to_string();
    assert!(parse_slot_id_correction_results(&c_dup, chunks[0]).is_err());

    // Dry-run request count includes Stage-A chunks + Stage-B header call (40 + 5 + 1 = 46).
    let dir = make_temp_dir("dry_40");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);
    fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);
    for i in 0..40 {
        let md = dir.join(format!("src/mod_{i:02}"));
        fs::create_dir_all(&md).unwrap();
        fs::write(
            md.join("lib.rs"),
            format!("pub fn fn_{i}() -> u64 {{ {i} }}\n"),
        )
        .unwrap();
    }
    run_git(&dir, &["add", "."]);
    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);
    let ceilings = WorkloadSafetyCeilings::default();
    let ext = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let ext_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &ext);
    let uplan = build_analysis_unit_plan(&snap, &diff, &analysis, &ext_limits);
    assert_eq!(uplan.units.len(), 40);
    let dry = build_dry_run_plan(
        &uplan,
        &ext_limits,
        ResourcePressureLevel::Normal,
        6_144,
        150_000,
    );
    assert_eq!(dry.estimated_request_count, 40 + 5 + 1);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unit_plan_fingerprint_invalidates_stale_checkpoint_and_resumes_slot_id_synthesis() {
    let dir = make_temp_dir("fp_inv");
    let cp_dir = make_temp_dir("fp_inv_cp");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "t@example.com"]);
    fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);
    for i in 0..10 {
        let md = dir.join(format!("src/m_{i:02}"));
        fs::create_dir_all(&md).unwrap();
        fs::write(
            md.join("lib.rs"),
            format!("pub fn helper_{i}(x: u64) -> u64 {{ x + {i} }}\n"),
        )
        .unwrap();
    }
    run_git(&dir, &["add", "."]);

    let snap = SubprocessGitBackend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&SubprocessGitBackend, &snap, &diff);
    let ceilings = WorkloadSafetyCeilings::default();
    let ext = resolve_workload_limits(
        WorkloadMode::Extended,
        ResourceProfile::Balanced,
        None,
        &ceilings,
    )
    .unwrap();
    let ext_limits =
        HierarchicalBudgetLimits::for_profile_and_workload(ResourceProfile::Balanced, &ext);
    let raw_plan = build_analysis_unit_plan(&snap, &diff, &analysis, &ext_limits);
    let (uplan, _) = refine_unit_plan_for_rendered_budget(
        &snap, &diff, &analysis, raw_plan, 6_144, 65_536, 384, 512,
    );
    let fp = compute_unit_plan_fingerprint(&uplan);

    let ok_env = ext.to_envelope("m-local", snap.fingerprint.as_str());
    let ok_appr = WorkloadApproval::new("appr-fp", 1, "test", ok_env);
    let req = HierarchicalAnalysisRequest {
        operation_id: "op-fp-check".to_string(),
        model_id: "m-local".to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions::default(),
        limits: ext_limits,
        policy_inputs: EffectivePolicyInputs::default(),
    };

    // Fail on Stage-A chunk #1 (index 1); chunk #0 (4 slots for small/unknown model) persists!
    let prov1 = MultiStageMockProvider::new("m-local", Some(1));
    let svc1 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov1.clone(),
        ResourceMonitor::new(NormalProbe),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let res1 = svc1
        .execute_with_approval(
            &dir,
            &req,
            Some(&ok_appr),
            &ExecutionControls::new(),
            fixed_time(),
        )
        .await;
    assert_eq!(res1.final_state, OperationState::Failed);
    assert!(res1.checkpoint_retained);

    // Mutate only unit_plan_fingerprint -> resume must fail with 0 calls and retain checkpoint.
    let store = CheckpointStore::new(&cp_dir);
    let mut cp = store.load("op-fp-check").unwrap();
    let saved_fp = cp
        .execution_metadata
        .unit_plan_fingerprint
        .clone()
        .expect("saved checkpoint must persist unit_plan_fingerprint");
    assert!(!saved_fp.is_empty());
    assert!(!fp.is_empty());
    assert_eq!(
        cp.execution_metadata.completed_synthesis_by_slot_id.len(),
        4
    );
    let mut tampered = cp.clone();
    tampered.execution_metadata.unit_plan_fingerprint = Some("stale-plan-fp-000".to_string());
    store.save(&tampered).unwrap();

    let prov_tampered = MultiStageMockProvider::new("m-local", None);
    let svc_tampered = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov_tampered.clone(),
        ResourceMonitor::new(NormalProbe),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let res_tampered = svc_tampered
        .execute_resume_with_approval(&dir, &req, None, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(res_tampered.final_state, OperationState::Failed);
    assert_eq!(
        res_tampered.failure_kind,
        Some(ExecutionFailureKind::CheckpointError)
    );
    assert_eq!(prov_tampered.calls.lock().unwrap().len(), 0);
    assert!(store.path_for("op-fp-check").unwrap().exists());

    // Restore valid checkpoint -> resume skips all 10 analysis units AND completed Stage-A chunk #0!
    cp.execution_metadata.unit_plan_fingerprint = Some(saved_fp);
    store.save(&cp).unwrap();

    let prov2 = MultiStageMockProvider::new("m-local", None);
    let svc2 = HierarchicalAnalysisService::new(
        SubprocessGitBackend,
        prov2.clone(),
        ResourceMonitor::new(NormalProbe),
        Some(CheckpointStore::new(&cp_dir)),
    );
    let res2 = svc2
        .execute_resume_with_approval(&dir, &req, None, &ExecutionControls::new(), fixed_time())
        .await;
    assert_eq!(
        res2.final_state,
        OperationState::Completed,
        "err={:?}",
        res2.failure_message
    );
    assert_eq!(res2.reused_units_from_checkpoint, 10);
    assert_eq!(res2.newly_executed_units, 0);
    let run2_calls = prov2.calls.lock().unwrap().clone();
    // 10 slots at chunk size 4 => chunk #0 (4 done), remaining chunk #1 (4) + chunk #2 (2) + Stage-B header (1) = 3 calls.
    assert_eq!(run2_calls.len(), 3, "got {}", run2_calls.len());
    assert!(run2_calls[0].is_group_synth);
    assert_eq!(run2_calls[0].slot_ids.len(), 4);
    assert!(run2_calls[1].is_group_synth);
    assert_eq!(run2_calls[1].slot_ids.len(), 2);
    assert!(run2_calls[2].is_header_synth);
    assert!(!run2_calls[2].has_bullet_texts_schema);
    assert!(run2_calls[2].max_output_tokens.unwrap_or(9999) <= 384);
    assert!(res2.total_input_tokens >= res1.total_input_tokens + 1_200);
    assert!(res2.total_output_tokens >= res1.total_output_tokens + 180);

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&cp_dir);
}
