# Commit

**Local-first, evidence-grounded AI Git commit assistant and human-approved Git workflow tool written in Rust.**

Commit reads only your **staged** Git index, enriches diffs with Tree-sitter structural analysis, generates commit-message candidates via a local [Ollama](https://ollama.com) instance, validates structure and evidence references deterministically, and executes Git operations (`commit`, `push`, `commit-push`, clean `merge`) **only after explicit human approval** bound to the exact repository state.

> **No silent mutations. No cloud fallback. No automatic model downloads.**  
> Every generated message is marked for human review, and every Git state change requires explicit confirmation.

## Why Commit?

Most AI commit helpers either paste raw diffs into cloud APIs, silently miss staged-vs-unstaged boundaries, let small models invent scopes/details, or run Git commands without asking. **Commit** keeps your code local, reads only the staged Git index, resolves scopes deterministically, validates outputs against grounded evidence, and requires explicit human approval for every Git mutation.

---

## Highlights

- **Staged changes only** — reads the Git index and staged object IDs; unstaged edits and untracked files are never analyzed as staged evidence.
- **Hybrid diff & AST pipeline** — streaming unified-diff parsing (spools large raw diffs to temporary storage) paired with selective **Tree-sitter** extraction for **Rust**, **JavaScript**, **TypeScript/TSX**, and **Python**.
- **Coverage-preserving context & hierarchical mode** — supports single-pass generation (`--strategy single`) and sequential hierarchical analysis (`--strategy hierarchical`) for large multi-module or deletion-heavy changes, with explicit omission tracking.
- **Schema-constrained structured output** — convention-aware JSON Schema validation (including Conventional Commit `scope` constraints), typed truncation detection with a single bounded compact retry, and capability-aware `think: false` handling for thinking-capable Ollama models.
- **Interactive terminal UI (`commit tui`)** — keyboard-first Ratatui interface with responsive two-column overview, color-coded diff stats, live spinner and formatted stream preview, candidate comparison, multiline feedback-guided regeneration, clipboard copy, checkpoint recovery, and commit/push confirmation screens.
- **Thermal-aware execution & checkpoints** — monitors the host CPU package sensor (preferring `x86_pkg_temp` / `coretemp` / `k10temp` / `cpu-thermal` over generic ACPI zones) during active inference. If CPU temperature reaches the configured stop threshold (`95.0°C` default), Commit pauses, cancels the active stream to cool down to the hysteresis threshold (`85.0°C` default), verifies the staged snapshot is unchanged, and restarts the stage automatically — retaining atomic BLAKE3-verified JSON checkpoints if cooldown times out or cycles are exhausted.
- **Human-approved Git workflows (`commit git`)** — explicit `status`, `branches`, `commit`, `push`, `commit-push` (two separate approvals), and clean `merge` (guarded by non-mutating `git merge-tree --write-tree` preflight).
- **Scriptable text & JSON output** — clean machine-readable JSON on `stdout`, diagnostics on `stderr`, plus `--dry-run-plan` and `--dry-run` inspection modes.

---

## How It Works

```mermaid
flowchart LR
    A["Staged Git Index"] --> B["Snapshot Engine"]
    B --> C["Diff Parser + Tree-sitter"]
    C --> D["Context Compiler"]
    D --> E["Policy & Model Router"]
    E --> F["Local Ollama Stream"]
    F --> G["Strict JSON Parser & Validator"]
    G --> H["Review (TUI / CLI)"]
    H -->|"Explicit Approval Only"| I["git commit / push / merge"]
```

1. **Snapshot & analysis** operate strictly on staged Git blobs (never working-tree files for staged content).
2. **Preliminary policy → context compilation → model capability check → final policy** runs acyclically before inference.
3. **Validation** separates hard errors (`Invalid`) from advisory warnings (`ValidWithWarnings`). Even `Valid` candidates require human review before committing.

For architecture navigation, submodule ownership, execution flows, and test targets, see [MODULE_MAP.md](MODULE_MAP.md).

---

## Requirements

- **Git**
- **Stable Rust toolchain + Cargo** (Edition `2024`)
- **Ollama** running locally (required for `generate` / `tui` generation; `snapshot`, `models`, `config`, `doctor`, and `git status|branches` work without inference)
- **At least one local model** installed in Ollama

```bash
rustc --version
cargo --version
git --version
ollama --version
ollama list
```

Commit never downloads, loads, or unloads models automatically. Pull a model manually if you do not already have one:

```bash
ollama pull qwen2.5-coder:3b
```

---

## Installation

### Release installers (recommended once `v0.2.1` is published)

Both scripts download the matching GitHub Release archive, verify its `.sha256` checksum, and install without administrator privileges.

**Linux (`x86_64-unknown-linux-gnu`):**

```bash
curl -fsSL https://raw.githubusercontent.com/Bookinheaven/Commit/main/install.sh | bash
```

Pin a specific release or install from a downloaded archive:

```bash
./install.sh --version v0.2.1
./install.sh --archive commit-v0.2.1-x86_64-unknown-linux-gnu.tar.gz
```

**Windows (`x86_64-pc-windows-msvc`, PowerShell):**

```powershell
irm https://raw.githubusercontent.com/Bookinheaven/Commit/main/install.ps1 | iex
```

Or run locally with options:

```powershell
.\install.ps1 -Version v0.2.1
.\install.ps1 -Archive .\commit-v0.2.1-x86_64-pc-windows-msvc.zip
```

### Prebuilt release archives (`v0.2.1`)

Download the archive for your platform plus its `.sha256` checksum from [GitHub Releases](https://github.com/Bookinheaven/Commit/releases).

**Linux (`x86_64-unknown-linux-gnu`):**

```bash
tar -xzf commit-v0.2.1-x86_64-unknown-linux-gnu.tar.gz
mkdir -p ~/.local/bin
install -m 0755 commit-v0.2.1-x86_64-unknown-linux-gnu/commit ~/.local/bin/commit
export PATH="$HOME/.local/bin:$PATH"
commit --version
```

**Windows (`x86_64-pc-windows-msvc`, PowerShell):**

```powershell
Expand-Archive -Path .\commit-v0.2.1-x86_64-pc-windows-msvc.zip -DestinationPath .\commit-v0.2.1
New-Item -ItemType Directory -Force -Path "$env:LOCALAPPDATA\Programs\Commit" | Out-Null
Copy-Item .\commit-v0.2.1\commit.exe "$env:LOCALAPPDATA\Programs\Commit\commit.exe" -Force
# Add "$env:LOCALAPPDATA\Programs\Commit" to your User PATH, then restart PowerShell:
commit.exe --version
```

### From source

```bash
cargo install --path . --locked
```

Cargo installs the binary to `~/.cargo/bin/commit` (or `%USERPROFILE%\.cargo\bin\commit.exe` on Windows). Ensure that directory is on your `PATH`.

To build without installing globally:

```bash
cargo build --release
# Binary: target/release/commit (or target/release/commit.exe on Windows)
```

To update an existing Cargo-managed installation from this checkout:

```bash
cargo install --path . --locked --force
```

### Verify installation

```bash
commit --version
commit doctor
commit config init
```

<details>
<summary><strong>Upgrading from the legacy Python version (`v0.1.0`)</strong></summary>

The Rust executable is also named `commit`. Remove or disable any legacy Python launcher first so `PATH` resolves to `~/.cargo/bin/commit`.

1. **Locate existing `commit` executables:**
   ```bash
   type -a commit
   ls -l "$(command -v commit)"
   readlink -f "$(command -v commit)"
   ```
   Remove the old installation via its package manager, or delete its launcher only after verifying it belongs to the legacy Python tool. (Earlier dev setups used `~/.local/bin/commit` and a dedicated venv at `~/.local/share/commit-ai/venv` — verify before removing.)

2. **Back up incompatible legacy config** (`~/.config/commit/config.toml` uses a different schema; Commit refuses to overwrite or misinterpret it):
   ```bash
   if [ -f "$HOME/.config/commit/config.toml" ]; then
     mv "$HOME/.config/commit/config.toml" \
       "$HOME/.config/commit/config.toml.python-backup.$(date +%Y%m%d-%H%M%S)"
   fi
   ```

3. **Install & initialize Rust config:**
   ```bash
   cargo install --path . --locked
   commit --version
   commit config init
   commit config show
   ```

</details>

---

## Quick Start

Stage your changes as usual, then launch the interactive TUI or generate headlessly:

```bash
git add -p
commit tui
```

Or run headless:

```bash
commit generate --model qwen2.5-coder:3b
```

---

## Interactive Terminal UI (`commit tui`)

```bash
commit tui
commit tui --path /path/to/repository
```

| Screen / Action | Key(s) | Description |
|---|---|---|
| Overview | `Enter` / `g` | Generate commit-message candidate(s) from staged changes |
| Overview / Review | `s` | Open **Generation Settings** (Profile, Style, Strategy, Model, Workload; `Enter` session-only, `w`/`Ctrl+S` save default, `Esc` cancel) |
| Overview | `p` | Quick-cycle **Profile** (`Simple` / `Balanced` / `Quality`, session-only) |
| Overview | `t` | Quick-toggle **Message Style** (`Detailed` / `Concise`, session-only) |
| Overview / Review | `m` | Open local model selector |
| Overview / Paused / Error | `R` | Open checkpoint recovery screen |
| Generation | `p` / `P` | Graceful pause / cancel-and-pause (saves checkpoint; shows live unit/batch/token progress & preview) |
| Review | `↑`/`k`, `↓`/`j` | Navigate generated candidates |
| Review | `PgUp`/`K`, `PgDn`/`J` | Scroll candidate message & diagnostics |
| Review | `e` | Open inline multiline **Edit Message** (`USER EDITED`, exact text preserved verbatim; `Ctrl+S`/`Alt+Enter` save) |
| Review | `r` | Open multiline **Regenerate With Feedback** (`Enter` newline, `Ctrl+S`/`Alt+Enter` submit) |
| Review | `c` | Copy full commit message (subject + body + footers, or exact user-edited text) |
| Review | `a` / `C` | Accept & preview `git commit` (warnings stay visible; Git approval remains separate) |
| Review | `U` | Accept, commit, and push with **two separate approvals** |
| Review | `v` | Toggle full validation warnings & evidence details |
| Review | `h` | Toggle collapsed revision history (show earlier parent/LLM revisions) |
| Recovery | `Enter`/`r`, `d` | Resume selected eligible checkpoint / discard (asks confirm) |
| Global | `Esc`, `Ctrl+C`, `?`, `q` | Back/cancel, force cancel (or quit when idle), help, quit |

Review badges clearly separate LLM quality ownership from user-authored edits: **`READY FOR REVIEW`** (LLM candidate passed the quality gate), **`READY WITH WARNINGS`** (minor advisories), **`NOT QUALITY-APPROVED`** (LLM revision did not clear quality findings — revise, edit, or accept draft explicitly), **`USER EDITED`** (user-authored exact text; stylistic warnings are informational only), and **`INVALID`** (structural/integrity failure).

---

## CLI Reference

| Command | Purpose |
|---|---|
| `commit tui [--path <DIR>]` | Launch interactive Ratatui interface |
| `commit generate [OPTIONS]` | Generate candidate(s) without mutating Git state |
| `commit snapshot [--format text\|json]` | Inspect staged Git snapshot without calling AI models |
| `commit models [--format text\|json]` | List local Ollama availability, installed, and loaded models (read-only) |
| `commit config [show\|set\|init]` | Inspect effective config with source provenance, save defaults, or write default TOML config |
| `commit doctor [--format text\|json]` | Run sanitized Git, Ollama, hardware, and config diagnostics |
| `commit git <SUBCOMMAND>` | Read-only inspection or human-approved Git operations |

### Common `commit generate` options

| Option | Default | Values / Notes |
|---|---|---|
| `--path <PATH>` | `.` | Path inside the target Git repository |
| `-m`, `--model <MODEL>` | configured | Explicitly pin a local Ollama model ID |
| `-p`, `--profile <PROFILE>` | `balanced` | `simple`, `balanced`, `quality` (controls analysis depth, effort, and preferred batch sizing — not max repository size) |
| `-s`, `--style <STYLE>` | `detailed` | `detailed` (subject + overview + bullets) or `concise` (subject + short overview) |
| `--convention <CONV>` | `conventional` | `conventional` (Conventional Commits) or `custom` |
| `--strategy <STRATEGY>` | `auto` | `auto` (matches dry-run planner), `single`, or `hierarchical` |
| `--workload <WORKLOAD>` | `standard` | `standard` (adaptive sequential, no arbitrary cumulative cutoff), `extended`, or `custom` (optional explicit user-defined session budgets) |
| `--approve-extended-workload` | off | Explicitly approve the optional finite `extended`/`custom` envelope for this run |
| `--max-workload-input-tokens <N>` | mode default | Finite cumulative input-token cap (`extended`/`custom`) |
| `--max-workload-output-tokens <N>` | mode default | Finite cumulative output-token cap (`extended`/`custom`) |
| `--max-workload-duration-secs <N>` | mode default | Finite cumulative deadline in seconds (`extended`/`custom`) |
| `--max-workload-units <N>` | mode default | Finite max analysis units (`extended`/`custom`) |
| `--max-workload-batches <N>` | mode default | Finite max sequential batches (`extended`/`custom`) |
| `--resume <OP_ID>` | none | Strictly resume a compatible checkpointed hierarchical operation by ID |
| `-n`, `--count <1-5>` | `1` | Sequential candidate count (no invented ranking score) |
| `--context <TEXT>` | none | Optional developer note (isolated from untrusted repo content) |
| `--dry-run-plan` | off | Print planned analysis units, estimated input tokens, and limits without inference |
| `--format <FORMAT>` | `text` | `text` or `json` |

Examples:

```bash
# Quick generation with short flags
commit generate -p quality -s concise
commit generate -p simple -m qwen2.5-coder:3b

# Save persistent defaults and inspect effective config with source provenance
commit config set profile quality
commit config set style concise
commit config show

# Preview strategy and estimated prompt size with zero model calls
commit generate --strategy hierarchical --dry-run-plan --format json

# Generate a concise commit message with explicit context
commit generate -s concise --context "Part of the auth token refactor"

# Generate 3 sequential candidates as machine-readable JSON
commit generate -m qwen2.5-coder:3b -n 3 --format json
```

### Human-approved Git workflows (`commit git`)

Read-only inspection:

```bash
commit git status
commit git status --format json
commit git branches --format json
```

State-changing commands require interactive confirmation or `--yes`, support `--dry-run` with zero mutations, and refuse non-interactive execution without `--yes`:

```bash
commit git commit --message "feat(auth): add token refresh" --dry-run
commit git commit --message-file message.txt
commit git push --remote origin --branch main
commit git commit-push --message "feat(auth): add token refresh"
commit git merge feature-branch --dry-run
commit git merge feature-branch
```

- `commit` commits **only** the existing staged index (no auto-staging, `--amend`, or `--no-verify`).
- `push` uses ordinary non-force fast-forward semantics only.
- `commit-push` requires **separate approvals** for commit and push; cancelling or failing push preserves the local commit.
- `merge` runs a non-mutating `git merge-tree --write-tree` preflight first and rejects dirty working trees, unfinished operations, unrelated histories, and conflicting merges.

---

## Configuration

### Generation Profiles vs. Workload Policies

Commit separates three independent layers so large commits can be analyzed safely without arbitrary repository-size rejections:

- **Generation profile** (`--profile simple|balanced|quality`): controls *how deeply* Commit analyzes each request (effort, context richness, preferred batch sizing, and per-request input/output allowance) — **not** maximum repository size.
- **Workload policy** (`--workload standard|extended|custom`):
  - **`standard` (default — adaptive sequential execution):** imposes **no arbitrary cumulative** input-token, output-token, unit, or batch-count cutoff. The finite staged snapshot defines total work; Commit partitions oversized units to fit the model context window and processes batches sequentially under live thermal/RAM/VRAM protections and resumable checkpoints.
  - **`extended` / `custom` (optional user-defined session budgets):** when you explicitly configure finite cumulative limits (`--max-workload-*`), Commit enforces them strictly, pauses cleanly if reached, and requires explicit approval to expand.
- **Per-request & hardware safety** (`HardSafetyLimits`, model context window, thermal/RAM/VRAM limits): always enforced strictly regardless of workload mode.

To place an explicit finite session ceiling on a run:

```bash
commit generate --profile balanced --workload extended --approve-extended-workload
```

#### Reference Budget Tiers & Optional Explicit Caps

| Policy / Ceiling | Max Input Tokens | Max Output Tokens | Max Duration | Max Units | Max Batches | Max Requests | Concurrency |
|---|---:|---:|---:|---:|---:|---:|---:|
| `Standard` (default) | adaptive (none) | adaptive (none) | adaptive (none) | adaptive (none) | adaptive (none) | adaptive (none) | `1` |
| Advisory tier (`Simple`) | `24,576` | `2,304` | `180s` | `12` | `2` | `13` | `1` |
| Advisory tier (`Balanced`) | `65,536` | `5,120` | `300s` | `96` | `8` | `97` | `1` |
| Advisory tier (`Quality`) | `131,072` | `10,240` | `600s` | `320` | `16` | `321` | `1` |
| `Extended` (optional) | `524,288` | `32,768` | `3,600s` | `256` | `64` | `288` | `1` |
| `Custom` (optional) | user-set (finite) | user-set (finite) | user-set (finite) | user-set (finite) | user-set (finite) | auto / user-set | `1` |
| Absolute ceiling (`WorkloadSafetyCeilings` for explicit caps) | `2,097,152` | `131,072` | `7,200s` | `512` | `128` | `600` | `1` |

*Per-request input/output limits, model context windows, and hardware/thermal protections remain governed by the generation profile and hard safety limits in every mode. Legacy checkpoints that saved an explicit `Extended`/`Custom` envelope (such as `op-1798630820303`) continue to enforce that saved envelope strictly on resume without silently relaxing it.*

#### Approval, Progress, Cancellation & Recovery

- **Approval binding:** `--approve-extended-workload` (CLI) or `e` (TUI) binds approval to the exact `(mode, profile, model_id, snapshot_fingerprint, limits)` envelope. Missing approval makes zero model calls.
- **Sequential progress & budgets:** Batches execute strictly sequentially (`concurrency = 1`). Progress tracks completed/pending units, batches, sub-file partitions, changed-line coverage, requests, and cumulative input/output/elapsed budgets.
- **Cancellation (`Ctrl+C` / `p`):** Pressing `Ctrl+C` (or `p` in TUI) stops cleanly and saves a resumable `Paused` checkpoint (`interruption_kind = UserCancelled`) preserving all completed summaries and exact cumulative counters.
- **Resume (`--resume <OP_ID>`):** Reuses completed analysis units, Stage-A synthesis chunks, Stage-B header, and completed correction chunks without replay. Resume strictly rejects mismatched repository, snapshot, profile, model, `unit_plan_fingerprint`, or unapproved budget escalations without modifying the checkpoint.
- **Custom resume flags:** When resuming a `custom` checkpoint, pass matching `--workload custom` and `--max-workload-*` flags; passing `standard` fails cleanly with the saved limits rather than silently clamping them.
- **Budget, deadline & thermal halts:** Exhausting cumulative tokens, requests, or deadline pauses/fails safely with the checkpoint retained. Thermal warning (`85.0°C`) tightens batch sizing/budgets (`Elevated`); reaching the stop threshold (`95.0°C`) or `Critical` pressure pauses execution safely.

#### Coverage & Synthesis Quality Reports

- **Rendered-fit partitioning:** Oversized units are verified against the actual rendered prompt envelope and split along multi-file → AST/hunk → contiguous line-range boundaries so no hunk is silently dropped.
- **Changed-line completeness:** `is_complete = true` requires `omitted_hunks == 0`, `omitted_changed_lines == 0`, `changed_line_gap_count == 0`, `duplicate_changed_line_assignments == 0`, and zero indivisible omissions. Completed units alone do **not** imply complete coverage, and incomplete candidates remain ineligible for Git commit approval.
- **Bounded synthesis & corrections:** Stage-A chunks use stable `slot_id` mappings (`{"results":[{"slot_id":"...","bullet":"..."}]}`) enforcing exact set equality (4 slots/chunk for `<=4B` models, up to 8 for larger). Stage-B generates header/overview only. Cross-slot mismatches run in bounded, checkpointed `slot_id`-keyed correction chunks; failed corrections preserve the original bullet and warning.
- **Read-only generation:** `commit generate` never stages, commits, pushes, or modifies Git state.

#### Manual Testing Guide (Small Local Repository)

No large repository is needed to verify every Extended/Custom workflow path:

1. **Create a small test repo (e.g., 4–6 small files):**
   ```bash
   mkdir -p /tmp/commit_wl_test && cd /tmp/commit_wl_test
   git init -b main && git config user.name Test && git config user.email t@example.com
   echo seed > README.md && git add . && git commit -m "init"
   for i in 1 2 3 4; do mkdir -p src/m$i; printf "pub fn f%d() -> u32 { %d }\n" $i $i > src/m$i/lib.rs; done
   git add .
   ```
2. **Preview without calling any model:**
   ```bash
   commit generate --profile balanced --workload extended --model qwen2.5-coder:3b --strategy hierarchical --dry-run-plan --format json
   ```
3. **Confirm unapproved Extended fails closed (0 model calls):**
   ```bash
   commit generate --profile balanced --workload extended --model qwen2.5-coder:3b --strategy hierarchical
   ```
4. **Run with explicit Custom limits (low duration/token caps test limits safely):**
   ```bash
   commit generate --profile balanced --model qwen2.5-coder:3b --strategy hierarchical \
     --workload custom --max-workload-input-tokens 65536 --max-workload-output-tokens 4096 \
     --max-workload-duration-secs 300 --max-workload-units 16 --max-workload-batches 4 \
     --approve-extended-workload
   ```
5. **Test cancellation & checkpoint recovery:** Press `Ctrl+C` after the first unit finishes, note the printed `Operation: op-...` ID and `Resume hint`, then resume with the same `--model`, `--profile`, `--workload`, and `--max-workload-*` flags plus `--resume <op-id>`. Verify `Reused:` is non-zero and completed units are not replayed.
6. **Test safety rejections on the saved checkpoint:** Try resuming with a different `--model` or a larger `--max-workload-input-tokens` without `--approve-extended-workload` — both fail with zero model calls and leave the checkpoint untouched.
7. **Test in TUI:** Run `commit tui --path /tmp/commit_wl_test`, press `R` to inspect/resume checkpoints, `p` to pause cleanly, or `e` on an over-budget error screen to explicitly approve `Extended`. Clean up with `rm -rf /tmp/commit_wl_test`.

#### Known Extended-Workload Limitations

- Large 76-file / 168-unit commits take ~15–20 minutes sequentially on laptop-class `qwen2.5-coder:3b` hardware and can pause cleanly at `95.0°C` CPU temperature.
- Preflight input/output estimates remain heuristic (`chars/3` + schema framing); actual live input on `3B` has been ~25–35% lower than estimates while output can be slightly higher.
- Small `3B` models can still produce occasional generic phrasing or cross-slot wording drift even when JSON schema and `slot_id` sets are exact; always review quality warnings before committing.
- The 76-file live Custom test (`op-1798630820303`) was intentionally stopped at `164/168` units (`13/14` batches, `126/129` partitions) and is saved cleanly for optional manual resume; live completion of those final 4 units and Stage-A/B synthesis has not been recorded yet.

Example TOML configuration:

```toml
profile = "Balanced"

[workload]
mode = "standard"

[workload.extended]
max_input_tokens = 524288
max_output_tokens = 32768
max_duration_seconds = 3600
max_analysis_units = 256
max_batches = 64
```

Repository-level `.commit.toml` may only tighten workload limits; it cannot escalate `standard` to `extended`/`custom` or weaken absolute safety ceilings (`WorkloadSafetyCeilings`).

In the TUI, press `e` on an over-budget `Error` screen to explicitly approve the displayed `Extended` envelope (never activated automatically). Approved envelopes and cumulative token/time usage are persisted in checkpoints and verified strictly on resume.

Commit uses schema-versioned TOML configuration:

- **Global config (Linux):** `$XDG_CONFIG_HOME/commit/config.toml` (defaults to `~/.config/commit/config.toml`)
- **Repository override:** `.commit.toml` inside the repository root
- **Precedence:** `hard safety limits > global config > .commit.toml`  
  Repository overrides may tighten resource/privacy limits but can **never** weaken safety ceilings, enable remote endpoints, or disable secret scanning.

```bash
commit config init
commit config show --format json
```

---

## Validation, Safety & Privacy

- **Deterministic validation ≠ semantic truth:** `Valid` means structural, convention, and evidence-reference checks passed — always review claims about behavior, breaking changes, tests, security, and performance.
- **No destructive Git operations:** Commit never runs force push (`--force` / `--force-with-lease`), hard reset, `git clean`, `--no-verify`, `--amend`, automatic staging/unstaging, automatic conflict resolution, rebase, stash/pop, cherry-pick, or LLM-generated shell commands.
- **Repository-state locking:** Mutating operations verify a repository-state fingerprint and acquire an exclusive `.commit-workflow.lock`.
- **Credential & temp-file hygiene:** Git diagnostics redact embedded URL credentials; temporary message files use `0600` permissions on Unix and are cleaned up automatically.
- **Prompt isolation & checkpoints:** Repository content is marked as untrusted input. Checkpoints use atomic JSON writes with BLAKE3 integrity verification and avoid storing raw diffs, source blobs, or rendered prompts by default.
- **Honest external limits:** Commit enforces its own context, concurrency, timeout, and scheduling budgets. Server-side GPU VRAM, OS throttling, and Ollama termination after HTTP stream disconnect are **best-effort / observational** only.

---

## Current Limitations

- **Single provider:** Local Ollama is the currently implemented inference provider; remote/cloud providers are not part of this local-first workflow.
- **Language coverage:** Tree-sitter structural enrichment currently supports Rust, JavaScript, TypeScript/TSX, and Python. Other languages remain represented by diff evidence without AST enrichment.
- **Approximate token estimates:** Preliminary context-budgeting uses character-based heuristics; actual provider-reported counts can be higher due to chat templates and system framing.
- **Platform telemetry:** Hardware/thermal telemetry is strongest on Linux (with `nvidia-smi` for NVIDIA GPUs and sysfs thermal zones). Other platforms may report partial or unavailable readings.
- **Large single-pass diffs:** Very large diffs may truncate under smaller output budgets; use `--strategy hierarchical` or `--profile quality` when needed.
- **Default model selection:** No universal winner has been locked across all hardware — pin your preferred local model via `--model` or config.

---

## Supported Platforms

| Platform / Target | Archive | Status for `v0.2.1` |
|---|---|---|
| **Linux `x86_64` (`x86_64-unknown-linux-gnu`)** | `.tar.gz` | Verified locally (build, tests, release archive, checksum, smoke tests) |
| **Windows `x86_64` (`x86_64-pc-windows-msvc`)** | `.zip` (`commit.exe`) | Native `windows-latest` CI/release workflow configured; awaiting first CI run verification |

*ARM64 and macOS release targets are not included in `v0.2.1`.*

## Troubleshooting

- **`commit` runs the old Python version:** Check `type -a commit` and remove/disable the legacy launcher or adjust `PATH` so `~/.cargo/bin` comes first.
- **`Ollama unavailable`:** Confirm Ollama is running locally on loopback (`http://127.0.0.1:11434`) via `ollama list` and `commit doctor`.
- **Large diff truncates or shows `RevisionSuggested`:** Quality warnings never block explicit acceptance (`a`/`C`). To improve the message, re-run with `--strategy hierarchical` or `--profile quality`, or press `r` in `commit tui` to revise with feedback.
- **CPU thermal pause during generation:** Commit pauses automatically at `95.0°C` and resumes once cooled to `<= 85.0°C`. Let the machine cool, switch to a smaller model, or use `--profile simple`.
- **Incompatible legacy `config.toml`:** Back up `~/.config/commit/config.toml` and run `commit config init`.

## Contributing & Reporting Issues

Report bugs or feature requests on [GitHub Issues](https://github.com/Bookinheaven/Commit/issues). Before submitting a pull request, run the development checks below. Please do not include private diffs, tokens, or secrets in issue reports.

## License

Licensed under the [MIT License](LICENSE). Copyright (c) 2026 BurnKnuckle.

---

## Development

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

Tests are organized into six deterministic layers (Unit, Component Integration, Git Integration, Generation Contracts, TUI, and End-to-End Journeys) with no Ollama server or model downloads required. GitHub Actions CI runs every layer on both Linux `x86_64` and Windows `x86_64` MSVC on pushes, pull requests, and manual dispatches.

Optional live-Ollama smoke tests are explicitly opt-in (`#[ignore]`):

```bash
cargo test --locked -- --ignored
```

Run reproducible benchmark validation checks (synthetic fixtures only, no model downloads):

```bash
python3 -m unittest benchmarks/tests/test_m3_6_extractor.py -v
python3 -m benchmarks.validate_benchmarks
```

---

## Uninstall

### Release installer (`install.sh` / `install.ps1`)

**Linux (`x86_64`):**

```bash
curl -fsSL https://raw.githubusercontent.com/Bookinheaven/Commit/main/uninstall.sh | bash
```

Preview first or also remove config and checkpoints:

```bash
./uninstall.sh --dry-run
./uninstall.sh --purge
```

**Windows (`x86_64`, PowerShell):**

```powershell
irm https://raw.githubusercontent.com/Bookinheaven/Commit/main/uninstall.ps1 | iex
```

Preview first or also remove config and checkpoints:

```powershell
.\uninstall.ps1 -DryRun
.\uninstall.ps1 -Purge
```

### Installed via Cargo

```bash
cargo uninstall commit
```

By default, uninstalling removes only the `commit` executable (and the Windows User `PATH` entry for release installs). It leaves your configuration, checkpoints, legacy backups, Ollama installation, and downloaded models intact unless you pass `--purge` / `-Purge`.
