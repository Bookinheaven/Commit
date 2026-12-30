use commit::diff::{
    DiffError, DiffEvidenceKind, DiffLineKind, DiffStorage, LineRange, parse_diff_from_reader,
    parse_snapshot_diff,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use std::fs;
use std::io::Cursor;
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
            "commit-diff-test-{}-{}-{}",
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
fn test_multi_file_multi_hunk_and_zero_length_ranges_and_no_newline() {
    let repo = TempRepo::new("multi_hunk_zero_range");
    init_repo(repo.path());

    // Multi-hunk file (>6 unchanged lines between edits so git emits 2 hunks)
    let mut lines: Vec<String> = (1..=20).map(|i| format!("line {i}")).collect();
    fs::write(repo.path().join("multi.txt"), lines.join("\n") + "\n").unwrap();
    // File that will be emptied (zero-length new range)
    fs::write(repo.path().join("emptied.txt"), b"gone1\ngone2\n").unwrap();
    git(repo.path(), &["add", "multi.txt", "emptied.txt"]);
    git(repo.path(), &["commit", "-m", "feat: base"]);

    lines[1] = "line 2 modified".to_string();
    lines[18] = "line 19 modified".to_string();
    fs::write(repo.path().join("multi.txt"), lines.join("\n") + "\n").unwrap();
    fs::write(repo.path().join("emptied.txt"), b"").unwrap();
    // New file with NO trailing newline (zero-length old range + NoNewlineMarker)
    fs::write(
        repo.path().join("no_nl.txt"),
        b"single line without newline",
    )
    .unwrap();
    git(
        repo.path(),
        &["add", "multi.txt", "emptied.txt", "no_nl.txt"],
    );

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();

    assert_eq!(parsed.files.len(), 3);
    assert_eq!(parsed.snapshot_fingerprint, snap.fingerprint);

    let multi = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"multi.txt")
        .unwrap();
    assert_eq!(multi.provenance.evidence_kind, DiffEvidenceKind::TextHunks);
    assert_eq!(multi.hunks.len(), 2);
    assert_eq!(multi.hunks[0].provenance.hunk_index, 0);
    assert_eq!(multi.hunks[1].provenance.hunk_index, 1);

    let emptied = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"emptied.txt")
        .unwrap();
    assert_eq!(emptied.hunks.len(), 1);
    assert_eq!(emptied.hunks[0].new_range, LineRange { start: 0, count: 0 });

    let no_nl = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"no_nl.txt")
        .unwrap();
    assert!(no_nl.has_no_newline_marker);
    assert_eq!(no_nl.hunks[0].old_range, LineRange { start: 0, count: 0 });
    assert_eq!(no_nl.hunks[0].new_range, LineRange { start: 1, count: 1 });
    assert!(
        no_nl.hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::NoNewlineMarker)
    );
}

#[test]
fn test_crlf_binary_rename_and_mode_only_changes() {
    let repo = TempRepo::new("crlf_bin_rename_mode");
    init_repo(repo.path());
    // Disable autocrlf so Git preserves exact CRLF bytes regardless of host defaults (e.g. Windows).
    git(repo.path(), &["config", "core.autocrlf", "false"]);

    fs::write(repo.path().join("crlf.txt"), b"one\r\ntwo\r\n").unwrap();
    fs::write(repo.path().join("old_mod.txt"), b"rename body\n").unwrap();
    fs::write(repo.path().join("script.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    git(
        repo.path(),
        &["add", "crlf.txt", "old_mod.txt", "script.sh"],
    );
    git(repo.path(), &["commit", "-m", "feat: base"]);

    fs::write(repo.path().join("crlf.txt"), b"one\r\ntwo_crlf\r\n").unwrap();
    git(repo.path(), &["add", "crlf.txt"]);
    git(repo.path(), &["mv", "old_mod.txt", "new_mod.txt"]);
    fs::write(repo.path().join("img.bin"), [0x00, 0xFF, 0x10, 0x20]).unwrap();
    git(repo.path(), &["add", "img.bin"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = repo.path().join("script.sh");
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        git(repo.path(), &["add", "script.sh"]);
    }

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();

    let crlf = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"crlf.txt")
        .unwrap();
    assert!(
        crlf.hunks[0]
            .lines
            .iter()
            .any(|l| l.kind == DiffLineKind::Added && l.bytes.ends_with(b"\r\n"))
    );

    let bin = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"img.bin")
        .unwrap();
    assert_eq!(
        bin.provenance.evidence_kind,
        DiffEvidenceKind::BinaryMetadata
    );
    assert!(bin.hunks.is_empty());

    let ren = parsed
        .files
        .iter()
        .find(|f| f.change.path.as_bytes() == b"new_mod.txt")
        .unwrap();
    assert_eq!(
        ren.change.old_path.as_ref().unwrap().as_bytes(),
        b"old_mod.txt"
    );

    #[cfg(unix)]
    {
        let mode_only = parsed
            .files
            .iter()
            .find(|f| f.change.path.as_bytes() == b"script.sh")
            .unwrap();
        assert_eq!(
            mode_only.provenance.evidence_kind,
            DiffEvidenceKind::ModeOnlyChange
        );
        assert!(mode_only.hunks.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn test_non_utf8_and_unusual_paths_parsed_safely() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repo = TempRepo::new("non_utf8_diff");
    init_repo(repo.path());

    let raw_name: &[u8] = b"dir with space/bad_\xFF\xFE_name.txt";
    let p = repo.path().join(OsStr::from_bytes(raw_name));
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, b"hello\n").unwrap();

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
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(parsed.files[0].change.path.as_bytes(), raw_name);
    assert_eq!(parsed.files[0].hunks.len(), 1);
}

#[test]
fn test_spool_threshold_parsing_and_cleanup_on_drop_and_failure() {
    let repo = TempRepo::new("spool_test");
    init_repo(repo.path());

    let payload = "let x = \"0123456789abcdef\";\n".repeat(400); // > 10 KB
    fs::write(repo.path().join("big.rs"), payload.as_bytes()).unwrap();
    git(repo.path(), &["add", "big.rs"]);

    let backend = SubprocessGitBackend;
    // Force spooling with a small 512-byte threshold
    let snap = backend
        .capture_snapshot_with_threshold(repo.path(), 512)
        .unwrap();
    assert!(snap.staged_diff.is_spooled());

    let spool_path = match &snap.staged_diff {
        DiffStorage::Spooled(s) => s.temp_path().clone(),
        DiffStorage::InMemory(_) => panic!("expected spooled storage"),
    };
    assert!(spool_path.exists());

    let parsed = parse_snapshot_diff(&snap).unwrap();
    assert!(parsed.is_spooled);
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(parsed.files[0].hunks.len(), 1);

    // Dropping snapshot cleans up temporary spool file
    drop(snap);
    assert!(
        !spool_path.exists(),
        "spool temp file must be removed on drop"
    );

    // Verify cleanup also happens when parsing fails on a spooled snapshot
    let failing_storage =
        DiffStorage::from_reader(Cursor::new(b"garbage not a diff\n".repeat(100)), 100).unwrap();
    let fail_path = match &failing_storage {
        DiffStorage::Spooled(s) => s.temp_path().clone(),
        DiffStorage::InMemory(_) => panic!("expected spooled storage"),
    };
    assert!(fail_path.exists());

    let mut snap2 = backend.capture_snapshot(repo.path()).unwrap();
    snap2.staged_diff = failing_storage;
    let err = parse_snapshot_diff(&snap2).unwrap_err();
    assert!(matches!(err, DiffError::MalformedPatch(_)));
    drop(snap2);
    assert!(
        !fail_path.exists(),
        "spool temp file must be removed after error"
    );
}

#[test]
fn test_malformed_and_truncated_patches_rejected() {
    let repo = TempRepo::new("malformed");
    init_repo(repo.path());
    fs::write(repo.path().join("a.txt"), b"hello\n").unwrap();
    git(repo.path(), &["add", "a.txt"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();

    // 1. Truncated hunk (header claims +3, only 1 line present)
    let trunc_patch =
        b"diff --git a/a.txt b/a.txt\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,3 @@\n+only one\n";
    let err = parse_diff_from_reader(Cursor::new(trunc_patch), &snap).unwrap_err();
    assert!(matches!(err, DiffError::TruncatedHunk { .. }));

    // 2. Malformed hunk header
    let bad_hdr = b"diff --git a/a.txt b/a.txt\n--- /dev/null\n+++ b/a.txt\n@@ invalid @@\n+x\n";
    let err = parse_diff_from_reader(Cursor::new(bad_hdr), &snap).unwrap_err();
    assert!(matches!(err, DiffError::MalformedHunkHeader(_)));

    // 3. Unmatched file section
    let unmatched = b"diff --git a/other.txt b/other.txt\n--- /dev/null\n+++ b/other.txt\n@@ -0,0 +1,1 @@\n+x\n";
    let err = parse_diff_from_reader(Cursor::new(unmatched), &snap).unwrap_err();
    assert!(matches!(err, DiffError::UnmatchedDiffSection(_)));
}

#[test]
fn test_snapshot_consistency_check_detects_index_change() {
    let repo = TempRepo::new("consistency");
    init_repo(repo.path());
    fs::write(repo.path().join("a.txt"), b"v1\n").unwrap();
    git(repo.path(), &["add", "a.txt"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert!(backend.verify_snapshot_unchanged(&snap).unwrap());

    fs::write(repo.path().join("a.txt"), b"v2\n").unwrap();
    git(repo.path(), &["add", "a.txt"]);
    assert!(!backend.verify_snapshot_unchanged(&snap).unwrap());
}

#[test]
fn audit_binary_path_with_and_and_non_utf8_hunk_header_parse_cleanly() {
    // 1. Binary filename containing " and ".
    let repo = TempRepo::new("bin_and");
    init_repo(repo.path());
    fs::write(repo.path().join("cats and dogs.bin"), b"\x00\x01\x02\xff").unwrap();
    git(repo.path(), &["add", "cats and dogs.bin"]);
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let parsed = parse_snapshot_diff(&snap).unwrap();
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(
        parsed.files[0].provenance.evidence_kind,
        DiffEvidenceKind::BinaryMetadata
    );

    // 2. Non-UTF-8 trailing enclosing context bytes in hunk header must parse cleanly.
    let header = b"@@ -1,3 +1,4 @@ fn caf\xff()\n";
    let (old_r, new_r) = commit::diff::parser::parse_hunk_header(header).unwrap();
    assert_eq!((old_r.start, old_r.count), (1, 3));
    assert_eq!((new_r.start, new_r.count), (1, 4));
}
