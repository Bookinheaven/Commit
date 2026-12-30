# Commit — Module Map

Concise tracked navigation guide for developers and AI coding agents. Use this file to find subsystem ownership, entry points, execution flows, invariants, and tests without reading large orchestration files first.

## A. Quick Navigation

| Question | Entry point |
|---|---|
| Where does application startup begin? | `src/main.rs` (`main`, `async_main`) |
| Where does CLI command parsing begin? | `src/cli/args.rs` (`Cli`, `Commands`, `GitCommands`, `ConfigCommands`) |
| Where are Git-workflow CLI subcommands handled? | `src/cli/git_cmd.rs` (`run_git_command`) |
| Where does TUI orchestration live? | `src/tui/app.rs` (`run_tui`), `src/tui/state.rs`, `src/tui/components/` |
| Where is Git snapshot acquisition implemented (read-only)? | `src/git/` (`backend.rs`, `snapshot.rs`, `parser.rs`, `runner.rs`) |
| Where is diff parsing implemented? | `src/diff/parser.rs` (`parse_snapshot_diff`, `parse_diff_from_reader`) |
| Where is structural AST analysis implemented? | `src/analysis/` (`extractor.rs`, `grouping.rs`, `language.rs`) |
| Where is context compilation implemented? | `src/context/compiler/` (`mod.rs`, `manifest.rs`, `candidates.rs`, `hunk_selection.rs`, `budget_trim.rs`) |
| Where is context rendering implemented? | `src/context/renderer.rs` |
| Where is provider routing performed? | `src/routing/` (`router.rs`, `evaluator.rs`, `model.rs`) |
| Where are resource, VRAM, and thermal policies evaluated? | `src/policy/evaluator.rs`, `src/environment/` (`monitor.rs`, `probe.rs`) |
| Where are Ollama requests executed? | `src/provider/ollama.rs` (`OllamaProvider::stream_chat`) |
| Where does single-pass generation occur? | `src/generation/service.rs` (`generate_candidates`, `resume_candidate_generation`) |
| Where are deterministic commit scopes resolved? | `src/generation/scope.rs` |
| Where is hierarchical planning & multi-batch scheduling performed? | `src/hierarchical/partition.rs` (`build_analysis_unit_plan`, `build_analysis_batches`, `build_dry_run_plan`) |
| Where does batch execution & checkpointed orchestration occur? | `src/hierarchical/service/` (`mod.rs`, `checkpoint.rs`, `progress.rs`, `group_analysis.rs`, `partition_slice.rs`, `correction.rs`, `anchors.rs`, `helpers.rs`) |
| Where does final synthesis occur? | `src/hierarchical/service/synthesis/` (`mod.rs`, `prompt.rs`, `legacy.rs`) |
| Where is canonical validation implemented? | `src/generation/validator/` (`mod.rs`, `quality_checks.rs`) |
| Where does checkpoint storage & recovery occur? | `src/supervisor/checkpoint.rs` (`CheckpointStore`, `CheckpointExecutionMetadata`), `src/supervisor/runner/` (`mod.rs`, `controls.rs`, `transitions.rs`), `src/hierarchical/service/checkpoint.rs` |
| Where are human-approved Git operations planned and executed? | `src/git_workflow/` (`planner.rs`, `validation.rs`, `executor.rs`, `errors.rs`) |

## B. Subsystem Map

| Subsystem | Responsibility | Main Entry Points / Types | Internal Submodules |
|---|---|---|---|
| `src/cli/` | Binary-only Clap argument enums/structs and Git-workflow subcommand dispatch | `Cli`, `Commands`, `run_git_command` | `args.rs`, `git_cmd.rs` |
| `src/app/` | Headless workflow composition & strategy planning | `plan_generation_strategy`, `run_snapshot`, `run_models`, `run_doctor`, `CliOutcome` | `mod.rs` |
| `src/git/` | Read-only staged-index snapshot & blob capture | `GitBackend`, `SubprocessGitBackend`, `RepositorySnapshot` | `backend.rs`, `snapshot.rs`, `parser.rs`, `runner.rs` |
| `src/diff/` | Streaming unified-diff parsing & oversized diff spooling | `parse_snapshot_diff`, `ParsedStagedDiff`, `DiffEvidenceKind` | `parser.rs`, `model.rs`, `storage.rs` |
| `src/analysis/` | Selective Tree-sitter AST extraction (Rust, JS, TS/TSX, Python) & grouping | `analyze_staged_changes`, `StructuralAnalysis`, `EvidenceCategory` | `extractor.rs`, `grouping.rs`, `language.rs`, `model.rs` |
| `src/context/` | Budget-aware evidence selection, partial hunks, rendering | `compile_context`, `ContextPackage`, `render_context_package` | `compiler/{mod,manifest,candidates,hunk_selection,budget_trim}.rs`, `budget.rs`, `renderer.rs`, `model.rs` |
| `src/policy/` & `src/environment/` | Preliminary/final resource policy, independent workload policies (`Standard`/`Extended`/`Custom`), approval envelopes, VRAM/RAM & thermal monitoring | `evaluate_preliminary_policy_for_model`, `WorkloadMode`, `WorkloadEnvelope`, `WorkloadApproval`, `resolve_workload_limits`, `ResourceMonitor`, `SystemProbe` | `evaluator.rs`, `model.rs`, `workload.rs`, `monitor.rs`, `probe.rs` |
| `src/routing/` & `src/provider/` | Model capability routing & local-loopback Ollama streaming | `AiProvider`, `OllamaProvider`, `ProviderRequest` | `router.rs`, `evaluator.rs`, `ollama.rs`, `endpoint.rs`, `model.rs` |
| `src/generation/` | Single-pass generation, feedback regeneration, scopes, canonical validation | `generate_candidates`, `resume_candidate_generation`, `validate_candidate_with_style`, `find_internal_metadata_leak` | `service.rs`, `prompt.rs`, `parser.rs`, `scope.rs`, `validator/{mod,quality_checks}.rs`, `model.rs` |
| `src/hierarchical/` | Multi-batch sequential group analysis, sub-file partitioning, aggregation, synthesis | `HierarchicalAnalysisService::execute`, `execute_resume`, `build_analysis_unit_plan`, `build_analysis_batches` | `partition.rs`, `model.rs`, `service/{mod,checkpoint,progress,group_analysis,partition_slice,correction,anchors,helpers}.rs`, `service/synthesis/{mod,prompt,legacy}.rs` |
| `src/supervisor/` | Stage lifecycle state machine, cancellation, thermal cooldown, BLAKE3 checkpoints | `ExecutionSupervisor`, `ExecutionControls`, `CheckpointStore`, `CheckpointRecord`, `CheckpointExecutionMetadata` | `checkpoint.rs`, `lifecycle.rs`, `runner/{mod,controls,transitions}.rs` |
| `src/git_workflow/` | Explicit human-approved `commit`, `push`, `commit-push`, clean `merge` | `plan_commit`, `plan_push`, `plan_merge`, `build_preview`, `execute_plan` | `planner.rs`, `validation.rs`, `executor.rs`, `model.rs`, `errors.rs` |
| `src/tui/` | Ratatui terminal UI, candidate review, feedback, checkpoint recovery | `run_tui`, `TuiState` | `app.rs`, `state.rs`, `input.rs`, `ui.rs`, `terminal.rs`, `theme.rs`, `clipboard.rs`, `components/*.rs` |

### Permitted Dependency Direction

- Lower layers (`src/git/`, `src/diff/`, `src/analysis/`, `src/context/`) never import `src/tui/`, `src/cli/`, or `src/main.rs`.
- Read-only snapshot capture (`src/git/`) remains strictly separate from mutating Git operations (`src/git_workflow/`).
- Every generation path (single-pass and hierarchical) routes final validation through `src/generation/validator/`.
- Within extracted directories (`hierarchical/service/`, `context/compiler/`, `supervisor/runner/`), `mod.rs` coordinates and leaf modules use `pub(super)` rather than widening visibility to `pub`.

## C. Execution Flows

### Normal (Single-Pass) Generation
```mermaid
flowchart LR
    Entry["main.rs / tui"] --> Plan["app::plan_generation_strategy"]
    Plan --> Snap["git -> diff -> analysis"]
    Snap --> Comp["context::compiler"]
    Comp --> Rend["context::renderer"]
    Rend --> Gen["generation::service"]
    Gen --> Prov["provider::ollama"]
    Prov --> Val["generation::validator"]
```

### Bounded Multi-Batch Hierarchical Generation
```mermaid
flowchart LR
    Plan["hierarchical::partition (units + sub-file parts + batches)"] --> Exec["service/mod.rs (batch loop)"]
    Exec --> Group["service/group_analysis.rs (per unit)"]
    Group --> Prog["service/progress.rs + checkpoint.rs"]
    Prog --> Agg["service/partition_slice.rs (file aggregation)"]
    Agg --> Gate["Phase 6 pre-synthesis gate"]
    Gate --> Synth["service/synthesis/ (isolated slots)"]
    Synth --> Corr["service/correction.rs (bounded non-regression)"]
    Corr --> Val["generation::validator"]
```

### Checkpoint Resume (`--resume <OP_ID>` / TUI Recovery)
```mermaid
flowchart LR
    Load["service/checkpoint.rs (checksum, schema, repo, snapshot, model, profile)"] --> Restore["Restore summaries + cumulative tokens/reqs"]
    Restore --> Sync["service/progress.rs (immediate accurate counters)"]
    Sync --> Press["Dynamic policy reassessment (no one-way ratchet)"]
    Press --> Rem["Execute only pending units + final synthesis"]
```

### Human-Approved Git Operations
```mermaid
flowchart LR
    Plan["git_workflow::planner (status, preflight, fingerprint)"] --> Preview["build_preview"]
    Preview --> Confirm["Explicit human approval"]
    Confirm --> Exec["git_workflow::executor (re-verify fingerprint)"]
```

## D. Testing Map

| Subsystem | Test Target(s) |
|---|---|
| Git snapshots & worktree safety | `tests/git_snapshot_tests.rs` |
| Diff engine | `tests/diff_engine_tests.rs` |
| Tree-sitter structural analysis | `tests/structural_analysis_tests.rs` |
| Context compiler & coverage | `tests/context_compiler_tests.rs`, `tests/context_coverage_tests.rs` |
| Generation contracts, styles, scopes, metadata leaks | `tests/generation_contracts.rs`, `tests/generation_tests.rs`, `tests/detailed_style_tests.rs`, `tests/feedback_regeneration_tests.rs` |
| Hierarchical partitioning, multi-batch, early-return accounting, recovery | `tests/hierarchical_tests.rs` |
| Supervisor lifecycle & checkpoints | `tests/supervisor_checkpoint_tests.rs`, `tests/tui_recovery_tests.rs` |
| Policy, routing & thermal monitoring | `tests/policy_tests.rs`, `tests/routing_tests.rs`, `tests/environment_tests.rs` |
| Git workflow mutations | `tests/git_workflow_tests.rs` |
| TUI & end-to-end journeys | `tests/tui_tests.rs`, `tests/e2e_journeys.rs` |

## E. Contribution Guidance

- **New validation rules** belong in `src/generation/validator/quality_checks.rs` and must be invoked canonically from `validator/mod.rs` — never create duplicate validators.
- **New context selection heuristics** belong in `src/context/compiler/candidates.rs` or `hunk_selection.rs`; keep token budgeting in `budget_trim.rs`.
- **New hierarchical recovery checks** belong in `src/hierarchical/service/checkpoint.rs`; update `ProgressTracker` in `progress.rs` rather than maintaining ad-hoc local counters.
- **New CLI commands** go through `src/cli/args.rs` and delegate work into library modules (`commit::app`, `commit::git_workflow`, etc.) — keep `src/main.rs` thin.
- **Preserve invariants:** staged-only reads, no silent model/profile substitution, cumulative token/request preservation across resumes, explicit approval for every Git mutation, and `total_units == summarized_units + failed_units + interrupted_units + pending_units`.
