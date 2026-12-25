use commit::git::{FileStatus, GitBackend, HeadState, StagedObjectType, SubprocessGitBackend};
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
            "commit-git-test-{}-{}-{}",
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

fn init_with_initial_commit(repo: &Path) {
    git(repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), b"# Base\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-m", "chore: init"]);
}

#[test]
fn test_normal_staged_modification_and_blob_content() {
    let repo = TempRepo::new("normal_mod");
    init_with_initial_commit(repo.path());

    fs::write(repo.path().join("app.txt"), b"v1\n").unwrap();
    git(repo.path(), &["add", "app.txt"]);
    git(repo.path(), &["commit", "-m", "feat: add app"]);

    fs::write(repo.path().join("app.txt"), b"v2 staged\n").unwrap();
    git(repo.path(), &["add", "app.txt"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), 1);
    let entry = &snap.manifest.entries[0];
    assert_eq!(entry.status, FileStatus::Modified);
    assert_eq!(entry.path.as_bytes(), b"app.txt");

    let old_blob = backend
        .read_blob(&snap.repo_root, entry.old_oid.as_ref().unwrap())
        .unwrap();
    let new_blob = backend
        .read_blob(&snap.repo_root, entry.new_oid.as_ref().unwrap())
        .unwrap();
    assert_eq!(old_blob, b"v1\n");
    assert_eq!(new_blob, b"v2 staged\n");
}

#[test]
fn test_partial_staging_excludes_unstaged_working_tree_edits() {
    let repo = TempRepo::new("partial_stage");
    init_with_initial_commit(repo.path());

    fs::write(repo.path().join("mod.rs"), b"fn staged() {}\n").unwrap();
    git(repo.path(), &["add", "mod.rs"]);
    git(repo.path(), &["commit", "-m", "feat: base"]);

    // Stage one version
    fs::write(repo.path().join("mod.rs"), b"fn staged_only() {}\n").unwrap();
    git(repo.path(), &["add", "mod.rs"]);

    // Modify working tree AFTER staging (must NOT appear in snapshot!)
    fs::write(
        repo.path().join("mod.rs"),
        b"fn staged_only() {}\nfn unstaged_secret() {}\n",
    )
    .unwrap();

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), 1);
    let entry = &snap.manifest.entries[0];
    let staged_blob = backend
        .read_blob(&snap.repo_root, entry.new_oid.as_ref().unwrap())
        .unwrap();
    assert_eq!(staged_blob, b"fn staged_only() {}\n");

    let staged_bytes = snap.staged_diff.read_all().unwrap();
    let diff_str = String::from_utf8_lossy(&staged_bytes);
    assert!(diff_str.contains("staged_only"));
    assert!(!diff_str.contains("unstaged_secret"));
}

#[test]
fn test_unstaged_and_untracked_files_excluded() {
    let repo = TempRepo::new("unstaged_untracked");
    init_with_initial_commit(repo.path());

    // Unstaged modification to tracked file + new untracked file
    fs::write(repo.path().join("README.md"), b"# Unstaged edit\n").unwrap();
    fs::write(repo.path().join("untracked.txt"), b"untracked\n").unwrap();

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert!(snap.manifest.entries.is_empty());
    assert!(snap.staged_diff.is_empty());
}

#[test]
fn test_new_file_and_staged_deletion() {
    let repo = TempRepo::new("add_delete");
    init_with_initial_commit(repo.path());

    fs::write(repo.path().join("obsolete.txt"), b"old content\n").unwrap();
    git(repo.path(), &["add", "obsolete.txt"]);
    git(repo.path(), &["commit", "-m", "feat: add obsolete"]);

    fs::write(repo.path().join("fresh.txt"), b"new content\n").unwrap();
    git(repo.path(), &["add", "fresh.txt"]);
    git(repo.path(), &["rm", "obsolete.txt"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), 2);

    let added = snap
        .manifest
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"fresh.txt")
        .unwrap();
    assert_eq!(added.status, FileStatus::Added);
    assert!(added.old_oid.is_none());
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, added.new_oid.as_ref().unwrap())
            .unwrap(),
        b"new content\n"
    );

    let deleted = snap
        .manifest
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"obsolete.txt")
        .unwrap();
    assert_eq!(deleted.status, FileStatus::Deleted);
    assert!(deleted.new_oid.is_none());
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, deleted.old_oid.as_ref().unwrap())
            .unwrap(),
        b"old content\n"
    );
}

#[test]
fn test_rename_detection() {
    let repo = TempRepo::new("rename");
    init_with_initial_commit(repo.path());

    fs::write(repo.path().join("old_name.rs"), b"pub fn keep() {}\n").unwrap();
    git(repo.path(), &["add", "old_name.rs"]);
    git(repo.path(), &["commit", "-m", "feat: add old_name"]);

    git(repo.path(), &["mv", "old_name.rs", "new_name.rs"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), 1);
    let entry = &snap.manifest.entries[0];
    assert_eq!(entry.status, FileStatus::Renamed);
    assert_eq!(entry.old_path.as_ref().unwrap().as_bytes(), b"old_name.rs");
    assert_eq!(entry.path.as_bytes(), b"new_name.rs");
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, entry.new_oid.as_ref().unwrap())
            .unwrap(),
        b"pub fn keep() {}\n"
    );
}

#[test]
fn test_binary_file_and_symlink_and_submodule() {
    let repo = TempRepo::new("special_types");
    init_with_initial_commit(repo.path());

    // Local offline submodule source
    let sub_src = TempRepo::new("submod_src");
    init_with_initial_commit(sub_src.path());

    // Binary file
    let bin_bytes: Vec<u8> = vec![0x00, 0x01, 0x02, 0xFF, 0x89, 0x50, 0x4E, 0x47, 0x00];
    fs::write(repo.path().join("data.bin"), &bin_bytes).unwrap();
    git(repo.path(), &["add", "data.bin"]);

    // Symlink (Unix)
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("README.md", repo.path().join("link_readme")).unwrap();
        git(repo.path(), &["add", "link_readme"]);
    }

    // Local offline submodule
    let sub_str = sub_src.path().to_str().unwrap();
    git(
        repo.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_str,
            "vendor/sub",
        ],
    );

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();

    let bin_entry = snap
        .manifest
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"data.bin")
        .unwrap();
    assert_eq!(bin_entry.object_type, StagedObjectType::BinaryFile);
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, bin_entry.new_oid.as_ref().unwrap())
            .unwrap(),
        bin_bytes
    );

    #[cfg(unix)]
    {
        let sym_entry = snap
            .manifest
            .entries
            .iter()
            .find(|e| e.path.as_bytes() == b"link_readme")
            .unwrap();
        assert_eq!(sym_entry.object_type, StagedObjectType::Symlink);
        assert_eq!(
            backend
                .read_blob(&snap.repo_root, sym_entry.new_oid.as_ref().unwrap())
                .unwrap(),
            b"README.md"
        );
    }

    let sub_entry = snap
        .manifest
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"vendor/sub")
        .unwrap();
    assert_eq!(sub_entry.object_type, StagedObjectType::Submodule);
    assert!(sub_entry.new_oid.is_some());
    let sub_err = backend
        .read_change_blob(
            &snap.repo_root,
            sub_entry,
            sub_entry.new_oid.as_ref().unwrap(),
        )
        .unwrap_err();
    assert!(matches!(
        sub_err,
        commit::git::GitError::SubmoduleBlobUnsupported(_)
    ));
}

#[test]
fn test_unborn_head() {
    let repo = TempRepo::new("unborn");
    git(repo.path(), &["init", "-b", "main"]);
    fs::write(repo.path().join("first.txt"), b"hello unborn\n").unwrap();
    git(repo.path(), &["add", "first.txt"]);

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert!(matches!(snap.head_state, HeadState::Unborn { .. }));
    assert_eq!(snap.manifest.entries.len(), 1);
    let entry = &snap.manifest.entries[0];
    assert_eq!(entry.status, FileStatus::Added);
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, entry.new_oid.as_ref().unwrap())
            .unwrap(),
        b"hello unborn\n"
    );
}

#[test]
fn test_unusual_filenames_and_multiple_statuses() {
    let repo = TempRepo::new("unusual_paths");
    init_with_initial_commit(repo.path());

    fs::write(repo.path().join("to_delete.txt"), b"bye\n").unwrap();
    fs::write(repo.path().join("to_rename.txt"), b"move me\n").unwrap();
    git(repo.path(), &["add", "to_delete.txt", "to_rename.txt"]);
    git(repo.path(), &["commit", "-m", "feat: prep"]);

    fs::write(repo.path().join("README.md"), b"# Updated\n").unwrap();
    git(repo.path(), &["add", "README.md"]);
    git(repo.path(), &["rm", "to_delete.txt"]);
    git(repo.path(), &["mv", "to_rename.txt", "has space.txt"]);

    // Embedded newlines are forbidden in Windows NTFS filenames (ERROR_INVALID_NAME).
    #[cfg(unix)]
    let special_names = [
        "café notes.md",
        "-leading-dash.txt",
        "special_[1]!@#$.txt",
        "line1\nline2.txt",
    ];
    #[cfg(not(unix))]
    let special_names = ["café notes.md", "-leading-dash.txt", "special_[1]!@#$.txt"];

    let expected_count = 3 + special_names.len();
    for name in special_names {
        fs::write(
            repo.path().join(name),
            format!("content of {name}\n").as_bytes(),
        )
        .unwrap();
        git(repo.path(), &["add", "--", name]);
    }

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), expected_count);

    // Verify fingerprint detects subsequent mutation
    assert!(backend.verify_snapshot_unchanged(&snap).unwrap());
    fs::write(repo.path().join("extra.txt"), b"extra\n").unwrap();
    git(repo.path(), &["add", "extra.txt"]);
    assert!(!backend.verify_snapshot_unchanged(&snap).unwrap());
}

#[cfg(unix)]
#[test]
fn test_non_utf8_path_preserved_without_lossy_conversion() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let repo = TempRepo::new("non_utf8");
    init_with_initial_commit(repo.path());

    let raw_name: &[u8] = b"non_utf8_\xFF\xFE_file.txt";
    let file_path = repo.path().join(OsStr::from_bytes(raw_name));
    fs::write(&file_path, b"raw bytes\n").unwrap();

    let status = Command::new("git")
        .arg("add")
        .arg("--")
        .arg(OsStr::from_bytes(raw_name))
        .current_dir(repo.path())
        .status()
        .unwrap();
    assert!(status.success());

    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    assert_eq!(snap.manifest.entries.len(), 1);
    let entry = &snap.manifest.entries[0];
    assert_eq!(entry.path.as_bytes(), raw_name);
    assert_eq!(
        backend
            .read_blob(&snap.repo_root, entry.new_oid.as_ref().unwrap())
            .unwrap(),
        b"raw bytes\n"
    );
}
