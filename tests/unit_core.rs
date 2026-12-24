//! Layer A — Isolated unit tests for pure core logic.
//!
//! Zero network calls, zero Git subprocesses, zero external Ollama dependency.

#[path = "common/mod.rs"]
mod common;

use commit::analysis::{Language, ParserStatus};
use commit::context::ManifestSummaryEntry;
use commit::diff::DiffEvidenceKind;
use commit::environment::sample_cpu_temperature;
use commit::generation::{
    CommitConvention, CommitConventionRules, ResponseParseError, apply_deterministic_scope,
    parse_candidate_response, resolve_deterministic_scope,
};
use commit::git::{FileStatus, RepoPath, StagedObjectType};
use common::{DynamicThermalProbe, fixed_time};
use std::collections::BTreeMap;

fn manifest_entry(path: &str, status: FileStatus) -> ManifestSummaryEntry {
    ManifestSummaryEntry {
        path: RepoPath::from_bytes(path.as_bytes().to_vec()),
        old_path: None,
        status,
        object_type: StagedObjectType::RegularFile,
        language: Language::Rust,
        parser_status: ParserStatus::Parsed,
        additions: Some(10),
        deletions: Some(2),
        hunk_count: 1,
        detailed_evidence_included: true,
        evidence_kind: DiffEvidenceKind::TextHunks,
        has_non_utf8_path: false,
        is_public_api_change: false,
        changed_symbol_count: 1,
        top_changed_symbols: Vec::new(),
        key_imports: Vec::new(),
        change_note: String::new(),
    }
}

#[test]
fn structured_json_truncation_variants_detected_and_never_accepted() {
    assert!(matches!(
        parse_candidate_response("{\"type\":\"fix\",\"title\":\"cut off"),
        Err(ResponseParseError::TruncatedJson {
            kind: "incomplete_string",
            ..
        })
    ));
    assert!(matches!(
        parse_candidate_response("{\"type\":\"fix\",\"bullets\":[\"a\""),
        Err(ResponseParseError::TruncatedJson {
            kind: "incomplete_array",
            ..
        })
    ));
    assert!(matches!(
        parse_candidate_response("{\"type\":\"fix\",\"title\":\"ok\""),
        Err(ResponseParseError::TruncatedJson {
            kind: "incomplete_object",
            ..
        })
    ));
    assert!(
        parse_candidate_response(
            "{\"type\":\"fix\",\"scope\":\"calc\",\"breaking\":false,\"title\":\"guard zero\",\"overview\":\"Raise on zero divisor.\",\"bullets\":[\"Check b == 0\"],\"footers\":[],\"evidence_ids\":[]}"
        )
        .is_ok()
    );
}

#[test]
fn deterministic_scope_resolution_matrix() {
    let rules = CommitConventionRules::default();

    // Single module (+ matching tests stay scoped to that module).
    let single = vec![
        manifest_entry("src/auth/token.rs", FileStatus::Modified),
        manifest_entry("tests/token_tests.rs", FileStatus::Added),
    ];
    assert_eq!(
        resolve_deterministic_scope(&single, &rules)
            .scope
            .as_deref(),
        Some("auth")
    );

    // Cross-component change -> None (honest scope-free header).
    let cross = vec![
        manifest_entry("src/analysis/model.rs", FileStatus::Modified),
        manifest_entry("src/config/mod.rs", FileStatus::Modified),
        manifest_entry("src/context/renderer.rs", FileStatus::Modified),
    ];
    let cross_res = resolve_deterministic_scope(&cross, &rules);
    assert_eq!(cross_res.scope, None);
    assert!(cross_res.reason.contains("cross-component"));

    // Nested component resolves to component directory (not leaf filename).
    let nested = vec![manifest_entry(
        "src/tui/components/candidates.rs",
        FileStatus::Modified,
    )];
    assert_eq!(
        resolve_deterministic_scope(&nested, &rules)
            .scope
            .as_deref(),
        Some("tui")
    );

    // Common repo root files.
    assert_eq!(
        resolve_deterministic_scope(
            &[manifest_entry("src/main.rs", FileStatus::Modified)],
            &rules
        )
        .scope,
        None
    );
    assert_eq!(
        resolve_deterministic_scope(
            &[manifest_entry("src/lib.rs", FileStatus::Modified)],
            &rules
        )
        .scope,
        None
    );
    assert_eq!(
        resolve_deterministic_scope(&[manifest_entry("README.md", FileStatus::Modified)], &rules)
            .scope
            .as_deref(),
        Some("docs")
    );
    assert_eq!(
        resolve_deterministic_scope(
            &[manifest_entry("Cargo.toml", FileStatus::Modified)],
            &rules
        )
        .scope
        .as_deref(),
        Some("deps")
    );

    // Configured alias can explicitly group cross-component changes.
    let mut aliases = BTreeMap::new();
    aliases.insert("src/analysis".to_string(), "pipeline".to_string());
    aliases.insert("src/config".to_string(), "pipeline".to_string());
    aliases.insert("src/context".to_string(), "pipeline".to_string());
    let alias_rules = CommitConventionRules {
        scope_aliases: aliases,
        ..Default::default()
    };
    assert_eq!(
        resolve_deterministic_scope(&cross, &alias_rules)
            .scope
            .as_deref(),
        Some("pipeline")
    );

    // Disallowed scope & custom convention yield None without altering custom subjects.
    let disabled = CommitConventionRules {
        allow_scope: false,
        ..Default::default()
    };
    assert_eq!(resolve_deterministic_scope(&single, &disabled).scope, None);

    let custom = CommitConventionRules {
        convention: CommitConvention::Custom,
        ..Default::default()
    };
    assert_eq!(resolve_deterministic_scope(&single, &custom).scope, None);
    assert_eq!(
        apply_deterministic_scope("Custom(ThisPullRequest): subject", None, &custom),
        "Custom(ThisPullRequest): subject"
    );

    // Empty entries yield None.
    assert_eq!(resolve_deterministic_scope(&[], &rules).scope, None);
}

#[test]
fn thermal_sensor_priority_prefers_cpu_pkg_and_labels_acpitz_honestly() {
    // 1. x86_pkg_temp beats both TCPU and acpitz even when acpitz reads differently.
    let mut files = BTreeMap::new();
    files.insert(
        "/sys/class/thermal/thermal_zone0/type".into(),
        "acpitz\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone0/temp".into(),
        "91000\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone5/type".into(),
        "TCPU\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone5/temp".into(),
        "82000\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/type".into(),
        "x86_pkg_temp\n".into(),
    );
    files.insert(
        "/sys/class/thermal/thermal_zone6/temp".into(),
        "97000\n".into(),
    );

    let obs = sample_cpu_temperature(&DynamicThermalProbe::new(files, true));
    assert_eq!(obs.value, Some(97.0));
    assert!(
        obs.source
            .as_deref()
            .unwrap()
            .contains("thermal_zone6/temp (x86_pkg_temp)")
    );

    // 2. Without x86_pkg_temp, k10temp still beats TCPU and acpitz.
    let mut files2 = BTreeMap::new();
    files2.insert(
        "/sys/class/thermal/thermal_zone0/type".into(),
        "acpitz\n".into(),
    );
    files2.insert(
        "/sys/class/thermal/thermal_zone0/temp".into(),
        "80000\n".into(),
    );
    files2.insert(
        "/sys/class/thermal/thermal_zone2/type".into(),
        "TCPU\n".into(),
    );
    files2.insert(
        "/sys/class/thermal/thermal_zone2/temp".into(),
        "75000\n".into(),
    );
    files2.insert(
        "/sys/class/thermal/thermal_zone4/type".into(),
        "k10temp\n".into(),
    );
    files2.insert(
        "/sys/class/thermal/thermal_zone4/temp".into(),
        "88000\n".into(),
    );
    let obs2 = sample_cpu_temperature(&DynamicThermalProbe::new(files2, true));
    assert_eq!(obs2.value, Some(88.0));
    assert!(obs2.source.as_deref().unwrap().contains("k10temp"));

    // 3. Only acpitz present -> conservative reading retained and explicitly labeled unidentified.
    let mut files3 = BTreeMap::new();
    files3.insert(
        "/sys/class/thermal/thermal_zone0/type".into(),
        "acpitz\n".into(),
    );
    files3.insert(
        "/sys/class/thermal/thermal_zone0/temp".into(),
        "95000\n".into(),
    );
    let obs3 = sample_cpu_temperature(&DynamicThermalProbe::new(files3, true));
    assert_eq!(obs3.value, Some(95.0));
    assert!(
        obs3.source
            .as_deref()
            .unwrap()
            .contains("unidentified thermal zone: acpitz")
    );
    let _ = fixed_time();
}
