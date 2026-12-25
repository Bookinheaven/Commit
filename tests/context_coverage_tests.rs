//! M4.4.1 large-change regression tests reproducing the 47-file / oversized-hunk failure mode.

use commit::analysis::analyze_staged_changes;
use commit::context::{
    ApproxCharsPerTokenEstimator, DecisionOutcome, ExclusionReason, PreliminaryBudget,
    TokenEstimator, canonical_path_id, compile_context_with_default_estimator,
    render_context_package,
};
use commit::diff::parse_snapshot_diff;
use commit::generation::{
    CommitConventionRules, GenerationOptions, build_generation_prompt,
    estimate_prompt_envelope_tokens,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::routing::TaskPurpose;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m4_4_1_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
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

#[test]
fn test_large_47_file_change_preserves_coverage_diversity_ast_and_full_budget() {
    let dir = make_temp_dir("large_47");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);

    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(dir.join("Cargo.lock"), "# lockfile v1\n").unwrap();
    fs::create_dir_all(dir.join("src/legacy")).unwrap();
    fs::write(
        dir.join("src/legacy/old_api.rs"),
        "pub fn deprecated_entry(x: i32) -> i32 { x }\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("src/rename_dir")).unwrap();
    fs::write(
        dir.join("src/rename_dir/before_rename.rs"),
        "pub fn stable_helper(v: i32) -> i32 { v * 2 }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "initial"]);

    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.2.0\"\n[dependencies]\nserde = \"1\"\n",
    )
    .unwrap();
    let lock_body: String = (0..300)
        .map(|i| format!("name = \"dep-{i}\"\nversion = \"1.0.{i}\"\n"))
        .collect();
    fs::write(dir.join("Cargo.lock"), lock_body).unwrap();
    let readme: String = (0..200)
        .map(|i| format!("Documentation line {i} explaining installation.\n"))
        .collect();
    fs::write(dir.join("README.md"), readme).unwrap();

    fs::remove_file(dir.join("src/legacy/old_api.rs")).unwrap();
    fs::remove_file(dir.join("src/rename_dir/before_rename.rs")).unwrap();
    fs::write(
        dir.join("src/rename_dir/after_rename.rs"),
        "pub fn stable_helper(v: i32) -> i32 { v * 3 }\n",
    )
    .unwrap();

    fs::create_dir_all(dir.join("src/app")).unwrap();
    let huge_src: String = (0..750)
        .map(|i| format!("pub fn app_fn_{i}(x: i32) -> i32 {{ x + {i} }}\n"))
        .collect();
    fs::write(dir.join("src/app/mod.rs"), huge_src).unwrap();

    let dirs = [
        "src/auth",
        "src/billing",
        "src/config",
        "src/engine",
        "src/net",
        "src/policy",
        "src/storage",
        "src/ui",
    ];
    for d in dirs {
        fs::create_dir_all(dir.join(d)).unwrap();
        for idx in 0..4 {
            let body = format!(
                "use crate::config::settings;\npub fn handle_{idx}(v: i32) -> i32 {{ v + {idx} }}\n"
            );
            fs::write(dir.join(format!("{d}/mod_{idx}.rs")), body).unwrap();
        }
        fs::write(
            dir.join(format!("{d}/core.rs")),
            "pub fn execute_core(n: i32) -> i32 { n * 2 }\n",
        )
        .unwrap();
    }
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("tests/core_tests.rs"),
        "use demo::core::execute_core;\n#[test]\nfn verifies_core() { assert_eq!(execute_core(2), 4); }\n",
    )
    .unwrap();

    run_git(&dir, &["add", "-A"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);

    assert!(snap.manifest.entries.len() >= 45);

    let rules = CommitConventionRules::default();
    let options = GenerationOptions::default();
    let envelope = estimate_prompt_envelope_tokens(&rules, &options, snap.manifest.entries.len());
    let budget = PreliminaryBudget::new(6_144, 24_576)
        .with_reservations(384, 384)
        .with_prompt_envelope(envelope)
        .with_limits(Some(16), Some(64));

    let pkg1 = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();
    let pkg2 = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    let est = ApproxCharsPerTokenEstimator::default();
    let r1 = render_context_package(&pkg1, &est);
    let r2 = render_context_package(&pkg2, &est);
    assert_eq!(r1.text, r2.text);

    assert!(pkg1.stats.selected_file_count >= 8);
    let app_file = pkg1
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/app/mod.rs");
    if let Some(af) = app_file {
        assert!(af.hunks[0].is_partial);
        assert!(af.hunks[0].included_line_count < 200);
    }

    assert_eq!(
        pkg1.manifest_summary.entries.len(),
        snap.manifest.entries.len()
    );
    assert!(
        pkg1.manifest_summary
            .entries
            .iter()
            .filter(|e| e.language.as_str() == "rust")
            .all(|e| e.changed_symbol_count > 0 && !e.top_changed_symbols.is_empty())
    );

    assert!(pkg1.stats.selected_symbols > 0);

    let distinct_dirs: BTreeSet<String> = pkg1
        .selected_files
        .iter()
        .map(|f| {
            let s = f.file_path.display_lossy();
            s.rsplit_once('/')
                .map(|(d, _)| d.to_string())
                .unwrap_or_else(|| "<root>".to_string())
        })
        .collect();
    assert!(
        distinct_dirs.len() >= 6,
        "expected >=6 dirs, got {distinct_dirs:?}"
    );

    assert!(
        pkg1.selected_files
            .iter()
            .any(|f| f.file_path.as_bytes() == b"src/legacy/old_api.rs")
    );
    let renamed = pkg1
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/rename_dir/after_rename.rs");
    if let Some(ren) = renamed {
        assert_eq!(
            ren.old_path.as_ref().map(|p| p.as_bytes()),
            Some(b"src/rename_dir/before_rename.rs".as_slice())
        );
    }

    assert!(pkg1.evidence_decisions.iter().any(|d| {
        d.outcome == DecisionOutcome::Omitted
            && matches!(
                d.exclusion_reason,
                Some(
                    ExclusionReason::MaxSelectedFilesLimit
                        | ExclusionReason::BudgetTokenLimit
                        | ExclusionReason::BudgetByteLimit
                )
            )
    }));

    let built =
        build_generation_prompt(&pkg1, TaskPurpose::PrimaryGenerator, &rules, &options, &[]);
    for entry in &pkg1.manifest_summary.entries {
        let id = format!("file:{}", canonical_path_id(&entry.path));
        assert!(built.evidence_catalog.lookup(&id).is_some(), "missing {id}");
    }

    let full_est =
        est.estimate_text(&built.system_message) + est.estimate_text(&built.user_message);
    assert!(
        full_est <= 5_376,
        "full prompt est ({full_est}) exceeded Balanced input allowance (5376)"
    );

    for diag in &pkg1.diagnostics {
        assert!(!diag.message.contains("pub fn app_fn_"));
    }

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn test_non_utf8_paths_have_unique_catalog_ids_across_manifest() {
    use commit::generation::EvidenceCatalog;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = make_temp_dir("non_utf8_cat");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    fs::write(dir.join(OsStr::from_bytes(b"a_\xff.rs")), "pub fn a() {}\n").unwrap();
    fs::write(dir.join(OsStr::from_bytes(b"a_\xfe.rs")), "pub fn b() {}\n").unwrap();
    run_git(&dir, &["add", "."]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(&dir).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);
    let pkg = compile_context_with_default_estimator(
        &snap,
        &diff,
        &analysis,
        &PreliminaryBudget::new(4000, 16_000),
    )
    .unwrap();
    let cat = EvidenceCatalog::from_context_package(&pkg);
    let file_ids: Vec<&str> = cat.ids().filter(|id| id.starts_with("file:")).collect();
    assert_eq!(file_ids.len(), 2);
    assert_ne!(file_ids[0], file_ids[1]);

    let _ = fs::remove_dir_all(&dir);
}

#[path = "common/mod.rs"]
mod common;

#[test]
fn ds09_deletion_compaction_and_hierarchical_units_fit_without_raising_limits() {
    use commit::generation::{
        CommitConventionRules, GenerationOptions, build_generation_prompt,
        estimate_prompt_envelope_tokens,
    };
    use commit::hierarchical::{
        HierarchicalBudgetLimits, ProcessingStrategy, build_analysis_unit_plan, build_dry_run_plan,
    };
    use commit::policy::{ResourcePressureLevel, ResourceProfile};
    use commit::routing::TaskPurpose;

    let repo = common::TempRepo::ds09_deletion_heavy();
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);
    assert_eq!(snap.manifest.entries.len(), 152);

    for (profile, max_in, out_res, margin, max_bytes) in [
        (ResourceProfile::Simple, 3_072, 256, 256, 12_288),
        (ResourceProfile::Balanced, 6_144, 384, 384, 24_576),
        (ResourceProfile::Quality, 8_192, 512, 512, 32_768),
    ] {
        let opts = GenerationOptions::default();
        let env_tokens = estimate_prompt_envelope_tokens(
            &CommitConventionRules::default(),
            &opts,
            snap.manifest.entries.len(),
        );
        let budget = PreliminaryBudget::new(max_in, max_bytes)
            .with_reservations(out_res, margin)
            .with_prompt_envelope(env_tokens);
        let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
            .unwrap_or_else(|e| panic!("DS-09 should fit under {profile:?}: {e}"));

        let rendered = render_context_package(&pkg, &ApproxCharsPerTokenEstimator::default());
        assert!(rendered.text.contains("STAGED MANIFEST (152 files"));
        assert!(
            rendered
                .text
                .contains("DELETE-ONLY [dir summary] legacy/ (150 files REMOVED across 10 subdirs")
        );
        assert!(rendered.text.contains("README.md"));
        assert!(rendered.text.contains("src/index.py"));

        let built = build_generation_prompt(
            &pkg,
            TaskPurpose::PrimaryGenerator,
            &CommitConventionRules::default(),
            &opts,
            &[],
        );
        assert!(
            built
                .user_message
                .contains("summary-only manifest file IDs omitted")
        );

        let h_limits = HierarchicalBudgetLimits::for_profile(profile);
        let unit_plan = build_analysis_unit_plan(&snap, &diff, &analysis, &h_limits);
        assert_eq!(unit_plan.units.len(), 3);
        let total_files_accounted: usize = unit_plan.units.iter().map(|u| u.files.len()).sum();
        assert_eq!(total_files_accounted, 152);
        assert!(unit_plan.units.len() <= h_limits.max_analysis_units);

        let dry = build_dry_run_plan(
            &unit_plan,
            &h_limits,
            ResourcePressureLevel::Normal,
            max_in,
            pkg.cost.estimated_input_tokens + env_tokens,
        );
        assert_eq!(dry.max_input_tokens, max_in);
        assert_eq!(
            dry.estimated_prompt_tokens,
            pkg.cost.estimated_input_tokens + env_tokens
        );
        assert_eq!(dry.max_analysis_units, h_limits.max_analysis_units);
        if matches!(dry.strategy, ProcessingStrategy::HierarchicalSequential) {
            assert!(dry.known_omissions.is_empty());
        }
    }
}

#[test]
fn sixty_four_file_change_preserves_accounting_and_balances_subsystems() {
    use commit::hierarchical::{
        HierarchicalBudgetLimits, build_analysis_unit_plan, build_dry_run_plan,
        select_units_for_budget,
    };
    use commit::policy::{ResourcePressureLevel, ResourceProfile};
    use std::collections::BTreeSet;

    let repo = common::TempRepo::multi_subsystem_64_files();
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let diff = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &diff);

    assert_eq!(snap.manifest.entries.len(), 64);
    assert!(
        !snap
            .manifest
            .entries
            .iter()
            .any(|e| e.path.display_lossy().contains("UNTRACKED_NOISE"))
    );

    let budget = PreliminaryBudget::new(6_144, 24_576).with_reservations(384, 384);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();
    assert_eq!(pkg.stats.total_manifest_files, 64);
    assert!(pkg.stats.selected_file_count < 64);
    let rendered = render_context_package(&pkg, &ApproxCharsPerTokenEstimator::default());
    assert!(rendered.text.contains("DELETE-ONLY [dir summary] legacy/"));
    assert!(rendered.text.contains("MODULE CHANGE OVERVIEW"));
    assert!(!rendered.text.contains("DO_NOT_ANALYZE_SENTINEL"));

    let limits = HierarchicalBudgetLimits::for_profile(ResourceProfile::Balanced);
    let plan = build_analysis_unit_plan(&snap, &diff, &analysis, &limits);
    let total_assigned: usize = plan.units.iter().map(|u| u.files.len()).sum();
    assert_eq!(total_assigned, 64);

    for u in &plan.units {
        if u.files.len() > 1 {
            assert!(
                !u.label.contains(".rs "),
                "multi-file unit mislabeled after a single file: {}",
                u.label
            );
        }
    }

    let (selected, omitted) = select_units_for_budget(&plan, limits.max_analysis_units);
    assert!(selected.len() <= limits.max_analysis_units);
    assert!(!omitted.is_empty());
    let covered_labels: BTreeSet<String> = selected
        .iter()
        .map(|u| {
            let p = u.files[0].path.display_lossy();
            let mut parts = p.split('/');
            let a = parts.next().unwrap_or("");
            let b = parts.next().unwrap_or("");
            if a == "src" {
                format!("src/{b}")
            } else {
                a.to_string()
            }
        })
        .collect();
    for expected_sub in [
        "src/api",
        "src/auth",
        "src/billing",
        "src/cli",
        "src/storage",
        "src/ui",
        "legacy",
    ] {
        assert!(
            covered_labels.contains(expected_sub),
            "expected subsystem {expected_sub} in selected set, got {covered_labels:?}"
        );
    }

    let dry = build_dry_run_plan(
        &plan,
        &limits,
        ResourcePressureLevel::Normal,
        6_144,
        rendered.estimated_tokens,
    );
    assert_eq!(dry.staged_file_count, 64);
    assert!(!dry.known_omissions.is_empty());
    assert!(
        dry.known_omissions[0].contains("subsystem-balanced selection"),
        "expected transparent balanced-selection note, got {:?}",
        dry.known_omissions
    );
    assert!(backend.verify_snapshot_unchanged(&snap).unwrap());
}
