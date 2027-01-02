//! Clap CLI argument and subcommand definitions.

use clap::{Parser, Subcommand, ValueEnum};
use commit::app::OutputFormat;
use commit::generation::{CommitConvention, MessageStyle};
use commit::policy::{ResourceProfile, WorkloadMode};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum FormatArg {
    Text,
    Json,
}

impl From<FormatArg> for OutputFormat {
    fn from(v: FormatArg) -> Self {
        match v {
            FormatArg::Text => OutputFormat::Text,
            FormatArg::Json => OutputFormat::Json,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ProfileArg {
    Simple,
    Balanced,
    Quality,
}

impl From<ProfileArg> for ResourceProfile {
    fn from(v: ProfileArg) -> Self {
        match v {
            ProfileArg::Simple => ResourceProfile::Simple,
            ProfileArg::Balanced => ResourceProfile::Balanced,
            ProfileArg::Quality => ResourceProfile::Quality,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum WorkloadArg {
    /// Default per-profile cumulative budgets.
    Standard,
    /// Large-commit cumulative budgets (requires explicit approval).
    Extended,
    /// Bounded user-configured cumulative budgets (requires explicit approval).
    Custom,
}

impl From<WorkloadArg> for WorkloadMode {
    fn from(v: WorkloadArg) -> Self {
        match v {
            WorkloadArg::Standard => WorkloadMode::Standard,
            WorkloadArg::Extended => WorkloadMode::Extended,
            WorkloadArg::Custom => WorkloadMode::Custom,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum ConventionArg {
    Conventional,
    Custom,
}

impl From<ConventionArg> for CommitConvention {
    fn from(v: ConventionArg) -> Self {
        match v {
            ConventionArg::Conventional => CommitConvention::ConventionalCommits,
            ConventionArg::Custom => CommitConvention::Custom,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum StyleArg {
    Detailed,
    Concise,
}

impl From<StyleArg> for MessageStyle {
    fn from(v: StyleArg) -> Self {
        match v {
            StyleArg::Detailed => MessageStyle::Detailed,
            StyleArg::Concise => MessageStyle::Concise,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum StrategyArg {
    /// Follow the dry-run planner (single-pass when sufficient, hierarchical when needed).
    Auto,
    /// Force single-pass generation.
    Single,
    /// Force sequential hierarchical analysis and synthesis.
    Hierarchical,
}

#[derive(Parser)]
#[command(
    name = "commit",
    version,
    about = "Local-first AI Git commit assistant",
    after_help = "Examples:\n  commit tui\n  commit generate -p quality -s concise\n  commit generate -p simple -m qwen2.5-coder:3b\n  commit config show\n  commit config set profile quality\n  commit config set style concise\n  commit doctor"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Launch the interactive keyboard-first terminal interface.
    Tui {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Generate commit-message candidate(s) from staged changes without committing.
    #[command(
        after_help = "Examples:\n  commit generate\n  commit generate -p quality -s concise\n  commit generate -p simple -m qwen2.5-coder:3b\n  commit generate --strategy hierarchical --dry-run-plan"
    )]
    Generate {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Explicitly pin a local model identifier.
        #[arg(short = 'm', long)]
        model: Option<String>,
        /// Resource profile controlling analysis depth and per-request effort (not max repo size).
        #[arg(short = 'p', long, value_enum)]
        profile: Option<ProfileArg>,
        /// Optional operational budget mode (`standard` = adaptive, no arbitrary cumulative limit; `extended`/`custom` = explicit finite session budgets).
        #[arg(long, value_enum)]
        workload: Option<WorkloadArg>,
        /// Explicitly approve an opt-in Extended/Custom finite session budget for this run.
        #[arg(long)]
        approve_extended_workload: bool,
        /// Optional user-defined cumulative input-token budget (pauses safely when reached).
        #[arg(long)]
        max_workload_input_tokens: Option<u64>,
        /// Optional user-defined cumulative output-token budget (pauses safely when reached).
        #[arg(long)]
        max_workload_output_tokens: Option<u64>,
        /// Optional finite operation deadline (seconds) for Extended/Custom workload modes.
        #[arg(long)]
        max_workload_duration_secs: Option<u64>,
        /// Optional finite max analysis units for Extended/Custom workload modes.
        #[arg(long)]
        max_workload_units: Option<usize>,
        /// Optional finite max sequential batches for Extended/Custom workload modes.
        #[arg(long)]
        max_workload_batches: Option<usize>,
        /// Number of sequential candidates to generate (1-5).
        #[arg(short = 'n', long)]
        count: Option<usize>,
        /// Optional developer-supplied context note.
        #[arg(long)]
        context: Option<String>,
        /// Commit convention mode.
        #[arg(long, value_enum)]
        convention: Option<ConventionArg>,
        /// Commit message detail style (default: detailed).
        #[arg(short = 's', long, value_enum)]
        style: Option<StyleArg>,
        /// Execution strategy (default: auto, matching `--dry-run-plan`).
        #[arg(long, value_enum, default_value_t = StrategyArg::Auto)]
        strategy: StrategyArg,
        /// Print the dry-run analysis plan without calling any AI model.
        #[arg(long)]
        dry_run_plan: bool,
        /// Strictly resume an existing checkpointed hierarchical operation by ID.
        #[arg(long)]
        resume: Option<String>,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect the current staged Git snapshot without invoking AI models.
    Snapshot {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect local Ollama availability, installed models, and loaded models.
    Models {
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Inspect or initialize schema-versioned TOML configuration.
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommands>,
        /// Path inside the target Git repository (for resolving `.commit.toml`).
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Run sanitized environment, Git, Ollama, and configuration diagnostics.
    Doctor {
        /// Path inside the target Git repository.
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Output format.
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Human-approved Git workflow operations (status, branches, commit, push, commit-push, merge).
    Git {
        #[command(subcommand)]
        action: GitCommands,
    },
}

#[derive(Subcommand)]
pub(crate) enum GitCommands {
    /// Inspect read-only repository status, remotes, divergence, and recent commits.
    Status {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// List local branches with upstream and ahead/behind counts.
    Branches {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Create a Git commit from the existing staged index (requires explicit approval).
    Commit {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, conflicts_with = "message_file")]
        message: Option<String>,
        #[arg(long, conflicts_with = "message")]
        message_file: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Push existing local commits without force flags (requires explicit approval).
    Push {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Commit staged changes and then separately approve pushing the new commit.
    CommitPush {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, conflicts_with = "message_file")]
        message: Option<String>,
        #[arg(long, conflicts_with = "message")]
        message_file: Option<PathBuf>,
        #[arg(long)]
        remote: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
    /// Merge <source-branch> into the current branch after clean merge-tree preflight.
    Merge {
        source_branch: String,
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long, value_enum, default_value_t = FormatArg::Text)]
        format: FormatArg,
    },
}

#[derive(Subcommand)]
pub(crate) enum ConfigCommands {
    /// Display sanitized effective configuration and the source of each setting.
    Show,
    /// Save a supported user default preference (`profile`, `style`, `model`, `convention`, `count`, `workload`).
    Set {
        /// Setting key (`profile`, `style`, `model`, `convention`, `count`, `workload`).
        key: String,
        /// New value for the setting.
        value: String,
    },
    /// Write a default global configuration file safely.
    Init {
        /// Overwrite an existing configuration file.
        #[arg(long)]
        force: bool,
    },
}
