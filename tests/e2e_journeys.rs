//! Layer F — End-to-end application journeys in disposable repositories.
//!
//! Verifies all six core user workflows deterministically using mock providers
//! and local bare remotes. Zero live Ollama, network, or real-repo mutations.

#[path = "common/mod.rs"]
mod common;

use commit::environment::ResourceMonitor;
use commit::generation::{
    CommitConventionRules, GenerationOptions, GenerationRequest, RevisionContext,
    generate_candidates, resume_candidate_generation,
};
use commit::git::{GitBackend, SubprocessGitBackend};
use commit::git_workflow::{
    ApprovalSource, CommitRequest, GitOperationApproval, GitOperationState, GitWorkflowService,
    MergeRequest, PushRequest, plan_commit, plan_merge, plan_push, preflight_merge,
};
use commit::policy::ResourceProfile;
use commit::routing::{RoutingPreferences, TaskPurpose, TaskRequirements};
use commit::supervisor::{
    CHECKPOINT_SCHEMA_VERSION, CheckpointRecord, CheckpointStagePlan, CheckpointStatus,
    CheckpointStore, ExecutionControls, ExecutionSupervisor, OperationState, StageState,
    SupervisorConfig, compute_repo_identity_fingerprint, system_time_to_epoch_ms,
};
use common::{
    DynamicThermalProbe, ScriptedProvider, TempDir, TempRepo, fixed_time, git, git_stdout,
};
use std::time::Duration;

fn supervisor_for(
    provider: ScriptedProvider,
    checkpoint_store: Option<CheckpointStore>,
) -> ExecutionSupervisor<SubprocessGitBackend, ScriptedProvider, DynamicThermalProbe> {
    let mut cfg =
        SupervisorConfig::new(TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator));
    cfg.routing_preferences = RoutingPreferences {
        pinned_model: Some("mock-coder:3b".to_string()),
        ..Default::default()
    };
    cfg.overall_deadline = Duration::from_secs(10);
    ExecutionSupervisor::new(
        SubprocessGitBackend,
        provider,
        ResourceMonitor::new(DynamicThermalProbe::linux_cool()),
        checkpoint_store,
        cfg,
    )
}

fn gen_request(op_id: &str, revision: Option<RevisionContext>) -> GenerationRequest {
    GenerationRequest {
        operation_id: op_id.to_string(),
        convention_rules: CommitConventionRules::default(),
        options: GenerationOptions {
            candidate_count: 1,
            revision,
            ..Default::default()
        },
        task_requirements: TaskRequirements::for_purpose(TaskPurpose::PrimaryGenerator),
    }
}

fn approve(plan: &commit::git_workflow::GitOperationPlan) -> GitOperationApproval {
    GitOperationApproval::for_plan(plan, ApprovalSource::InteractiveCli, 1_700_000_000_000)
}

#[tokio::test]
async fn journey_1_generate_produces_validated_candidate_without_mutating_git() {
    let repo = TempRepo::ds01_calc_fix();
    let head_before = repo.head_sha();
    let status_before = git_stdout(repo.path(), &["status", "--porcelain"]);
    let provider = ScriptedProvider::with_ok(
        "mock-coder:3b",
        r#"{
            "type": "fix",
            "breaking": false,
            "title": "guard division by zero in compute_ratio",
            "overview": "Reject zero divisors before dividing inside src/calc.py.",
            "bullets": ["Raise ValueError when b equals 0 in compute_ratio."],
            "footers": [],
            "evidence_ids": []
        }"#,
    );
    let sup = supervisor_for(provider, None);
    let res = generate_candidates(
        &sup,
        repo.path(),
        &gen_request("journey-1-gen", None),
        &ExecutionControls::new(),
        None,
        fixed_time(),
    )
    .await;

    assert_eq!(res.final_state, OperationState::Completed);
    assert_eq!(res.candidates.len(), 1);
    let cand = &res.candidates[0];
    assert!(cand.message.subject.starts_with("fix(calc):"));
    assert!(cand.validation.issues.is_empty());

    // Git repository remains completely immutable.
    assert_eq!(repo.head_sha(), head_before);
    assert_eq!(
        git_stdout(repo.path(), &["status", "--porcelain"]),
        status_before
    );
}

#[tokio::test]
async fn journey_2_regenerate_with_feedback_preserves_original_and_enforces_scope() {
    let repo = TempRepo::ds01_calc_fix();
    let head_before = repo.head_sha();
    let provider = ScriptedProvider::new(
        "mock-coder:3b",
        vec![
            Ok(r#"{
                "type": "feat",
                "breaking": false,
                "title": "update compute_ratio behavior",
                "overview": "Update division handling in src/calc.py.",
                "bullets": ["Add a check before returning the ratio."],
                "footers": [],
                "evidence_ids": []
            }"#
            .to_string()),
            Ok(r#"{
                "type": "fix",
                "breaking": false,
                "title": "raise ValueError for zero divisor",
                "overview": "Fix division by zero crash in compute_ratio.",
                "bullets": ["Raise ValueError when b equals 0 in src/calc.py."],
                "footers": [],
                "evidence_ids": []
            }"#
            .to_string()),
        ],
    );
    let sup = supervisor_for(provider.clone(), None);

    let initial = generate_candidates(
        &sup,
        repo.path(),
        &gen_request("journey-2-init", None),
        &ExecutionControls::new(),
        None,
        fixed_time(),
    )
    .await;
    assert_eq!(initial.candidates.len(), 1);
    let orig_cand = &initial.candidates[0];
    let orig_subject = orig_cand.message.subject.clone();

    // Feedback requests bugfix type + attempts an ungrounded scope; app must keep `calc`.
    let revision = RevisionContext::new(
        orig_cand.candidate_id.clone(),
        orig_cand.message.format_plain(),
        Some("Use fix instead of feat; use scope ThisPullRequest".to_string()),
    );
    let revised = generate_candidates(
        &sup,
        repo.path(),
        &gen_request("journey-2-rev", Some(revision)),
        &ExecutionControls::new(),
        None,
        fixed_time(),
    )
    .await;
    assert_eq!(revised.final_state, OperationState::Completed);
    assert_eq!(revised.candidates.len(), 1);
    assert_ne!(revised.candidates[0].message.subject, orig_subject);
    assert!(
        revised.candidates[0]
            .message
            .subject
            .starts_with("fix(calc):")
    );
    assert!(
        !revised.candidates[0]
            .message
            .subject
            .contains("ThisPullRequest")
    );

    // Revision prompt included developer feedback; Git stayed immutable.
    let reqs = provider.recorded_requests();
    assert_eq!(reqs.len(), 2);
    let rev_prompt = reqs[1]
        .messages
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rev_prompt.contains("Use fix instead of feat"));
    assert_eq!(repo.head_sha(), head_before);
}

#[tokio::test]
async fn journey_3_human_approved_commit_requires_approval_and_excludes_unstaged() {
    let repo = TempRepo::ds01_calc_fix();
    let parent = repo.head_sha();
    // Add unstaged and untracked files that must NOT be committed.
    repo.write_file(
        "src/calc.py",
        "def compute_ratio(a, b):\n    # UNSTAGED\n    if b == 0:\n        raise ValueError('zero')\n    return a / b\n",
    );
    repo.write_file("notes.tmp", "untracked\n");

    let provider = ScriptedProvider::with_ok(
        "mock-coder:3b",
        r#"{
            "type": "fix",
            "breaking": false,
            "title": "guard division by zero",
            "overview": "Raise ValueError on zero divisor.",
            "bullets": ["Check b == 0 inside compute_ratio."],
            "footers": [],
            "evidence_ids": []
        }"#,
    );
    let sup = supervisor_for(provider, None);
    let generated = generate_candidates(
        &sup,
        repo.path(),
        &gen_request("journey-3-gen", None),
        &ExecutionControls::new(),
        None,
        fixed_time(),
    )
    .await;
    let message = generated.candidates[0].message.format_plain();

    let svc = GitWorkflowService;
    let plan = plan_commit(
        repo.path(),
        CommitRequest {
            message,
            validate_conventional: true,
        },
    )
    .unwrap();

    // Mismatched / forged approval must be rejected without mutating HEAD.
    let mut bad_approval = approve(&plan);
    bad_approval.approved_state_hash = "wrong-fingerprint".to_string();
    assert!(svc.execute_commit(&plan, &bad_approval).is_err());
    assert_eq!(repo.head_sha(), parent);

    // Valid approval creates commit with exact staged content and parent.
    let result = svc.execute_commit(&plan, &approve(&plan)).unwrap();
    assert_eq!(result.state, GitOperationState::Completed);
    assert_eq!(git_stdout(repo.path(), &["rev-parse", "HEAD^"]), parent);
    let committed_calc = git_stdout(repo.path(), &["show", "HEAD:src/calc.py"]);
    assert!(!committed_calc.contains("UNSTAGED"));
    assert!(repo.path().join("notes.tmp").exists());
}

#[test]
fn journey_4_commit_and_push_enforces_separate_approvals_and_preserves_commit_on_push_failure() {
    let repo = TempRepo::with_files("journey-4", &[("README.md", "base\n")], "chore: init");
    let (_remote_dir, remote_path) = repo.init_bare_remote("origin");
    let initial_sha = repo.head_sha();

    // Advance remote independently so push is non-fast-forward.
    let other = TempDir::new("journey-4-other");
    git(
        other.path(),
        &["clone", remote_path.to_str().unwrap(), "clone"],
    );
    let other_repo = other.path().join("clone");
    git(&other_repo, &["config", "user.name", "Other"]);
    git(&other_repo, &["config", "user.email", "other@example.com"]);
    std::fs::write(other_repo.join("REMOTE.md"), "remote\n").unwrap();
    git(&other_repo, &["add", "REMOTE.md"]);
    git(&other_repo, &["commit", "-m", "chore: remote advance"]);
    git(&other_repo, &["push", "origin", "main"]);

    // Local approved commit succeeds, then non-FF push fails cleanly while preserving local commit.
    repo.write_file("README.md", "local update\n");
    repo.stage(&["README.md"]);
    let svc = GitWorkflowService;
    let commit_plan = plan_commit(
        repo.path(),
        CommitRequest {
            message: "docs: update readme".to_string(),
            validate_conventional: true,
        },
    )
    .unwrap();
    let commit_approval = approve(&commit_plan);
    let commit_res = svc.execute_commit(&commit_plan, &commit_approval).unwrap();
    assert_eq!(commit_res.state, GitOperationState::Completed);
    let local_sha = repo.head_sha();
    assert_ne!(local_sha, initial_sha);

    let push_plan = plan_push(
        repo.path(),
        PushRequest {
            remote: Some("origin".to_string()),
            destination_branch: Some("main".to_string()),
        },
    )
    .unwrap();
    // Reusing the commit approval for push must fail.
    assert!(svc.execute_push(&push_plan, &commit_approval).is_err());
    // Even with a fresh push approval, non-FF push fails while preserving the local commit.
    let push_err = svc.execute_push(&push_plan, &approve(&push_plan));
    assert!(push_err.is_err());
    assert_eq!(repo.head_sha(), local_sha);
}

#[test]
fn journey_5_merge_preflight_allows_clean_merge_and_blocks_conflict_without_mutation() {
    // Clean merge succeeds after approval.
    let clean = TempRepo::with_files("journey-5-clean", &[("a.txt", "base\n")], "init");
    git(clean.path(), &["checkout", "-b", "feat"]);
    clean.write_file("b.txt", "feature\n");
    clean.stage(&["b.txt"]);
    clean.commit("feat: add b");
    git(clean.path(), &["checkout", "main"]);

    let clean_pre = preflight_merge(clean.path(), "feat").unwrap();
    assert!(clean_pre.clean);
    let merge_plan = plan_merge(
        clean.path(),
        MergeRequest {
            source_branch: "feat".to_string(),
        },
    )
    .unwrap();
    let merge_res = GitWorkflowService
        .execute_merge(&merge_plan, &approve(&merge_plan))
        .unwrap();
    assert_eq!(merge_res.state, GitOperationState::Completed);
    assert!(clean.path().join("b.txt").exists());

    // Conflicting merge is rejected during preflight without mutating HEAD or worktree.
    let conflict = TempRepo::with_files("journey-5-conflict", &[("a.txt", "base\n")], "init");
    git(conflict.path(), &["checkout", "-b", "feat"]);
    conflict.write_file("a.txt", "from feat\n");
    conflict.stage(&["a.txt"]);
    conflict.commit("feat: edit a");
    git(conflict.path(), &["checkout", "main"]);
    conflict.write_file("a.txt", "from main\n");
    conflict.stage(&["a.txt"]);
    conflict.commit("main: edit a");
    let main_sha = conflict.head_sha();

    let pre = preflight_merge(conflict.path(), "feat").unwrap();
    assert!(!pre.clean);
    assert_eq!(conflict.head_sha(), main_sha);
    assert_eq!(
        std::fs::read_to_string(conflict.path().join("a.txt")).unwrap(),
        "from main\n"
    );
}

#[tokio::test]
async fn journey_6_checkpoint_recovery_resumes_cleanly_and_invalidates_stale_snapshot() {
    let repo = TempRepo::ds01_calc_fix();
    let cp_dir = TempDir::new("journey-6-cp");
    let store = CheckpointStore::new(cp_dir.path());
    let backend = SubprocessGitBackend;
    let snap = backend.capture_snapshot(repo.path()).unwrap();
    let repo_fp = compute_repo_identity_fingerprint(&snap.repo_root);
    let now_ms = system_time_to_epoch_ms(fixed_time());

    let record = CheckpointRecord {
        schema_version: CHECKPOINT_SCHEMA_VERSION,
        operation_id: "journey-6-op".to_string(),
        repo_identity_fingerprint: repo_fp.clone(),
        snapshot_fingerprint: snap.fingerprint.as_str().to_string(),
        resource_profile: ResourceProfile::Balanced,
        route_stages: vec![CheckpointStagePlan {
            stage_id: 0,
            purpose: TaskPurpose::PrimaryGenerator,
            role_name: "PrimaryGenerator".to_string(),
            model_id: "mock-coder:3b".to_string(),
            depends_on_stages: Vec::new(),
        }],
        stage_states: vec![(0, StageState::RestartRequired)],
        completed_stages: Vec::new(),
        pending_stage_id: Some(0),
        interrupted_stage_id: Some(0),
        policy_notes: vec!["interrupted for recovery test".to_string()],
        created_at_epoch_ms: now_ms,
        updated_at_epoch_ms: now_ms,
        status: CheckpointStatus::Paused,
        execution_metadata: Default::default(),
    };
    store.save(&record).unwrap();

    // Inspection classifies checkpoint as eligible.
    let inspected = store.inspect_all(
        &repo_fp,
        Some(snap.fingerprint.as_str()),
        fixed_time(),
        Duration::from_secs(3600),
    );
    assert_eq!(inspected.len(), 1);
    assert!(inspected[0].is_eligible());

    // Resuming completes generation cleanly.
    let provider = ScriptedProvider::with_ok(
        "mock-coder:3b",
        r#"{
            "type": "fix",
            "breaking": false,
            "title": "guard division by zero",
            "overview": "Reject zero divisors in compute_ratio.",
            "bullets": ["Raise ValueError when b equals 0."],
            "footers": [],
            "evidence_ids": []
        }"#,
    );
    let sup = supervisor_for(provider, Some(store.clone()));
    let resumed = resume_candidate_generation(
        &sup,
        repo.path(),
        "journey-6-op",
        &gen_request("journey-6-op", None),
        &ExecutionControls::new(),
        None,
        fixed_time(),
    )
    .await;
    assert_eq!(resumed.final_state, OperationState::Completed);
    assert_eq!(resumed.candidates.len(), 1);

    // Save a second checkpoint, mutate staged content, and verify recovery rejects stale snapshot.
    let mut stale = record.clone();
    stale.operation_id = "journey-6-stale".to_string();
    store.save(&stale).unwrap();
    repo.write_file("src/calc.py", "def compute_ratio(a, b):\n    return 0\n");
    repo.stage(&["src/calc.py"]);
    let snap2 = backend.capture_snapshot(repo.path()).unwrap();
    let inspected_stale = store.inspect_all(
        &repo_fp,
        Some(snap2.fingerprint.as_str()),
        fixed_time(),
        Duration::from_secs(3600),
    );
    assert_eq!(inspected_stale.len(), 1);
    assert!(!inspected_stale[0].is_eligible());
}
