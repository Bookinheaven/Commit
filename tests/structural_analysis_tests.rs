use commit::analysis::{
    Confidence, EvidenceCategory, Language, ParserStatus, RelationshipReason, SourceSide,
    SymbolKind, analyze_staged_changes,
};
use commit::diff::parse_snapshot_diff;
use commit::git::{GitBackend, SubprocessGitBackend};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    path: PathBuf,
}

impl TempRepo {
    fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "commit-analysis-test-{}-{}-{}",
            std::process::id(),
            id,
            name
        ));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@commit.invalid")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@commit.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(repo: &Path) {
    git(repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), b"# Base\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-m", "chore: init"]);
}

#[test]
fn test_rust_js_ts_python_extraction_and_imports() {
    let repo = TempRepo::new("polyglot_extract");
    init_repo(repo.path());

    fs::create_dir_all(repo.path().join("src")).unwrap();
    fs::write(
        repo.path().join("src/lib.rs"),
        b"use std::collections::HashMap;\n\npub const MAX_ITEMS: usize = 10;\n\npub struct Store {\n    map: HashMap<String, String>,\n}\n\nimpl Store {\n    pub fn fetch(&self, k: &str) -> Option<&String> {\n        self.map.get(k)\n    }\n}\n\npub fn helper() -> usize {\n    MAX_ITEMS\n}\n",
    )
    .unwrap();

    fs::write(
        repo.path().join("src/app.js"),
        b"import { render } from './view';\n\nexport class App {\n  start() {\n    return render();\n  }\n}\n\nexport const compute = (x) => x + 1;\n",
    )
    .unwrap();

    fs::write(
        repo.path().join("src/api.ts"),
        b"import type { User } from './types';\n\nexport interface Client {\n  getUser(id: string): Promise<User>;\n}\n\nexport type UserId = string;\n\nexport function createClient(): Client {\n  return { async getUser(id) { return { id } as User; } };\n}\n",
    )
    .unwrap();

    fs::write(
        repo.path().join("src/auth.py"),
        b"from hashlib import sha256\n\nDEFAULT_TTL = 60\n\nclass TokenManager:\n    def verify(self, token: str) -> bool:\n        return bool(token)\n\ndef hash_key(raw: str) -> str:\n    return sha256(raw.encode()).hexdigest()\n",
    )
    .unwrap();

    git(repo.path(), &["add", "-A"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    assert_eq!(analysis.ast_parsed_file_count, 4);
    assert_eq!(analysis.unsupported_file_count, 0);

    // Rust
    let rs = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/lib.rs")
        .unwrap();
    assert_eq!(rs.language, Language::Rust);
    assert_eq!(rs.parser_status, ParserStatus::Parsed);
    assert!(rs.symbols.iter().any(|s| s.kind == SymbolKind::Struct
        && s.name == "Store"
        && s.evidence_category == EvidenceCategory::SyntacticAst));
    assert!(rs.symbols.iter().any(|s| s.kind == SymbolKind::Method
        && s.name == "fetch"
        && s.parent.as_deref() == Some("Store")));
    assert!(
        rs.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Constant && s.name == "MAX_ITEMS")
    );
    assert!(
        rs.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Function && s.name == "helper")
    );
    assert!(
        rs.imports
            .iter()
            .any(|i| i.module_path == "std::collections" && i.imported_names == vec!["HashMap"])
    );

    // JS
    let js = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/app.js")
        .unwrap();
    assert_eq!(js.language, Language::JavaScript);
    assert!(
        js.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Class && s.name == "App")
    );
    assert!(js.symbols.iter().any(|s| s.kind == SymbolKind::Method
        && s.name == "start"
        && s.parent.as_deref() == Some("App")));
    assert!(
        js.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Function && s.name == "compute")
    );
    assert!(
        js.imports
            .iter()
            .any(|i| i.module_path == "./view" && i.imported_names.contains(&"render".to_string()))
    );

    // TS
    let ts = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/api.ts")
        .unwrap();
    assert_eq!(ts.language, Language::TypeScript);
    assert!(
        ts.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Interface && s.name == "Client")
    );
    assert!(
        ts.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TypeAlias && s.name == "UserId")
    );
    assert!(
        ts.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Function && s.name == "createClient")
    );
    assert!(ts.imports.iter().any(|i| i.module_path == "./types"));

    // Python
    let py = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"src/auth.py")
        .unwrap();
    assert_eq!(py.language, Language::Python);
    assert!(
        py.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Class && s.name == "TokenManager")
    );
    assert!(py.symbols.iter().any(|s| s.kind == SymbolKind::Method
        && s.name == "verify"
        && s.parent.as_deref() == Some("TokenManager")));
    assert!(
        py.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Function && s.name == "hash_key")
    );
    assert!(
        py.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Constant && s.name == "DEFAULT_TTL")
    );
    assert!(
        py.imports
            .iter()
            .any(|i| i.module_path == "hashlib" && i.imported_names == vec!["sha256"])
    );
}

#[test]
fn test_hunk_to_symbol_mapping_old_new_and_untouched_symbols() {
    let repo = TempRepo::new("hunk_symbol_map");
    init_repo(repo.path());

    let f = repo.path().join("math.py");
    fs::write(
        &f,
        b"def untouched():\n    return 0\n\ndef old_func():\n    return 1\n\ndef modified_func(x):\n    return x + 1\n",
    )
    .unwrap();
    git(repo.path(), &["add", "math.py"]);
    git(repo.path(), &["commit", "-m", "feat: base math"]);

    // Delete old_func, modify modified_func, leave untouched alone
    fs::write(
        &f,
        b"def untouched():\n    return 0\n\ndef modified_func(x):\n    return x * 2\n\ndef added_func():\n    return 99\n",
    )
    .unwrap();
    git(repo.path(), &["add", "math.py"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    let mf = &analysis.files[0];
    assert!(
        mf.hunk_associations
            .iter()
            .any(|a| a.side == SourceSide::Old
                && a.symbol_name == "old_func"
                && a.blob_oid == *mf.old_blob_oid.as_ref().unwrap())
    );
    assert!(
        mf.hunk_associations
            .iter()
            .any(|a| a.side == SourceSide::Old && a.symbol_name == "modified_func")
    );
    assert!(
        mf.hunk_associations
            .iter()
            .any(|a| a.side == SourceSide::New
                && a.symbol_name == "modified_func"
                && a.blob_oid == *mf.new_blob_oid.as_ref().unwrap())
    );
    assert!(
        mf.hunk_associations
            .iter()
            .any(|a| a.side == SourceSide::New && a.symbol_name == "added_func")
    );
    assert!(
        !mf.hunk_associations
            .iter()
            .any(|a| a.symbol_name == "untouched")
    );
}

#[test]
fn test_unsupported_language_and_malformed_source_degrade_gracefully() {
    let repo = TempRepo::new("graceful_degrade");
    init_repo(repo.path());

    fs::write(repo.path().join("notes.md"), b"# Notes\n").unwrap();
    fs::write(
        repo.path().join("broken.rs"),
        b"pub fn broken( { let x = ;\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("valid.rs"),
        b"pub fn works() -> bool { true }\n",
    )
    .unwrap();
    git(repo.path(), &["add", "-A"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    assert_eq!(analysis.files.len(), 3);
    let md = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"notes.md")
        .unwrap();
    assert_eq!(md.language, Language::Unsupported);
    assert_eq!(md.parser_status, ParserStatus::UnsupportedLanguage);

    let broken = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"broken.rs")
        .unwrap();
    assert_eq!(broken.parser_status, ParserStatus::PartialWithErrors);
    assert!(!broken.diagnostics.is_empty());

    let valid = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"valid.rs")
        .unwrap();
    assert_eq!(valid.parser_status, ParserStatus::Parsed);
    assert!(valid.symbols.iter().any(|s| s.name == "works"));
}

#[test]
fn test_import_test_pairing_and_unrelated_groups() {
    let repo = TempRepo::new("grouping");
    init_repo(repo.path());

    fs::create_dir_all(repo.path().join("src/auth")).unwrap();
    fs::create_dir_all(repo.path().join("tests")).unwrap();
    fs::create_dir_all(repo.path().join("unrelated")).unwrap();

    fs::write(
        repo.path().join("src/auth/token.py"),
        b"def refresh_token():\n    return 'ok'\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("src/server.py"),
        b"from src.auth.token import refresh_token\n\ndef handle():\n    return refresh_token()\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("tests/test_token.py"),
        b"def test_refresh():\n    assert True\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("unrelated/colors.py"),
        b"PALETTE = ['red']\n",
    )
    .unwrap();
    git(repo.path(), &["add", "-A"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    assert!(analysis.all_relationships.iter().any(|r| {
        r.reason == RelationshipReason::ImportDependency
            && r.confidence == Confidence::High
            && r.evidence_category == EvidenceCategory::HeuristicGrouping
    }));
    assert!(analysis.all_relationships.iter().any(|r| {
        r.reason == RelationshipReason::TestImplementationPair
            && r.confidence == Confidence::High
            && r.evidence_category == EvidenceCategory::HeuristicGrouping
    }));

    // Verify unrelated/colors.py stays in its own separate group
    let unrelated_group = analysis
        .groups
        .iter()
        .find(|g| {
            g.files
                .iter()
                .any(|p| p.as_bytes() == b"unrelated/colors.py")
        })
        .unwrap();
    assert_eq!(unrelated_group.files.len(), 1);
    assert!(unrelated_group.relationships.is_empty());

    // Verify token.py, server.py, and test_token.py are grouped together
    let auth_group = analysis
        .groups
        .iter()
        .find(|g| g.files.iter().any(|p| p.as_bytes() == b"src/auth/token.py"))
        .unwrap();
    assert_eq!(auth_group.files.len(), 3);
}

#[test]
fn test_partial_staging_analyzes_staged_blob_not_working_tree() {
    let repo = TempRepo::new("partial_blob_only");
    init_repo(repo.path());

    let p = repo.path().join("service.py");
    fs::write(&p, b"def base():\n    return 1\n").unwrap();
    git(repo.path(), &["add", "service.py"]);
    git(repo.path(), &["commit", "-m", "feat: base"]);

    // Stage only staged_fn
    fs::write(
        &p,
        b"def base():\n    return 1\n\ndef staged_fn():\n    return 2\n",
    )
    .unwrap();
    git(repo.path(), &["add", "service.py"]);

    // Add unstaged working-tree function AFTER staging
    fs::write(
        &p,
        b"def base():\n    return 1\n\ndef staged_fn():\n    return 2\n\ndef unstaged_secret_fn():\n    return 999\n",
    )
    .unwrap();

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    let sf = &analysis.files[0];
    assert!(
        sf.symbols
            .iter()
            .any(|s| s.name == "staged_fn" && s.side == SourceSide::New)
    );
    assert!(!sf.symbols.iter().any(|s| s.name == "unstaged_secret_fn"));
}

#[test]
fn test_deleted_and_renamed_files_preserve_provenance() {
    let repo = TempRepo::new("del_rename");
    init_repo(repo.path());

    fs::write(
        repo.path().join("gone.py"),
        b"def deleted_symbol():\n    return 1\n",
    )
    .unwrap();
    fs::write(
        repo.path().join("orig.py"),
        b"def moved_symbol():\n    return 2\n",
    )
    .unwrap();
    git(repo.path(), &["add", "gone.py", "orig.py"]);
    git(repo.path(), &["commit", "-m", "feat: prep"]);

    git(repo.path(), &["rm", "gone.py"]);
    git(repo.path(), &["mv", "orig.py", "moved.py"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    let gone = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"gone.py")
        .unwrap();
    assert_eq!(gone.parser_status, ParserStatus::Parsed);
    assert!(gone.new_blob_oid.is_none());
    assert!(
        gone.symbols
            .iter()
            .any(|s| s.name == "deleted_symbol" && s.side == SourceSide::Old)
    );

    let moved = analysis
        .files
        .iter()
        .find(|f| f.file_path.as_bytes() == b"moved.py")
        .unwrap();
    assert_eq!(moved.old_path.as_ref().unwrap().as_bytes(), b"orig.py");
    assert!(moved.symbols.iter().any(|s| s.name == "moved_symbol"
        && s.side == SourceSide::Old
        && s.file_path.as_bytes() == b"orig.py"));
    assert!(moved.symbols.iter().any(|s| s.name == "moved_symbol"
        && s.side == SourceSide::New
        && s.file_path.as_bytes() == b"moved.py"));
}

#[cfg(unix)]
#[test]
fn test_non_utf8_path_language_detection_and_extraction() {
    use commit::analysis::detect_language;
    use commit::git::RepoPath;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let raw_name: &[u8] = b"bad_\xFF\xFE_mod.py";
    assert_eq!(
        detect_language(&RepoPath::from_bytes(raw_name.to_vec())),
        Language::Python
    );

    let repo = TempRepo::new("non_utf8_ast");
    init_repo(repo.path());

    let p = repo.path().join(OsStr::from_bytes(raw_name));
    fs::write(&p, b"def non_utf8_fn():\n    return 7\n").unwrap();
    let st = Command::new("git")
        .arg("add")
        .arg("--")
        .arg(OsStr::from_bytes(raw_name))
        .current_dir(repo.path())
        .status()
        .unwrap();
    assert!(st.success());

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    let analysis = analyze_staged_changes(&backend, &snap, &parsed);

    let entry = &analysis.files[0];
    assert_eq!(entry.file_path.as_bytes(), raw_name);
    assert_eq!(entry.language, Language::Python);
    assert_eq!(entry.parser_status, ParserStatus::Parsed);
    assert!(entry.symbols.iter().any(|s| s.name == "non_utf8_fn"));
}
