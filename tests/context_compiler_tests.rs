//! Integration and unit-level tests for M4.4 Context Compiler and Preliminary Budgeting.

use commit::analysis::{
    Confidence, EvidenceCategory, FileRelationship, FileStructuralAnalysis, HunkSymbolAssociation,
    ImportDeclaration, Language, ParserStatus, RelationshipReason, SourceRange, SourceSide,
    StructuralAnalysis, SymbolKind, analyze_staged_changes,
};
use commit::context::{
    ApproxCharsPerTokenEstimator, ContextCompileError, DecisionOutcome, EvidencePriority,
    EvidenceUnitKind, ExclusionReason, PreliminaryBudget, TokenEstimator, compile_context,
    compile_context_with_default_estimator, render_context_package,
};
use commit::diff::{
    DiffEvidenceKind, DiffHunk, DiffLine, DiffLineKind, LineRange, parse_snapshot_diff,
};
use commit::git::{
    FileChange, FileMode, FileStatus, GitBackend, HeadState, ObjectId, RepoPath,
    RepositorySnapshot, SnapshotFingerprint, StagedFileManifest, StagedObjectType,
    SubprocessGitBackend,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn make_temp_repo(prefix: &str) -> PathBuf {
    let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "commit_m4_4_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp repo dir");
    run_git(&dir, &["init", "-b", "main"]);
    run_git(&dir, &["config", "user.name", "Test User"]);
    run_git(&dir, &["config", "user.email", "test@example.com"]);
    run_git(&dir, &["config", "commit.gpgsign", "false"]);
    dir
}

fn cleanup_dir(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn capture_all(
    dir: &Path,
) -> (
    RepositorySnapshot,
    commit::diff::ParsedStagedDiff,
    StructuralAnalysis,
) {
    let backend = SubprocessGitBackend;
    let snapshot = backend.capture_snapshot(dir).expect("capture snapshot");
    let parsed = parse_snapshot_diff(&snapshot).expect("parse diff");
    let analysis = analyze_staged_changes(&backend, &snapshot, &parsed);
    (snapshot, parsed, analysis)
}

#[derive(Debug)]
struct FixedPerWordEstimator;

impl TokenEstimator for FixedPerWordEstimator {
    fn method_name(&self) -> String {
        "custom_whitespace_word_count".to_string()
    }

    fn estimate_text(&self, text: &str) -> u64 {
        text.split_whitespace().count() as u64
    }
}

#[test]
fn test_01_small_change_fits_entirely_within_budget() {
    let dir = make_temp_repo("small_fit");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/math.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(
        dir.join("src/math.rs"),
        "pub fn add(a: i32, b: i32) -> i32 {\n    a.checked_add(b).expect(\"overflow\")\n}\n",
    )
    .unwrap();
    run_git(&dir, &["add", "src/math.rs"]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000).with_reservations(500, 200);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
        .expect("small change fits");

    assert_eq!(pkg.stats.total_manifest_files, 1);
    assert_eq!(pkg.stats.selected_file_count, 1);
    assert_eq!(pkg.stats.complete_hunks, 1);
    assert_eq!(pkg.stats.partial_hunks, 0);
    assert_eq!(pkg.stats.omitted_hunks, 0);
    assert!(pkg.cost.is_within_token_budget);
    assert!(pkg.cost.is_within_byte_budget);
    assert_eq!(pkg.cost.effective_input_token_budget, 3300);
    assert_eq!(pkg.cost.actual_provider_input_tokens, None);
    assert_eq!(pkg.cost.actual_provider_output_tokens, None);

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert_eq!(rendered.byte_len, pkg.cost.estimated_serialized_bytes);
    assert_eq!(rendered.estimated_tokens, pkg.cost.estimated_input_tokens);
    assert!(rendered.text.contains("checked_add"));
    assert!(rendered.text.contains("category: DirectDiff"));
    assert!(rendered.text.contains("category: SyntacticAst"));
    cleanup_dir(&dir);
}

#[test]
fn test_02_large_change_exceeding_budget_omits_explicitly() {
    let dir = make_temp_repo("large_exceed");
    fs::create_dir_all(dir.join("src")).unwrap();
    for i in 0..8 {
        let content: String = (0..30)
            .map(|l| format!("pub fn f_{i}_{l}(x: i32) -> i32 {{ x + {l} }}\n"))
            .collect();
        fs::write(dir.join(format!("src/mod_{i}.rs")), content).unwrap();
    }
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    for i in 0..8 {
        let content: String = (0..30)
            .map(|l| format!("pub fn f_{i}_{l}(x: i32) -> i32 {{ x + {} }}\n", l + 100))
            .collect();
        fs::write(dir.join(format!("src/mod_{i}.rs")), content).unwrap();
    }
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(800, 2_200).with_reservations(100, 50);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
        .expect("compiles subset within budget");

    // Manifest ALWAYS retains all 8 staged files.
    assert_eq!(pkg.manifest_summary.total_files, 8);
    assert!(pkg.stats.omitted_hunks > 0 || pkg.stats.partial_hunks > 0);
    assert!(pkg.stats.selected_file_count < 8);
    assert!(
        pkg.manifest_summary
            .entries
            .iter()
            .any(|e| !e.detailed_evidence_included)
    );
    assert!(pkg.evidence_decisions.iter().any(|d| {
        d.outcome == DecisionOutcome::Omitted
            && matches!(
                d.exclusion_reason,
                Some(ExclusionReason::BudgetByteLimit | ExclusionReason::BudgetTokenLimit)
            )
    }));

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert!(rendered.byte_len <= budget.max_serialized_bytes);
    assert!(rendered.estimated_tokens <= budget.available_input_tokens());
    cleanup_dir(&dir);
}

#[test]
fn test_03_priority_direct_diff_beats_heuristic_evidence() {
    let dir = make_temp_repo("priority_order");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/auth.rs"),
        "pub fn verify_token(tok: &str) -> bool { !tok.is_empty() }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/auth_test.rs"),
        "use crate::auth::verify_token;\npub fn run() { assert!(verify_token(\"a\")); }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(
        dir.join("src/auth.rs"),
        "pub fn verify_token(tok: &str) -> bool { tok.len() >= 8 }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/auth_test.rs"),
        "use crate::auth::verify_token;\npub fn run() { assert!(verify_token(\"abcdefgh\")); }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    // Unit cap allows only the 2 direct diff hunks, dropping lower-priority heuristic relationships.
    let budget = PreliminaryBudget::new(4000, 16_000).with_limits(None, Some(2));
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
        .expect("direct hunks should fit within max_evidence_units=2");

    assert_eq!(pkg.stats.complete_hunks, 2);
    assert_eq!(pkg.stats.selected_relationships, 0);
    assert!(pkg.stats.omitted_relationships > 0);
    assert!(pkg.evidence_decisions.iter().any(|d| {
        d.unit_kind == EvidenceUnitKind::DiffHunk
            && d.priority == EvidencePriority::DirectStagedPrimary
            && d.outcome == DecisionOutcome::Included
    }));
    assert!(pkg.evidence_decisions.iter().any(|d| {
        d.unit_kind == EvidenceUnitKind::FileRelationship
            && d.evidence_category == EvidenceCategory::HeuristicGrouping
            && d.outcome == DecisionOutcome::Omitted
    }));
    cleanup_dir(&dir);
}

#[test]
fn test_04_changed_symbol_selection_excludes_untouched_symbols() {
    let dir = make_temp_repo("changed_symbols");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "\
pub fn untouched_alpha() -> i32 { 1 }

pub fn line_sep_1() {}
pub fn line_sep_2() {}
pub fn line_sep_3() {}
pub fn line_sep_4() {}
pub fn line_sep_5() {}

pub fn target_beta(x: i32) -> i32 {
    x + 1
}
",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(
        dir.join("src/lib.rs"),
        "\
pub fn untouched_alpha() -> i32 { 1 }

pub fn line_sep_1() {}
pub fn line_sep_2() {}
pub fn line_sep_3() {}
pub fn line_sep_4() {}
pub fn line_sep_5() {}

pub fn target_beta(x: i32) -> i32 {
    x + 2
}
",
    )
    .unwrap();
    run_git(&dir, &["add", "src/lib.rs"]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    let file = &pkg.selected_files[0];
    assert!(file.symbols.iter().any(|s| s.name == "target_beta"));
    assert!(!file.symbols.iter().any(|s| s.name == "untouched_alpha"));
    assert!(
        file.symbols
            .iter()
            .all(|s| s.evidence_category == EvidenceCategory::SyntacticAst)
    );
    assert!(
        file.symbols
            .iter()
            .all(|s| s.snapshot_fingerprint == snap.fingerprint)
    );
    cleanup_dir(&dir);
}

#[test]
fn test_05_relevant_import_and_test_relationships_selected() {
    let dir = make_temp_repo("import_and_test");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("src/billing.rs"),
        "pub fn charge(cents: u64) -> u64 { cents }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/checkout.rs"),
        "use crate::billing::charge;\npub fn pay(c: u64) -> u64 { charge(c) }\n",
    )
    .unwrap();
    fs::write(
        dir.join("tests/billing_test.rs"),
        "pub fn test_charge() { assert_eq!(1, 1); }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(
        dir.join("src/billing.rs"),
        "pub fn charge(cents: u64) -> u64 { cents + 1 }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/checkout.rs"),
        "use crate::billing::charge;\npub fn pay(c: u64) -> u64 { charge(c + 1) }\n",
    )
    .unwrap();
    fs::write(
        dir.join("tests/billing_test.rs"),
        "pub fn test_charge() { assert_eq!(2, 2); }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(6000, 24_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    let all_rels: Vec<_> = pkg
        .selected_groups
        .iter()
        .flat_map(|g| g.relationships.iter())
        .collect();
    assert!(
        all_rels
            .iter()
            .any(|r| r.reason == RelationshipReason::ImportDependency)
    );
    assert!(
        all_rels
            .iter()
            .any(|r| r.reason == RelationshipReason::TestImplementationPair)
    );
    assert!(
        all_rels
            .iter()
            .all(|r| r.evidence_category == EvidenceCategory::HeuristicGrouping)
    );

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert!(rendered.text.contains("NOT compiler-verified"));
    assert!(rendered.text.contains("import_dependency"));
    assert!(rendered.text.contains("test_implementation_pair"));
    cleanup_dir(&dir);
}

#[test]
fn test_06_unrelated_change_groups_remain_separate() {
    let dir = make_temp_repo("unrelated_groups");
    fs::create_dir_all(dir.join("alpha")).unwrap();
    fs::create_dir_all(dir.join("zeta")).unwrap();
    fs::write(
        dir.join("alpha/parser.py"),
        "def parse_alpha(s):\n    return s\n",
    )
    .unwrap();
    fs::write(
        dir.join("zeta/metrics.py"),
        "def count_zeta(n):\n    return n\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(
        dir.join("alpha/parser.py"),
        "def parse_alpha(s):\n    return s.strip()\n",
    )
    .unwrap();
    fs::write(
        dir.join("zeta/metrics.py"),
        "def count_zeta(n):\n    return n + 1\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    assert_eq!(pkg.selected_groups.len(), 2);
    assert_ne!(
        pkg.selected_groups[0].group_id,
        pkg.selected_groups[1].group_id
    );
    assert_eq!(pkg.selected_groups[0].files.len(), 1);
    assert_eq!(pkg.selected_groups[1].files.len(), 1);
    cleanup_dir(&dir);
}

#[test]
fn test_07_binary_and_unsupported_language_handling() {
    let dir = make_temp_repo("binary_unsupported");
    fs::write(dir.join("notes.xyz"), "hello v1\n").unwrap();
    fs::write(dir.join("blob.bin"), [0u8, 1, 2, 0xff, 0xfe, 0, 42]).unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::write(dir.join("notes.xyz"), "hello v2\n").unwrap();
    fs::write(dir.join("blob.bin"), [0u8, 9, 8, 0xff, 0x00, 0, 99]).unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    assert_eq!(pkg.manifest_summary.binary_count, 1);
    assert_eq!(pkg.manifest_summary.unsupported_language_count, 1);
    let bin = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"blob.bin")
        .expect("binary file metadata present");
    assert_eq!(bin.object_type, StagedObjectType::BinaryFile);
    assert_eq!(bin.evidence_kind, DiffEvidenceKind::BinaryMetadata);
    assert!(bin.hunks.is_empty());
    assert!(bin.symbols.is_empty());

    let unsup = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"notes.xyz")
        .expect("unsupported file present");
    assert_eq!(unsup.language, Language::Unsupported);
    assert_eq!(unsup.hunks.len(), 1);
    assert!(
        pkg.diagnostics
            .iter()
            .any(|d| d.code == "binary_file_metadata_only")
    );
    assert!(
        pkg.diagnostics
            .iter()
            .any(|d| d.code == "unsupported_language_diff_only")
    );
    cleanup_dir(&dir);
}

#[test]
fn test_08_empty_staged_diff() {
    let dir = make_temp_repo("empty_diff");
    fs::write(dir.join("README.md"), "init\n").unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(2000, 8000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
        .expect("empty staged diff produces empty package with diagnostic");

    assert_eq!(pkg.manifest_summary.total_files, 0);
    assert_eq!(pkg.selected_files.len(), 0);
    assert_eq!(pkg.selected_groups.len(), 0);
    assert!(
        pkg.diagnostics
            .iter()
            .any(|d| d.code == "empty_staged_diff")
    );
    assert!(pkg.cost.is_within_byte_budget);
    assert!(pkg.cost.is_within_token_budget);
    cleanup_dir(&dir);
}

#[test]
fn test_09_zero_and_negative_insufficient_budget_rejected() {
    let dir = make_temp_repo("zero_budget");
    fs::write(dir.join("a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);

    let zero_tokens = PreliminaryBudget::new(0, 4096);
    assert!(matches!(
        compile_context_with_default_estimator(&snap, &diff, &analysis, &zero_tokens),
        Err(ContextCompileError::InsufficientBudget { .. })
    ));

    let zero_bytes = PreliminaryBudget::new(4000, 0);
    assert!(matches!(
        compile_context_with_default_estimator(&snap, &diff, &analysis, &zero_bytes),
        Err(ContextCompileError::InsufficientBudget { .. })
    ));

    // Reservations exceed ceiling (500 - 400 - 200 = -100): must NOT manufacture capacity.
    let negative = PreliminaryBudget::new(500, 4096).with_reservations(400, 200);
    assert_eq!(negative.raw_available_input_tokens(), -100);
    assert_eq!(negative.available_input_tokens(), 0);
    assert!(matches!(
        compile_context_with_default_estimator(&snap, &diff, &analysis, &negative),
        Err(ContextCompileError::InsufficientBudget { .. })
    ));

    // Tiny positive budget unable to hold even base manifest envelope.
    let tiny = PreliminaryBudget::new(10, 40);
    assert!(matches!(
        compile_context_with_default_estimator(&snap, &diff, &analysis, &tiny),
        Err(ContextCompileError::InsufficientBudget { .. })
    ));
    cleanup_dir(&dir);
}

#[test]
fn test_10_and_11_oversized_hunk_partial_ranges_and_omission_reporting() {
    let dir = make_temp_repo("oversized_hunk");
    let orig: String = (0..80)
        .map(|i| format!("let v_{i} = {i}; // original line content padding for sizing\n"))
        .collect();
    fs::write(dir.join("big.rs"), orig).unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    // Keep first 3 lines unchanged so leading context exists, modify next 74 lines.
    let mut updated = String::new();
    for i in 0..3 {
        updated.push_str(&format!(
            "let v_{i} = {i}; // original line content padding for sizing\n"
        ));
    }
    for i in 3..80 {
        updated.push_str(&format!(
            "let v_{i} = {}; // modified line content padding for sizing\n",
            i + 1000
        ));
    }
    fs::write(dir.join("big.rs"), updated).unwrap();
    run_git(&dir, &["add", "big.rs"]);

    let (snap, diff, analysis) = capture_all(&dir);
    // Budget large enough for header + partial hunk slice, far smaller than full 80-line hunk.
    let budget = PreliminaryBudget::new(600, 1_400);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget)
        .expect("oversized hunk should compile as explicit partial hunk");

    assert_eq!(pkg.stats.partial_hunks, 1);
    assert_eq!(pkg.stats.complete_hunks, 0);
    let hunk = &pkg.selected_files[0].hunks[0];
    assert!(hunk.is_partial);
    assert!(hunk.included_line_count > 0);
    assert!(hunk.included_line_count < hunk.original_line_count);
    assert!(!hunk.omitted_ranges.is_empty());
    // Original range must be preserved alongside smaller included range.
    assert!(hunk.included_old_range.count <= hunk.original_old_range.count);
    assert!(hunk.included_new_range.count <= hunk.original_new_range.count);
    // Every decision reflects IncludedPartial, never silently Included.
    assert!(pkg.evidence_decisions.iter().any(|d| {
        d.unit_kind == EvidenceUnitKind::DiffHunk && d.outcome == DecisionOutcome::IncludedPartial
    }));
    assert!(pkg.diagnostics.iter().any(|d| d.code == "partial_hunk"));

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert!(rendered.text.contains("PARTIAL HUNK #0"));
    assert!(rendered.text.contains("omitted:"));
    assert!(rendered.byte_len <= budget.max_serialized_bytes);
    assert!(rendered.estimated_tokens <= budget.available_input_tokens());
    cleanup_dir(&dir);
}

#[test]
fn test_12_evidence_provenance_preserved_on_rename_and_modify() {
    let dir = make_temp_repo("provenance");
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/old_name.rs"),
        "pub fn greet(name: &str) -> String {\n    let prefix = \"hi\";\n    let sep = \", \";\n    format!(\"{prefix}{sep}{name}\")\n}\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);
    run_git(&dir, &["commit", "-m", "init"]);

    fs::rename(dir.join("src/old_name.rs"), dir.join("src/new_name.rs")).unwrap();
    fs::write(
        dir.join("src/new_name.rs"),
        "pub fn greet(name: &str) -> String {\n    let prefix = \"hello\";\n    let sep = \", \";\n    format!(\"{prefix}{sep}{name}\")\n}\n",
    )
    .unwrap();
    run_git(&dir, &["add", "-A"]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    let file = &pkg.selected_files[0];
    assert_eq!(file.file_path.as_bytes(), b"src/new_name.rs");
    assert_eq!(
        file.old_path.as_ref().map(|p| p.as_bytes()),
        Some(b"src/old_name.rs".as_slice())
    );
    assert!(file.old_blob_oid.is_some());
    assert!(file.new_blob_oid.is_some());
    assert_eq!(file.hunks[0].snapshot_fingerprint, snap.fingerprint);
    assert_eq!(
        file.hunks[0].evidence_category,
        EvidenceCategory::DirectDiff
    );

    assert!(file.symbols.iter().any(|s| s.side == SourceSide::Old));
    assert!(file.symbols.iter().any(|s| s.side == SourceSide::New));
    for sym in &file.symbols {
        assert_eq!(sym.snapshot_fingerprint, snap.fingerprint);
        assert_eq!(sym.evidence_category, EvidenceCategory::SyntacticAst);
        match sym.side {
            SourceSide::Old => assert_eq!(Some(&sym.blob_oid), file.old_blob_oid.as_ref()),
            SourceSide::New => assert_eq!(Some(&sym.blob_oid), file.new_blob_oid.as_ref()),
        }
    }
    cleanup_dir(&dir);
}

#[test]
fn test_13_duplicate_evidence_eliminated() {
    let fp = SnapshotFingerprint::new("deadbeef".repeat(5));
    let oid = ObjectId::from_raw(&"1234abcd".repeat(5)).unwrap();
    let path_a = RepoPath::from_bytes(b"src/a.rs".to_vec());
    let path_b = RepoPath::from_bytes(b"src/b.rs".to_vec());
    let range = SourceRange {
        start_line: 1,
        end_line: 5,
        start_byte: 0,
        end_byte: 40,
    };

    let change_a = FileChange {
        path: path_a.clone(),
        old_path: None,
        status: FileStatus::Added,
        old_mode: FileMode::Absent,
        new_mode: FileMode::Regular,
        old_oid: None,
        new_oid: Some(oid.clone()),
        object_type: StagedObjectType::RegularFile,
        additions: Some(2),
        deletions: Some(0),
    };
    let snap = RepositorySnapshot {
        repo_root: PathBuf::from("/tmp/fake"),
        git_dir: PathBuf::from("/tmp/fake/.git"),
        head_state: HeadState::Unborn {
            branch_ref: "refs/heads/main".to_string(),
        },
        manifest: StagedFileManifest {
            entries: vec![change_a.clone()],
            total_additions: 2,
            total_deletions: 0,
        },
        staged_diff: commit::diff::DiffStorage::InMemory(Vec::new()),
        fingerprint: fp.clone(),
    };
    let parsed_diff = commit::diff::ParsedStagedDiff {
        snapshot_fingerprint: fp.clone(),
        files: vec![commit::diff::ParsedFileDiff {
            change: change_a,
            provenance: commit::diff::DiffProvenance {
                snapshot_fingerprint: fp.clone(),
                file_path: path_a.clone(),
                file_status: FileStatus::Added,
                evidence_kind: DiffEvidenceKind::TextHunks,
            },
            raw_header: Vec::new(),
            hunks: vec![DiffHunk {
                header: b"@@ -0,0 +1,2 @@".to_vec(),
                old_range: LineRange { start: 0, count: 0 },
                new_range: LineRange { start: 1, count: 2 },
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Added,
                        bytes: b"pub fn dup_fn() {}\n".to_vec(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Added,
                        bytes: b"pub fn other() {}\n".to_vec(),
                    },
                ],
                provenance: commit::diff::HunkProvenance {
                    snapshot_fingerprint: fp.clone(),
                    file_path: path_a.clone(),
                    hunk_index: 0,
                    old_range: LineRange { start: 0, count: 0 },
                    new_range: LineRange { start: 1, count: 2 },
                },
            }],
            has_no_newline_marker: false,
        }],
        total_hunks: 1,
        is_spooled: false,
        raw_byte_len: 36,
    };

    let assoc = HunkSymbolAssociation {
        file_path: path_a.clone(),
        hunk_index: 0,
        side: SourceSide::New,
        blob_oid: oid.clone(),
        symbol_name: "dup_fn".to_string(),
        symbol_kind: SymbolKind::Function,
        parent: None,
        symbol_range: range,
        matched_lines: vec![1],
        evidence_category: EvidenceCategory::SyntacticAst,
    };
    let imp = ImportDeclaration {
        file_path: path_a.clone(),
        side: SourceSide::New,
        blob_oid: oid.clone(),
        module_path: "std::io".to_string(),
        imported_names: vec!["Read".to_string()],
        raw_statement: "use std::io::Read;".to_string(),
        range,
        evidence_category: EvidenceCategory::SyntacticAst,
    };
    let rel = FileRelationship {
        file_a: path_a.clone(),
        file_b: path_b.clone(),
        reason: RelationshipReason::ImportDependency,
        evidence: vec!["a imports b".to_string()],
        confidence: Confidence::High,
        evidence_category: EvidenceCategory::HeuristicGrouping,
    };
    let analysis = StructuralAnalysis {
        snapshot_fingerprint: fp.clone(),
        files: vec![FileStructuralAnalysis {
            file_path: path_a,
            old_path: None,
            status: FileStatus::Added,
            object_type: StagedObjectType::RegularFile,
            language: Language::Rust,
            parser_status: ParserStatus::Parsed,
            old_blob_oid: None,
            new_blob_oid: Some(oid),
            symbols: Vec::new(),
            imports: vec![imp.clone(), imp],
            hunk_associations: vec![assoc.clone(), assoc],
            diagnostics: Vec::new(),
            hunk_count: 1,
        }],
        groups: Vec::new(),
        all_relationships: vec![rel.clone(), rel],
        direct_diff_file_count: 1,
        ast_parsed_file_count: 1,
        unsupported_file_count: 0,
    };

    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg =
        compile_context_with_default_estimator(&snap, &parsed_diff, &analysis, &budget).unwrap();
    assert_eq!(pkg.stats.duplicate_units_eliminated, 3);
    assert_eq!(pkg.stats.selected_symbols, 1);
    assert_eq!(pkg.stats.selected_imports, 1);
    assert_eq!(pkg.stats.selected_relationships, 1);
    assert_eq!(
        pkg.evidence_decisions
            .iter()
            .filter(|d| d.exclusion_reason == Some(ExclusionReason::DuplicateEvidence))
            .count(),
        3
    );
}

#[test]
fn test_14_and_15_deterministic_output_and_stable_tie_breaking() {
    let dir = make_temp_repo("deterministic");
    for name in ["c.rs", "a.rs", "b.rs"] {
        fs::write(
            dir.join(name),
            format!("pub fn fn_{}() -> i32 {{ 1 }}\n", &name[..1]),
        )
        .unwrap();
    }
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let est = ApproxCharsPerTokenEstimator::default();

    let pkg1 = compile_context(&snap, &diff, &analysis, &budget, &est).unwrap();
    let pkg2 = compile_context(&snap, &diff, &analysis, &budget, &est).unwrap();
    assert_eq!(pkg1, pkg2);
    assert_eq!(
        render_context_package(&pkg1, &est),
        render_context_package(&pkg2, &est)
    );

    // Stable tie-breaking orders files lexicographically by raw path bytes.
    let paths: Vec<&[u8]> = pkg1
        .selected_files
        .iter()
        .map(|f| f.file_path.as_bytes())
        .collect();
    assert_eq!(paths, vec![b"a.rs".as_slice(), b"b.rs", b"c.rs"]);
    cleanup_dir(&dir);
}

#[test]
fn test_16_maximum_serialized_bytes_strictly_enforced() {
    let dir = make_temp_repo("max_bytes");
    fs::write(
        dir.join("one.rs"),
        "pub fn one() { let x = 1; let y = 2; }\n",
    )
    .unwrap();
    fs::write(
        dir.join("two.rs"),
        "pub fn two() { let a = 3; let b = 4; }\n",
    )
    .unwrap();
    fs::write(
        dir.join("three.rs"),
        "pub fn three() { let m = 5; let n = 6; }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let est = ApproxCharsPerTokenEstimator::default();

    for max_bytes in [800usize, 1000, 1200, 1500, 2000] {
        let budget = PreliminaryBudget::new(100_000, max_bytes);
        if let Ok(pkg) = compile_context(&snap, &diff, &analysis, &budget, &est) {
            let rendered = render_context_package(&pkg, &est);
            assert!(
                rendered.byte_len <= max_bytes,
                "rendered byte_len {} exceeded max_bytes {}",
                rendered.byte_len,
                max_bytes
            );
            assert_eq!(rendered.byte_len, pkg.cost.estimated_serialized_bytes);
            assert!(pkg.cost.is_within_byte_budget);
        }
    }
    cleanup_dir(&dir);
}

#[test]
fn test_17_approximate_token_estimator_and_declared_method() {
    let dir = make_temp_repo("estimator");
    fs::write(
        dir.join("sample.rs"),
        "pub fn hello_world() -> &'static str { \"ok\" }\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);

    let default_est = ApproxCharsPerTokenEstimator::default();
    let pkg_default = compile_context(&snap, &diff, &analysis, &budget, &default_est).unwrap();
    assert_eq!(
        pkg_default.cost.estimation_method,
        "approx_chars_ceil_div_3"
    );
    assert_eq!(pkg_default.cost.actual_provider_input_tokens, None);

    let custom_est = FixedPerWordEstimator;
    let pkg_custom = compile_context(&snap, &diff, &analysis, &budget, &custom_est).unwrap();
    assert_eq!(
        pkg_custom.cost.estimation_method,
        "custom_whitespace_word_count"
    );
    assert_ne!(
        pkg_default.cost.estimated_input_tokens,
        pkg_custom.cost.estimated_input_tokens
    );
    cleanup_dir(&dir);
}

#[test]
fn test_18_snapshot_identity_preserved_and_mismatch_rejected() {
    let dir = make_temp_repo("snapshot_id");
    fs::write(dir.join("x.rs"), "pub fn x() {}\n").unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, mut analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();
    assert_eq!(pkg.snapshot_identity.fingerprint, snap.fingerprint);
    assert_eq!(pkg.snapshot_identity.repo_root, snap.repo_root);

    analysis.snapshot_fingerprint = SnapshotFingerprint::new("0000".repeat(10));
    assert!(matches!(
        compile_context_with_default_estimator(&snap, &diff, &analysis, &budget),
        Err(ContextCompileError::SnapshotMismatch { .. })
    ));
    cleanup_dir(&dir);
}

#[cfg(unix)]
#[test]
fn test_19_unicode_and_non_utf8_paths_preserved() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = make_temp_repo("unicode_non_utf8");
    let unicode_name = "日本語_café.rs";
    fs::write(dir.join(unicode_name), "pub fn uni() -> i32 { 42 }\n").unwrap();

    let non_utf8_bytes = b"weird_\xff\xfe.rs";
    let non_utf8_path = dir.join(OsStr::from_bytes(non_utf8_bytes));
    fs::write(&non_utf8_path, "pub fn raw_path() -> i32 { 7 }\n").unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(4000, 16_000);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    let raw_entry = pkg
        .manifest_summary
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == non_utf8_bytes)
        .expect("raw non-utf8 bytes preserved in manifest");
    assert!(raw_entry.has_non_utf8_path);
    assert!(
        pkg.manifest_summary
            .entries
            .iter()
            .any(|e| e.path.as_bytes() == unicode_name.as_bytes())
    );

    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);
    assert!(rendered.text.contains("[non-utf8]"));
    assert!(rendered.text.contains(unicode_name));
    cleanup_dir(&dir);
}

#[test]
fn test_20_source_files_ranked_ahead_of_lockfiles_and_docs() {
    let dir = make_temp_repo("source_priority");
    let lock_body = (0..200)
        .map(|i| format!("name = \"pkg-{i}\"\nversion = \"1.0.{i}\"\n"))
        .collect::<String>();
    let doc_body = (0..120)
        .map(|i| format!("Documentation paragraph line {i} explaining installation.\n"))
        .collect::<String>();
    fs::write(dir.join("Cargo.lock"), lock_body).unwrap();
    fs::write(dir.join("README.md"), doc_body).unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/main.rs"),
        "pub fn run() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(600, 2_400).with_limits(Some(1), None);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();

    assert_eq!(pkg.selected_files.len(), 1);
    assert_eq!(pkg.selected_files[0].file_path.as_bytes(), b"src/main.rs");
    // All three files remain listed in the staged manifest.
    assert_eq!(pkg.manifest_summary.total_files, 3);
    cleanup_dir(&dir);
}

#[test]
fn partial_hunk_preserves_declaration_header_and_omits_comment_only_slice() {
    let dir = make_temp_repo("partial_decl_and_comment");
    let src = concat!(
        "pub fn compute_guard(\n",
        "    limit: u64,\n",
        "    current: u64,\n",
        ") -> Result<u64, String> {\n",
        "    // verbose explanatory comment line 1\n",
        "    // verbose explanatory comment line 2\n",
        "    if current > limit {\n",
        "        return Err(format!(\"{current} > {limit}\"));\n",
        "    }\n",
        "    Ok(limit - current)\n",
        "}\n"
    );
    let comment_only = concat!(
        "// comment one changed\n",
        "// comment two changed\n",
        "// comment three changed\n",
    );
    fs::write(dir.join("guard.rs"), src).unwrap();
    fs::write(dir.join("comments.rs"), comment_only).unwrap();
    run_git(&dir, &["add", "."]);

    let (snap, diff, analysis) = capture_all(&dir);
    let budget = PreliminaryBudget::new(360, 1_400);
    let pkg = compile_context_with_default_estimator(&snap, &diff, &analysis, &budget).unwrap();
    let est = ApproxCharsPerTokenEstimator::default();
    let rendered = render_context_package(&pkg, &est);

    // Budget is strictly enforced using the unified 3 chars/token contract.
    assert_eq!(pkg.cost.estimation_method, "approx_chars_ceil_div_3");
    assert!(rendered.estimated_tokens <= budget.available_input_tokens());
    assert!(rendered.byte_len <= budget.max_serialized_bytes);

    // guard.rs keeps its function declaration or substantive guard check (never comment-only).
    let guard_file = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"guard.rs")
        .expect("guard.rs must be selected");
    assert!(!guard_file.hunks.is_empty());
    let guard_text: String = guard_file.hunks[0]
        .lines
        .iter()
        .map(|l| String::from_utf8_lossy(&l.bytes).into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        guard_text.contains("compute_guard") || guard_text.contains("current > limit"),
        "expected meaningful declaration/code in partial hunk, got:\n{guard_text}"
    );

    // Comment-only hunk must not be emitted as a misleading partial slice when omitted/trimmed.
    if let Some(cf) = pkg
        .selected_files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"comments.rs")
    {
        assert!(
            cf.hunks.iter().all(|h| !h.is_partial),
            "comments.rs must not emit a misleading comment-only partial hunk"
        );
    }

    cleanup_dir(&dir);
}
