# Commit

**Commit** is a local-first, AI-powered Git commit-message assistant written in Rust. It analyzes the changes staged in Git, builds an evidence-grounded context, generates commit-message candidates using a locally running Ollama model, and validates the results against the selected commit convention.

Commit is a message assistant—not a Git commit executor. You review the generated message and run `git commit` yourself.

## Features

- **Staged changes only:** analyzes the Git index, not unstaged edits or untracked files.
- **Structured diff processing:** parses file changes and unified diff hunks, with large raw diffs spooled to temporary storage.
- **Structural analysis:** uses Tree-sitter for Rust, JavaScript, TypeScript/TSX, and Python.
- **Evidence-based context:** selects relevant diffs, symbols, and relationships within a configurable preliminary budget, while recording omissions.
- **Local Ollama integration:** discovers installed and loaded models and streams generation responses.
- **Resource-aware policies:** considers available hardware telemetry, model metadata, and runtime resource pressure.
- **Commit conventions:** supports Conventional Commits and configurable custom rules.
- **Candidate validation:** checks structure, convention compliance, and evidence references. Semantic correctness still requires human review.
- **Safe execution:** supports cancellation, snapshot invalidation checks, and checkpoint-based recovery.
- **Text and JSON output:** suitable for interactive terminal use and scripting.

## Requirements

For a source installation, you need:

- Git.
- A stable Rust toolchain with Cargo (the project uses Rust Edition 2024).
- Ollama installed and running locally for AI generation.
- At least one model already installed in Ollama.

The snapshot and diagnostic commands do not require a working Ollama installation. Generation does.

Check the tools:

```bash
rustc --version
cargo --version
git --version
ollama --version
ollama list
```

Commit does not automatically download, load, or unload models. Install Ollama models yourself when needed. For example, to install a model manually:

```bash
ollama pull qwen2.5-coder:3b
```

Use a model already present in `ollama list` if you do not want to download anything.

## Replacing the legacy Python version

The Rust application installs an executable also named `commit`. Remove or disable the old Python launcher before installing the Rust binary; otherwise your shell may continue to run the old executable because of `PATH` ordering.

### 1. Find every existing `commit` executable

Run:

```bash
type -a commit
command -v commit
```

If the command resolves to a symlink or script, inspect it before removing anything:

```bash
ls -l "$(command -v commit)"
readlink -f "$(command -v commit)"
file "$(readlink -f "$(command -v commit)")"
```

Remove the old installation using the same method that installed it (for example, its package manager), or remove its dedicated launcher only after confirming that it belongs to the legacy Python application.

The previous development setup used a dedicated virtual environment at:

```text
~/.local/share/commit-ai/venv
```

That path may not exist on every machine. Delete it only after verifying that it is the old Commit application's private environment and that no other application uses it. Do not delete a shared Python environment.

For example, **only if inspection confirms these are the legacy Commit-owned paths**, remove the old launcher and its dedicated virtual environment:

```bash
rm -f ~/.local/bin/commit
rm -rf ~/.local/share/commit-ai/venv
```

If your old launcher is somewhere else, use its actual path instead. Do not run these commands blindly.

### 2. Preserve the legacy Python configuration

The old Python application may have created:

```text
~/.config/commit/config.toml
```

The Rust application uses the same default config filename but a different schema. The Rust CLI intentionally refuses to silently interpret or overwrite an incompatible legacy file.

No automatic migration is provided. Back up the old file by moving it aside before initializing the Rust configuration:

```bash
if [ -f "$HOME/.config/commit/config.toml" ]; then
  backup="$HOME/.config/commit/config.toml.python-backup.$(date +%Y%m%d-%H%M%S)"
  mv "$HOME/.config/commit/config.toml" "$backup"
  printf 'Legacy config preserved at: %s\n' "$backup"
fi
```

This preserves the old settings for reference but does not import them into the Rust application. Do not delete the backup until you are certain you no longer need it.

### 3. Install the Rust application

From the root of this Rust repository—the directory containing `Cargo.toml` and `Cargo.lock`—run:

```bash
cargo install --path . --locked
```

Cargo normally installs the executable to:

```text
~/.cargo/bin/commit
```

Make sure that directory is on your `PATH`. For the current Bash session:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
```

To make the change permanent, add that export to the startup file for your shell, then open a new terminal.

### 4. Verify the Rust executable is selected

Run:

```bash
type -a commit
command -v commit
commit --help
commit doctor
```

The resolved executable should be the Rust installation under `~/.cargo/bin/commit`, not the old Python launcher. If another executable appears first, correct your `PATH` or remove the confirmed legacy launcher.

### 5. Initialize Rust configuration

After the legacy config has been backed up:

```bash
commit config init
commit config show
```

The default resource profile is **Balanced**. Configuration is stored in the platform's user configuration directory. On Linux, the default is `$XDG_CONFIG_HOME/commit/config.toml` when `XDG_CONFIG_HOME` is set, otherwise `~/.config/commit/config.toml`.

## Build and install from source

To build without installing:

```bash
cargo build --release
```

The executable is:

```text
target/release/commit
```

To install or update the Cargo-managed executable from the current checkout:

```bash
cargo install --path . --locked --force
```

Use `--force` only when intentionally replacing an existing Cargo-managed installation with the build from this checkout.

## Usage

### Inspect staged changes

```bash
commit snapshot
commit snapshot --format json
```

### Discover local models

```bash
commit models
commit models --format json
```

This is read-only. It does not download or load models.

### Check the environment

```bash
commit doctor
commit doctor --format json
```

### Generate a commit-message candidate

```bash
commit generate --model qwen2.5-coder:3b --count 1
```

Generate using the configured model and profile:

```bash
commit generate
```

Choose a resource profile or output format:

```bash
commit generate --profile balanced --format text
commit generate --profile quality --format json
```

Provide additional developer context:

```bash
commit generate --context "This change is part of the authentication refactor"
```

Generate more than one candidate explicitly:

```bash
commit generate --model qwen2.5-coder:3b --count 3
```

Candidate generation is sequential. Commit does not automatically rank candidates by an invented quality score.

### Configuration

```bash
commit config show
commit config init
```

Repository-specific configuration can be stored in `.commit.toml`. Repository settings may tighten permitted limits but cannot override application safety and privacy restrictions.

For command-specific options, use:

```bash
commit --help
commit generate --help
commit config --help
```

## Output and validation

Text mode prints the commit-message candidate in a copy-friendly form. Diagnostics and review warnings are written separately to standard error where applicable. JSON mode is intended for scripts and emits structured output on standard output.

A candidate marked `Valid` has passed the implemented structural, convention, and evidence-reference checks. It is **not proof of semantic correctness**. Review every generated message before using it, especially claims about behavior changes, breaking changes, tests, security, and performance.

## Safety and privacy

- Commit reads staged Git state and staged Git objects for analysis.
- Unstaged changes and untracked files are not included as staged evidence.
- Commit does not run `git add`, `git reset`, `git commit`, or `git push`.
- Local Ollama is the initial inference provider. There is no silent cloud fallback.
- Commit does not download models automatically.
- Repository content is treated as untrusted input when constructing prompts.
- Checkpoints avoid storing raw diffs, source blobs, and rendered prompts by default.
- Hardware telemetry is observational; Commit cannot enforce operating-system or GPU memory/temperature limits.

## Current limitations

- The current interface is a headless CLI; an interactive TUI and first-run onboarding are not yet included.
- Ollama is the implemented provider; remote/cloud providers are not part of the current local-first workflow.
- Detailed hardware telemetry is strongest on Linux with NVIDIA tooling. Other platforms and GPU vendors may report partial or unsupported observations.
- Structural parsing currently supports Rust, JavaScript, TypeScript/TSX, and Python. Other languages remain represented by their diff evidence without AST enrichment.
- Token estimates used during preliminary context compilation are approximate. Actual provider-reported token usage can be higher because prompts and model chat templates add overhead.
- Deterministic validation cannot establish the semantic truth of generated descriptions.
- The real-model smoke tests are environment-dependent; mock-based automated tests remain the reproducible baseline.

## Uninstalling the Rust version

If installed using `cargo install`, remove the Rust executable with:

```bash
cargo uninstall commit
```

This removes the Cargo-installed executable. It does not remove configuration, legacy backups, Ollama, or downloaded models.

To remove Rust configuration, inspect the actual config directory first and delete only the Commit Rust configuration files you no longer need. Do not remove legacy backups unless you are certain they are no longer required.

## Development checks

Run the project checks from the repository root:

```bash
cargo fmt --check
cargo check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

Add the project's chosen license and license file here before publishing or distributing the repository.
