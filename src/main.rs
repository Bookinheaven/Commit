use anyhow::Result;
use clap::{Parser, Subcommand};
use commit::diff::parse_snapshot_diff;
use commit::git::{GitBackend, HeadState, StagedObjectType, SubprocessGitBackend};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "commit",
    version,
    about = "Local-first AI Git commit assistant"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect the current staged Git snapshot without invoking AI models.
    Snapshot {
        /// Path inside the target Git repository (defaults to current working directory).
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Snapshot { path }) => run_snapshot_command(&path),
        None => {
            println!("Commit generation is not yet implemented (M4.1 snapshot engine active).");
            println!("Run `commit snapshot` to inspect staged changes.");
            Ok(())
        }
    }
}

fn run_snapshot_command(path: &Path) -> Result<()> {
    let backend = SubprocessGitBackend;
    let snapshot = backend.capture_snapshot(path)?;

    println!("Repository:  {}", snapshot.repo_root.display());
    println!("Git Dir:     {}", snapshot.git_dir.display());
    match &snapshot.head_state {
        HeadState::Normal { oid, branch_ref } => {
            println!("HEAD:        {} ({})", branch_ref, oid);
        }
        HeadState::Detached { oid } => {
            println!("HEAD:        detached ({})", oid);
        }
        HeadState::Unborn { branch_ref } => {
            println!("HEAD:        unborn ({})", branch_ref);
        }
    }
    println!("Fingerprint: {}", snapshot.fingerprint);
    let parsed_diff = parse_snapshot_diff(&snapshot)?;
    let storage_mode = if parsed_diff.is_spooled {
        "spooled"
    } else {
        "in-memory"
    };
    println!(
        "Staged:      {} file(s) (+{}, -{}), {} hunk(s), {} bytes ({})",
        snapshot.manifest.entries.len(),
        snapshot.manifest.total_additions,
        snapshot.manifest.total_deletions,
        parsed_diff.total_hunks,
        parsed_diff.raw_byte_len,
        storage_mode
    );

    if snapshot.manifest.entries.is_empty() {
        println!("\nNo staged changes.");
        return Ok(());
    }

    println!();
    for entry in &snapshot.manifest.entries {
        let kind = match entry.object_type {
            StagedObjectType::RegularFile => "file",
            StagedObjectType::BinaryFile => "binary",
            StagedObjectType::Symlink => "symlink",
            StagedObjectType::Submodule => "submodule",
        };
        let stats = match (entry.additions, entry.deletions) {
            (Some(a), Some(d)) => format!("+{a}/-{d}"),
            _ => kind.to_string(),
        };
        match &entry.old_path {
            Some(old) => println!(
                "  {}  {} -> {} ({}, {})",
                entry.status.as_code(),
                old.display_lossy(),
                entry.path.display_lossy(),
                kind,
                stats
            ),
            None => println!(
                "  {}  {} ({}, {})",
                entry.status.as_code(),
                entry.path.display_lossy(),
                kind,
                stats
            ),
        }
    }

    Ok(())
}
