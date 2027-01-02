# Changelog

All notable changes to **Commit** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.1] - 2027-01-02

Quality, large-repository scalability, UX settings, and ownership release for the Rust-native CLI.

### Added
- **TUI Generation Settings & quick switches:**
  - Added dedicated `Generation Settings` screen (`s`) exposing **Profile** (`Simple`, `Balanced`, `Quality`), **Message Style** (`Detailed`, `Concise`), **Strategy** (`Auto`, `Single`, `Hierarchical`), **Model**, and **Workload Policy** (`Standard`, `Extended`).
  - Distinguished session-only updates (`Enter`, plus Overview quick-cycle `p` for Profile and `t` for Style) from explicit atomic persistence (`w` / `Ctrl+S` to `config.toml`), with `Esc` canceling unsaved edits and active runs keeping their captured configuration snapshot.
- **Authoritative inline commit-message editing (`e`):**
  - Added multiline `EditMessage` screen preserving exact user-entered text verbatim with `CandidateProvenance::UserEdited`, clearing `quality_approved`, preserving the untouched original LLM candidate in collapsible revision history (`h`), never triggering auto-revision, and keeping stylistic warnings informational only.
- **Bounded internal LLM quality revision & clear ownership states:**
  - Added `CandidateProvenance` (`LlmGenerated`, `LlmRevised`, `UserEdited`), `CandidateReviewState` (`Ready`, `ReadyWithWarnings`, `RevisionSuggested`, `Invalid`), `candidate_quality_rank()` (never rewarding verbosity), and shared `check_candidate_acceptance()` across CLI and TUI.
  - Added single bounded internal LLM quality revision in single-pass generation citing exact validator findings; returns only the winning candidate and honestly marks unapproved results (`NOT QUALITY-APPROVED`) if defects remain.
  - Added review screen toggles `v` (validation details) and `h` (collapsed revision history), plus `a`/`C` accept-into-preview (warnings preserved visibly on `GitPreview`; Git approval stays strictly separate).
- **Adaptive sequential execution & live hierarchical TUI progress:**
  - Removed arbitrary default cumulative input-token, output-token, unit, and batch-count cutoffs under default `Standard` execution; finite staged snapshots execute sequentially with rendered-fit sub-file partitioning, slot-ID multistage synthesis, resumable checkpoints, and live thermal/RAM/VRAM protections.
  - Optional user-defined `Extended` / `Custom` session budgets remain strictly enforced when explicitly configured (and on legacy checkpoints).
  - Wired non-blocking phase, unit/batch progress, live stream preview, and cumulative provider-reported token updates from `HierarchicalAnalysisService` into the TUI.
- **Simplified CLI & configuration provenance:**
  - Added short flags on `commit generate` (`-p`/`--profile`, `-s`/`--style`, `-m`/`--model`, `-n`/`--count`) with practical `--help` examples.
  - Added `commit config set <key> <value>` (`profile`, `style`, `model`, `convention`, `count`, `workload`) with actionable validation errors.
  - Added `ConfigValueSource` provenance (`default`, `user config`, `repo config`, `CLI override`, `session override`) in `commit config show` text and JSON output.

### Fixed
- **Duplicate conventional type prefix at the source:** Applied shared `strip_duplicate_type_prefix` / `dedupe_repeated_conventional_prefix` across single-pass, multistage, standard, and legacy hierarchical synthesis header assemblers, and downgraded `duplicate_type_prefix` validation to an advisory warning.
- **Hierarchical `Concise` style propagation:** `MessageStyle::Concise` now emits only the concise overview paragraph in hierarchical synthesis instead of always appending a verbose bullet list.
- **Commit-message quality parity with legacy Python `v0.1.0`:**
  - Lowered default generation temperature from `0.2` to `0.1` for more deterministic, grounded output.
  - Omitted raw `-` diff bodies, AST symbols, and imports for deleted regular files when 6 or more regular files are deleted (keeping deletion counts and paths in `STAGED MANIFEST` / `DELETE-ONLY` summaries), removed raw snapshot fingerprint / HEAD OID / blob OID noise, explicitly marked renames with `RENAMED from <old>`, and emitted `COVERAGE & OMISSIONS` only when evidence is partial or omitted.
  - Refined Detailed-mode prompt rules (imperative lowercase title, commit-type guide, rename/deletion fidelity, strict `footers: []`), removed contradictory `scope` and anchoring example strings from `example_json`, aligned bullet-count instructions consistently to `1-4` across system prompt, user prompt, and JSON schema, and trimmed summary-only manifest/AST IDs when catalogs exceed 24 entries.
- **Context-window estimation and overflow safety:**
  - Switched `compute_requested_context_window()` and `estimate_prompt_envelope_tokens()` consistently to a conservative `3` chars/token heuristic so code/diff-heavy prompts do not silently exceed `num_ctx` and get truncated mid-prompt.
  - Replaced silent clamping on context overflow with explicit `SupervisorError::RequestBuildFailed` errors whenever the required context window exceeds either the model's reported capacity or `HARD_MAX_CONTEXT_TOKENS` (`16_384`), recommending `--strategy hierarchical` or reducing staged changes.
- **Renderer section-count accuracy:**
  - Updated `DIRECT DIFF EVIDENCE`, `CHANGED SYMBOLS`, and `IMPORTS` headers to report actual rendered counts alongside selected/total counts whenever deleted regular files are omitted from rendered bodies, without altering `package.stats` or `EvidenceCatalog`.
- **Validator accuracy and breaking-footer quality gate:**
  - Fixed bullet-list parsing so `in_bullet` resets at every paragraph boundary and blank line (preventing trailing prose paragraphs from merging into the preceding bullet) while preserving wrapped bullet continuation joining.
  - Detected duplicate overview text in both `BREAKING CHANGE` and `BREAKING-CHANGE` footers (even when no bullets are present) and added `breaking_footer_repeats_overview` to `QUALITY_GATE_BLOCKING_WARNING_CODES` while keeping genuine breaking-change review and formatting warnings advisory.

## [0.2.0] - 2026-12-24

First Rust-native release of **Commit** (pre-1.0), succeeding the legacy Python `v0.1.0` release.
Target platforms: **Linux `x86_64` (`x86_64-unknown-linux-gnu`)** and **Windows `x86_64` (`x86_64-pc-windows-msvc`)**.

### Added
- **Complete Rust-native rewrite** replacing the legacy Python implementation preserved on `main`.
- **Staged-only Git snapshot engine:** captures repository root, HEAD state (including unborn HEAD), staged index entries, binary/symlink/submodule metadata, and NUL-delimited filenames without reading working-tree files for staged content.
- **Streaming diff processor & Tree-sitter analysis:** parses unified diff hunks (spooling large raw diffs to temporary storage) and extracts symbols, imports, and relationships for Rust, JavaScript, TypeScript/TSX, and Python.
- **Coverage-preserving context compiler & hierarchical mode:** builds bounded, deterministic evidence packages with explicit omission accounting, deletion-subtree compaction, and optional sequential hierarchical analysis (`--strategy hierarchical`) with subsystem-balanced unit selection.
- **Local-first Ollama provider:** strict loopback-only HTTP adapter (`127.0.0.0/8`, `::1`, `localhost`) supporting streaming chat, capability inspection, installed/loaded model listing, and capability-aware `think: false` handling for thinking-capable models.
- **Resource-aware execution policies:** `Simple`, `Balanced` (default), and `Quality` profiles respecting `hard safety limits > global config > .commit.toml` precedence, resident-model VRAM accounting, active mid-stream CPU thermal pause-and-resume on Linux (`95.0°C` stop / `85.0°C` hysteresis cooldown), and atomic BLAKE3-verified checkpoints (`0600` on Unix; per-user `%APPDATA%` ACL inheritance on Windows).
- **Application-owned deterministic scope resolution:** resolves Conventional Commit scopes strictly from staged paths and optional `scope_aliases`, omits scope honestly on cross-component or unscoped root changes, and prevents models from inventing scopes (e.g., `ThisPullRequest`, `TheEvidenceScope`).
- **Commit-message generation, quality gates & regeneration:** `Detailed` (default) and `Concise` styles, Conventional Commits and `Custom` conventions, strict JSON parsing with typed truncation recovery (single bounded compact retry), deterministic validation distinguishing hard errors from quality-gate blocking warnings and formatting advisories, and multiline feedback-guided regeneration preserving original candidates.
- **Interactive terminal UI (`commit tui`):** responsive keyboard-first Ratatui interface with two-column overview, color-coded staged diff stats, animated spinner and thermal cooldown display, live formatted stream preview, split-pane candidate review (`NEEDS REVISION` quality-gate badge), clipboard copy (Wayland support on Linux; native Win32 on Windows), checkpoint recovery, and commit/push confirmation flows.
- **Human-approved Git workflows (`commit git`):** read-only `status` and `branches`, plus approval-gated `commit`, non-force `push`, `commit-push` (two separate approvals), and clean `merge` (guarded by `git merge-tree --write-tree` preflight), with `--dry-run`, exclusive `.commit-workflow.lock`, temp message files (`0600` on Unix), and redacted credential output.
- **Schema-versioned TOML configuration & diagnostics:** `commit config show|init`, `commit snapshot`, `commit models`, `commit doctor`, and `commit generate --dry-run-plan` with text and JSON output modes.
- **Native GitHub Actions CI & release workflows:** `ubuntu-latest` (`x86_64-unknown-linux-gnu` `.tar.gz`) and `windows-latest` (`x86_64-pc-windows-msvc` `.zip`) with SHA-256 checksums and overwrite protection.

### Known Limitations
- Human model-quality evaluation (`UD-01` / default model lock) is still pending; pin a model explicitly via `--model` or config.
- Local Ollama is the only implemented inference provider; no cloud/remote fallback exists.
- First-run onboarding wizard is not included yet.
- Very large single-pass diffs can still encounter occasional structured-output truncation; use `--strategy hierarchical` or `--profile quality` when needed.
- Model quality and latency vary by model and hardware; small models can still occasionally select an inaccurate commit type or `breaking` flag on large diffs (flagged by the quality gate for human revision).
- Detailed CPU/GPU thermal telemetry and active mid-stream thermal pause-and-resume are Linux-specific; Windows reports CPU temperature as unsupported and continues with pre-stage checks.
- Windows runtime permissions rely on Windows per-user NTFS ACL inheritance (`%APPDATA%` / `%TEMP%`) rather than POSIX `0600` modes; Windows builds and tests require the native `windows-latest` CI runner for full verification.
- Ollama server-side termination after client stream disconnect is best-effort.
- ARM64 and macOS release targets are not included in `v0.2.0`.

## [0.1.0] - Legacy Python Release

Previous Python-based CLI release preserved on the `main` branch (`src/commit_cli/`). Replaced in `v0.2.0` by the Rust-native implementation. See the README migration section if upgrading from the legacy Python launcher and config schema.
