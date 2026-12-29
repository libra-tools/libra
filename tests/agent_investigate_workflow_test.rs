//! AG-23 read-only agent investigate workflow tests
//! (`docs/development/tracing/plan.md` Task A8; `agent.md` E8-libra +
//! 落地执行补充规格 §5 / test-matrix pins :1767).
//!
//! **Layer:** L1 — deterministic. Investigators are fake `/bin/sh`
//! scripts from `tests/fixtures/agent_workflows/` (see the provenance
//! README there), driven through the `InvestigatorSource::Custom` /
//! `ReviewerCommand` test seam — no network, no credentials, no real
//! agent CLIs. Investigate reuses A7's launcher/sink/redaction/isolation,
//! so the fake-investigator seam is the review `ReviewerCommand` verbatim.
//!
//! CLI-surface scenarios that cannot be driven with a `Custom` seam
//! (`investigate list` pagination) go through the real
//! binary (`CARGO_BIN_EXE_libra`) with an isolated `HOME`, matching the
//! `tests/command/mod.rs` / `agent_review_workflow_test` helper shape and
//! seeding runs directly through the store.
//!
//! Pinned scenario names (agent.md test matrix, AG-23 / E8 row :1767):
//! - `round_robin_reaches_quorum_and_max_turns`
//! - `stalled_cancelled_paused_and_continue_resume_are_pinned`
//! - `investigate_read_only_persists_state_and_findings_doc`
//! - `investigate_fix_subcommand_is_unknown`
//! - `concurrent_same_run_id_fails_closed`
//!
//! plus the 强制补强项 #5 keyset-pagination envelope through the real CLI
//! (`investigate_list_cli_paginates_with_keyset_cursor_envelope`).
//! The former `investigate fix` bridge is gone: the subcommand is unknown.
//!
//! No test changes the process working directory or process environment,
//! so none of them need `#[serial]`.

#![cfg(unix)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use libra::internal::ai::{
    investigate::{
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD, DEFAULT_INVESTIGATOR_TIMEOUT,
        InvestigateCancelHandle, InvestigateRunError, InvestigateRunOutcome, InvestigateRunRequest,
        InvestigateRunStore, InvestigateTerminalState, InvestigatorSource, PauseReason,
        StanceDisposition, continue_investigate_with_sources, run_investigate,
    },
    review::{ReviewerCommand, UNTRUSTED_FINDINGS_CLOSE, UNTRUSTED_FINDINGS_OPEN_PREFIX},
    workspace_isolation::{TaskWorkspaceDescriptor, TaskWorkspaceKind, create_task_workspace},
};

/// The fake `sk-` credential `investigator-secret.sh` assembles at run
/// time (never a literal in the fixture); it must never survive redaction.
const FAKE_CREDENTIAL: &str = "sk-abcdefghijklmnopqrstuvwx123456";

// ---------------------------------------------------------------------------
// Helpers: real-CLI invocation (isolated HOME), repo + fixture staging
// ---------------------------------------------------------------------------

/// Run the Libra binary with an isolated HOME so host config never leaks
/// into tests (`tests/command/mod.rs::base_libra_command` shape).
fn run_libra(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
    let home = cwd.parent().unwrap_or(cwd).join(".libra-test-home");
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    std::fs::create_dir_all(&config_home).expect("create isolated config dir");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1");
    if let Some(llvm_profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", llvm_profile_file);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("failed to execute libra binary")
}

fn assert_cli_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `libra init` a fresh repository under `<root>/repo`.
fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");
    assert_cli_success(&run_libra(&["init"], &repo, &[]), "libra init");
    repo
}

/// A real Libra repository with one commit, so `repo_root` has a valid
/// HEAD and the mandatory isolated-workspace copy mirrors real content.
fn init_committed_repo(root: &Path) -> PathBuf {
    let repo = init_repo(root);
    assert_cli_success(
        &run_libra(
            &["config", "user.name", "Libra Investigate Test"],
            &repo,
            &[],
        ),
        "config user.name",
    );
    assert_cli_success(
        &run_libra(
            &["config", "user.email", "investigate-test@example.com"],
            &repo,
            &[],
        ),
        "config user.email",
    );
    std::fs::write(repo.join("tracked.txt"), "tracked content\n").expect("seed tracked file");
    assert_cli_success(&run_libra(&["add", "tracked.txt"], &repo, &[]), "libra add");
    assert_cli_success(
        &run_libra(&["commit", "-m", "base", "--no-verify"], &repo, &[]),
        "libra commit",
    );
    repo
}

/// The run store the engine and the CLI share for a repo
/// (`<repo>/.libra/sessions/agent-runs/<run_id>/`).
fn store_for(repo: &Path) -> InvestigateRunStore {
    InvestigateRunStore::new(repo.join(".libra").join("sessions"))
}

/// Copy a fixture investigator script into `dir` and (re-)apply `0o755`
/// so a checkout that dropped file modes cannot break the suite.
fn stage_fixture(dir: &Path, name: &str) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("agent_workflows")
        .join(name);
    std::fs::create_dir_all(dir).expect("create fixture staging dir");
    let target = dir.join(name);
    std::fs::copy(&source, &target)
        .unwrap_or_else(|error| panic!("failed to stage fixture {name}: {error}"));
    let mut perms = std::fs::metadata(&target)
        .expect("fixture metadata")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&target, perms).expect("fixture chmod");
    target
}

/// Directly constructed `InvestigatorSource::Custom` — the documented
/// test seam. The environment is deliberately EMPTY: fixtures must
/// survive the production `env_clear()` spawn contract. The engine
/// unconditionally runs every investigator inside the isolated workspace.
fn fake_investigator(
    slug: &str,
    program: &Path,
    args: &[&str],
    timeout: Duration,
) -> InvestigatorSource {
    InvestigatorSource::Custom(ReviewerCommand {
        slug: slug.to_string(),
        program: program.to_path_buf(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        env: Vec::new(),
        timeout,
    })
}

/// Drive one run to a terminal state / pause under a firm test deadline —
/// a hang is a test failure, never a stuck CI job.
async fn run_bounded(
    store: &InvestigateRunStore,
    request: InvestigateRunRequest,
    cancel: InvestigateCancelHandle,
    deadline_secs: u64,
) -> InvestigateRunOutcome {
    tokio::time::timeout(
        Duration::from_secs(deadline_secs),
        run_investigate(store, request, cancel),
    )
    .await
    .expect("investigate run must finish within the test deadline")
    .expect("investigate run reaches a terminal state or pause")
}

/// Assert all attempts were removed; empty run grouping directories may remain.
/// Do not follow symlinks while examining the managed container.
fn assert_no_leaked_workspace(repo: &Path) {
    let tasks_dir = repo.join(".libra/worktree/tasks");
    let metadata = match std::fs::symlink_metadata(&tasks_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("inspect managed task root: {error}"),
    };
    assert!(metadata.is_dir(), "task container must be a real directory");
    for run in std::fs::read_dir(&tasks_dir).expect("read task worktree dir") {
        let run = run.expect("read task run entry");
        assert!(
            run.file_type().unwrap().is_dir(),
            "unexpected task run entry: {:?}",
            run.path()
        );
        let remaining: Vec<_> = std::fs::read_dir(run.path())
            .expect("read task run directory")
            .map(|entry| entry.expect("read task attempt entry").path())
            .collect();
        assert!(
            remaining.is_empty(),
            "investigate run leaked task attempts: {remaining:?}"
        );
    }
}

fn workspace_descriptor(
    store: &InvestigateRunStore,
    repo: &Path,
    run_id: &str,
) -> TaskWorkspaceDescriptor {
    let state = store.load_state(run_id).unwrap().unwrap();
    let manifest = store.load_manifest(run_id).unwrap().unwrap();
    assert_eq!(state.schema_version, 2);
    assert_eq!(manifest.schema_version, 2);
    let descriptor = state
        .workspace_descriptor
        .expect("persisted workspace descriptor");
    assert_eq!(manifest.workspace_descriptor.as_ref(), Some(&descriptor));
    assert_eq!(descriptor.run_id.to_string(), run_id);
    let leaf = match descriptor.kind {
        TaskWorkspaceKind::Workspace => "workspace",
        TaskWorkspaceKind::CheckpointInput => "checkpoint-input",
    };
    assert_eq!(
        descriptor.canonical_path,
        std::fs::canonicalize(repo.join(".libra"))
            .unwrap()
            .join("worktree/tasks")
            .join(run_id)
            .join(descriptor.attempt_id.to_string())
            .join(leaf)
    );
    assert_eq!(
        state.workspace_root.as_deref(),
        descriptor.canonical_path.to_str()
    );
    assert_eq!(
        std::fs::symlink_metadata(descriptor.attempt_root())
            .expect_err("finished or paused attempt must be removed")
            .kind(),
        std::io::ErrorKind::NotFound
    );
    descriptor
}

/// Exact checkpoint byte checks run while the scoped input still exists.
/// A silent successful probe pauses; a concluding probe persists its inventory.
#[cfg(feature = "storage-sqlite")]
fn checkpoint_probe(conclude: bool) -> String {
    let proof = r#"printf '%s' '{"schema_version":1,"agent_kind":"claude_code"}' | cmp - metadata.json && printf '%s\n' '{"role":"user","text":"captured turn"}' | cmp - transcript/claude_code && test ! -e tracked.txt && test ! -e reasoning && test "$(ls -ld . | cut -c1-10)" = dr-xr-xr-x"#;
    if conclude {
        format!(
            "{proof} && ls . transcript && cat metadata.json transcript/claude_code && echo 'Concluding: exact checkpoint bytes verified'"
        )
    } else {
        proof.to_string()
    }
}

/// Legacy readonly input remains a cleanable fixture, never a new creation path.
#[cfg(feature = "storage-sqlite")]
fn seed_legacy_checkpoint_input(run_dir: &Path, metadata: &[u8], transcript: &[u8]) -> PathBuf {
    let input = run_dir.join("checkpoint-input");
    std::fs::create_dir_all(input.join("transcript")).unwrap();
    std::fs::write(input.join("metadata.json"), metadata).unwrap();
    std::fs::write(input.join("transcript/claude_code"), transcript).unwrap();
    for path in [
        input.join("metadata.json"),
        input.join("transcript/claude_code"),
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
    }
    for path in [input.join("transcript"), input.clone()] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    input
}

// ---------------------------------------------------------------------------
// Pinned scenario 1: strict round-robin → quorum / max-turns
// ---------------------------------------------------------------------------

/// Two sub-scenarios pinned by one matrix name:
///
/// A. Investigators that emit concluding stances reach terminal `quorum`
///    with the agents advanced in STRICT round-robin order.
/// B. Investigators that never conclude exhaust `max_turns` and terminate
///    `max_turns` — the per-turn agent sequence proving round-robin
///    wraps across rounds (a, b, a).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn round_robin_reaches_quorum_and_max_turns() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");
    let cont = stage_fixture(&fixtures, "investigator-continue.sh");

    // ---- A: both investigators conclude; quorum 2 → terminal quorum. ----
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-quorum",
        vec![
            fake_investigator("inv-a", &conclude, &[], Duration::from_secs(60)),
            fake_investigator("inv-b", &conclude, &[], Duration::from_secs(60)),
        ],
        6,
        2,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    assert_eq!(outcome.pause_reason, None);
    assert_eq!(outcome.concluding_count, 2);
    assert_eq!(outcome.turns_executed, 2);

    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    // STRICT round-robin: exactly one turn per agent, agents in order.
    assert_eq!(state.stances.len(), 2);
    assert_eq!(state.stances[0].slug, "inv-a");
    assert_eq!(state.stances[0].agent_idx, 0);
    assert_eq!(state.stances[1].slug, "inv-b");
    assert_eq!(state.stances[1].agent_idx, 1);
    assert!(
        state
            .stances
            .iter()
            .all(|s| s.disposition == StanceDisposition::Concluding)
    );
    // state.json round-robin bookkeeping.
    assert_eq!(state.turn, 2);
    assert_eq!(state.completed_rounds, 1);
    assert_eq!(state.next_agent_idx, 0, "advanced past b, wrapped to 0");
    assert_eq!(state.max_turns, 6);
    assert_eq!(state.quorum, 2);
    assert_eq!(state.starting_sha, "sha-quorum");
    assert_eq!(state.terminal_state, Some(InvestigateTerminalState::Quorum));

    // findings.md reflects the converged run and both concluding stances.
    let findings = store
        .read_findings(&outcome.run_id)
        .expect("read findings")
        .expect("findings exist");
    assert!(findings.contains("# Investigation findings"), "{findings}");
    assert!(findings.contains("status: quorum"), "{findings}");
    assert!(findings.contains("cache.rs:42"), "{findings}");
    assert_no_leaked_workspace(&repo);

    // ---- B: neither investigator concludes; max_turns 3 → terminal max_turns. ----
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-maxturns",
        vec![
            fake_investigator("inv-a", &cont, &[], Duration::from_secs(60)),
            fake_investigator("inv-b", &cont, &[], Duration::from_secs(60)),
        ],
        3,
        2,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::MaxTurns)
    );
    assert_eq!(outcome.turns_executed, 3);
    assert_eq!(outcome.concluding_count, 0);

    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    // Round-robin wraps across rounds: a, b, a (agent indices 0, 1, 0).
    let sequence: Vec<(&str, usize)> = state
        .stances
        .iter()
        .map(|s| (s.slug.as_str(), s.agent_idx))
        .collect();
    assert_eq!(
        sequence,
        vec![("inv-a", 0), ("inv-b", 1), ("inv-a", 0)],
        "strict round-robin must preserve agent order across rounds"
    );
    assert!(
        state
            .stances
            .iter()
            .all(|s| s.disposition == StanceDisposition::Continuing)
    );
    assert_eq!(state.completed_rounds, 1);
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 2: stall / agent-failure pause, cancel, continue-resume
// ---------------------------------------------------------------------------

/// The pause/cancel/resume half of the matrix in one pinned name:
///
/// - a silent-but-successful turn PAUSES the run as `stalled` with a
///   `pending_turn` (non-terminal), and `continue` resumes it to a
///   terminal `quorum`;
/// - a non-zero investigator PAUSES the run as `agent_failure` with the
///   failed turn recorded for retry;
/// - a cancel drives the run to a terminal `cancelled` promptly, with the
///   isolated workspace released and the terminal state persisted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_cancelled_paused_and_continue_resume_are_pinned() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");
    let error = stage_fixture(&fixtures, "reviewer-error.sh");
    let slow = stage_fixture(&fixtures, "reviewer-slow.sh");

    // ---- Stall → paused (stalled), pending_turn set, non-terminal. ----
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-stall",
        vec![fake_investigator(
            "inv-a",
            &silent,
            &[],
            Duration::from_secs(60),
        )],
        4,
        1,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    assert_eq!(outcome.terminal_state, None, "a stall pauses, not terminal");
    assert_eq!(outcome.pause_reason, Some(PauseReason::Stalled));
    let stall_run_id = outcome.run_id.clone();
    let state = store
        .load_state(&stall_run_id)
        .expect("load state")
        .expect("state exists");
    assert!(state.is_paused());
    let pending = state.pending_turn.as_ref().expect("pending turn recorded");
    assert_eq!(pending.reason, PauseReason::Stalled);
    assert_eq!(pending.turn, 1);
    assert_eq!(pending.agent_idx, 0);
    assert_eq!(state.turn, 0, "the stalled turn produced no stance");
    assert_no_leaked_workspace(&repo);
    let previous_attempt = workspace_descriptor(&store, &repo, &stall_run_id);
    std::fs::create_dir_all(&previous_attempt.canonical_path).unwrap();
    let old_sentinel = previous_attempt.canonical_path.join("unowned-sentinel.txt");
    std::fs::write(&old_sentinel, b"do not overwrite a former attempt path").unwrap();

    // ---- Continue resumes from the pending turn → terminal quorum. ----
    let resumed = continue_investigate_with_sources(
        &store,
        &stall_run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect("continue resumes a paused run");
    assert_eq!(
        resumed.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    assert_eq!(resumed.turns_executed, 1);
    let state = store
        .load_state(&stall_run_id)
        .expect("load state")
        .expect("state exists");
    assert!(state.pending_turn.is_none(), "resume clears pending_turn");
    assert_eq!(state.terminal_state, Some(InvestigateTerminalState::Quorum));
    let resumed_attempt = workspace_descriptor(&store, &repo, &stall_run_id);
    assert_ne!(resumed_attempt.attempt_id, previous_attempt.attempt_id);
    assert_ne!(
        resumed_attempt.canonical_path,
        previous_attempt.canonical_path
    );
    assert_eq!(
        std::fs::read(&old_sentinel).unwrap(),
        b"do not overwrite a former attempt path"
    );
    std::fs::remove_dir_all(previous_attempt.attempt_root()).unwrap();
    assert_no_leaked_workspace(&repo);

    // ---- Agent failure (non-zero exit) → paused (agent_failure). ----
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-fail",
        vec![fake_investigator(
            "inv-fail",
            &error,
            &[],
            Duration::from_secs(60),
        )],
        4,
        1,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    assert_eq!(outcome.terminal_state, None);
    assert_eq!(outcome.pause_reason, Some(PauseReason::AgentFailure));
    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    let pending = state.pending_turn.as_ref().expect("pending turn recorded");
    assert_eq!(pending.reason, PauseReason::AgentFailure);
    assert_eq!(pending.turn, 1);
    assert_eq!(pending.agent_idx, 0);
    assert!(
        pending.detail.is_some(),
        "the agent-failure pause records a retry detail"
    );
    assert_no_leaked_workspace(&repo);

    // ---- Cancel → terminal cancelled promptly, workspace released. ----
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-cancel",
        vec![fake_investigator(
            "inv-sleeper",
            &slow,
            &["30"],
            Duration::from_secs(120),
        )],
        4,
        1,
    );
    let cancel = InvestigateCancelHandle::new();
    let started = Instant::now();
    let run = tokio::spawn({
        let store = store.clone();
        let cancel = cancel.clone();
        async move { run_investigate(&store, request, cancel).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("cancelled run must finish promptly")
        .expect("join run task")
        .expect("run reaches a terminal state");
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::Cancelled)
    );
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "cancel must not wait out the 30s sleeper (took {:?})",
        started.elapsed()
    );
    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(
        state.terminal_state,
        Some(InvestigateTerminalState::Cancelled)
    );
    assert!(
        state.pending_turn.is_none(),
        "a cancel discards any pending resume point"
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 3: read-only state + findings doc (E8 wire + redaction)
// ---------------------------------------------------------------------------

/// A read-only investigate run persists the E8-libra run wire exactly:
/// `manifest.json` with the E8 keys plus the schema-2 workspace descriptor,
/// `kind = "investigate"`,
/// `state.json` carrying every round-robin field, and a `findings.md`
/// whose per-stance excerpts are spotlighting-delimited (provenance=
/// untrusted) and redacted — a fake `sk-` credential seeded into a stance
/// never survives into `findings.md` or the `*.redacted.log` files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn investigate_read_only_persists_state_and_findings_doc() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let cont = stage_fixture(&fixtures, "investigator-continue.sh");
    let secret = stage_fixture(&fixtures, "investigator-secret.sh");

    // A unique marker in the topic (untrusted seed) so we can prove it is
    // persisted (control-scrubbed) into the findings document.
    let topic = "why is startup slow TOPIC-SEED-MARKER-7z";
    let request = InvestigateRunRequest::new(
        &repo,
        topic,
        "sha-e8-wire",
        vec![
            // Turn 1: a continuing stance (recorded, injected as prior
            // context into turn 2's spotlit prompt).
            fake_investigator("inv-a", &cont, &[], Duration::from_secs(60)),
            // Turn 2: a concluding stance that also emits the fake secret.
            fake_investigator("inv-secret", &secret, &[], Duration::from_secs(60)),
        ],
        4,
        1,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    let run_id = outcome.run_id.clone();

    // ---- manifest.json: schema-2 E8 fields plus workspace ownership. ----
    let manifest_path = store.manifest_path(&run_id).expect("manifest path");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manifest_path).expect("read manifest"))
            .expect("manifest parses");
    let mut keys: Vec<&str> = manifest
        .as_object()
        .expect("manifest is a JSON object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected = vec![
        "schema_version",
        "run_id",
        "kind",
        "agents",
        "starting_sha",
        "target_scope",
        "terminal_state",
        "created_at",
        "updated_at",
        "findings_oid",
        "redaction_report",
        "manual_attach",
        "workspace_descriptor",
    ];
    expected.sort_unstable();
    assert_eq!(
        keys, expected,
        "manifest.json must carry exactly the schema-2 E8 keys"
    );
    assert_eq!(manifest["schema_version"], 2);
    workspace_descriptor(&store, &repo, &run_id);
    assert_eq!(manifest["run_id"], run_id.as_str());
    assert_eq!(manifest["kind"], "investigate");
    assert_eq!(
        manifest["agents"],
        serde_json::json!(["inv-a", "inv-secret"])
    );
    assert_eq!(manifest["starting_sha"], "sha-e8-wire");
    assert_eq!(manifest["target_scope"], topic);
    assert_eq!(manifest["terminal_state"], "quorum");
    // A0-06: findings.md is objectized at the terminal manifest write.
    let findings_oid = manifest["findings_oid"]
        .as_str()
        .expect("A0-06 populates findings_oid with a real object id");
    assert!(
        findings_oid.len() == 40 || findings_oid.len() == 64,
        "findings_oid must be a git object id: {findings_oid}"
    );
    // No `investigate attach` was invoked → manual_attach stays empty.
    assert_eq!(manifest["manual_attach"], serde_json::json!([]));
    assert!(
        manifest["redaction_report"]["matches"]
            .as_u64()
            .expect("matches is a number")
            >= 1,
        "the fake credential must have hit at least one redaction rule: {manifest}"
    );

    // ---- state.json: stances persisted with round-robin dispositions. ----
    let state = store
        .load_state(&run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(state.kind, "investigate");
    assert_eq!(state.topic, topic, "the seed topic is stored verbatim");
    assert_eq!(state.stances.len(), 2);
    assert_eq!(state.stances[0].slug, "inv-a");
    assert_eq!(state.stances[0].disposition, StanceDisposition::Continuing);
    assert_eq!(state.stances[1].slug, "inv-secret");
    assert_eq!(state.stances[1].disposition, StanceDisposition::Concluding);

    // ---- findings.md: spotlit untrusted stances + redacted secret. ----
    let findings = store
        .read_findings(&run_id)
        .expect("read findings")
        .expect("findings exist");
    // A0-06: the objectized blob at findings_oid must decode to findings.md.
    let obj_path = repo
        .join(".libra")
        .join("objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    let raw = std::fs::read(&obj_path).expect("findings object exists on disk");
    let mut decoder = flate2::read::ZlibDecoder::new(&raw[..]);
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("zlib decode findings object");
    let header_end = decoded.iter().position(|&b| b == 0).expect("object header");
    assert_eq!(
        &decoded[header_end + 1..],
        findings.as_bytes(),
        "the findings object must match findings.md bytes"
    );
    // The untrusted seed topic is persisted (control-scrubbed) in the header.
    assert!(
        findings.contains("TOPIC-SEED-MARKER-7z"),
        "the untrusted seed topic must appear in findings: {findings}"
    );
    // Every stance is fenced in spotlighting delimiters (provenance=untrusted).
    assert!(
        findings.contains(&format!(
            "{UNTRUSTED_FINDINGS_OPEN_PREFIX} slug=\"inv-a\">>>"
        )),
        "findings must open a spotlighting block per investigator: {findings}"
    );
    assert!(
        findings.contains(&format!(
            "{UNTRUSTED_FINDINGS_OPEN_PREFIX} slug=\"inv-secret\">>>"
        )),
        "findings must open a spotlighting block for the concluding stance: {findings}"
    );
    assert!(
        findings.contains(UNTRUSTED_FINDINGS_CLOSE),
        "findings must close the spotlighting block: {findings}"
    );
    assert!(
        findings.contains("leak confirmed in cache.rs"),
        "the concluding stance text must be captured: {findings}"
    );
    assert!(
        !findings.contains(FAKE_CREDENTIAL),
        "the fake credential must never survive redaction into findings.md: {findings}"
    );

    // ---- reviewers/<slug>.{stdout,stderr}.redacted.log: redacted, scrubbed. ----
    let stdout_log = store
        .investigator_stdout_log_path(&run_id, "inv-secret")
        .expect("stdout log path");
    assert!(stdout_log.is_file(), "stdout redacted log must exist");
    let stdout_text = std::fs::read_to_string(&stdout_log).expect("stdout log");
    assert!(
        stdout_text.contains("leak confirmed in cache.rs"),
        "{stdout_text}"
    );
    assert!(
        !stdout_text.contains(FAKE_CREDENTIAL),
        "the fake credential must never survive redaction into the log"
    );
    assert!(
        !stdout_text.contains('\u{1b}'),
        "persisted logs must be control-scrubbed (no raw ESC): {stdout_text:?}"
    );
    assert!(
        store
            .investigator_stderr_log_path(&run_id, "inv-secret")
            .expect("stderr log path")
            .is_file(),
        "stderr redacted log must exist"
    );

    // Read-only posture: the repo worktree is untouched, no workspace leaked.
    assert_eq!(
        std::fs::read_to_string(repo.join("tracked.txt")).expect("tracked file"),
        "tracked content\n",
        "an investigation must never mutate the repository worktree"
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 4: `investigate fix` is no longer a command surface
// ---------------------------------------------------------------------------

/// `investigate fix` used to submit a controlled Code-runtime request.
/// After RC-10 the subcommand is gone.
#[test]
fn investigate_fix_subcommand_is_unknown() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(temp.path());

    let output = run_libra(&["investigate", "fix", "some-run-id"], &repo, &[]);
    assert_ne!(
        output.status.code(),
        Some(0),
        "investigate fix must not succeed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("LBR-AGENT-010"),
        "deleted bridge must not emit LBR-AGENT-010: {stderr}"
    );
    assert!(
        !stderr.contains("/api/code"),
        "deleted bridge must not mention /api/code: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Pinned scenario 5: concurrent continue on the same run fails closed
// ---------------------------------------------------------------------------

/// The run-id OS lock makes a concurrent `continue` on the same run fail
/// closed (plan.md:997). Holding the run lock in-test (the engine API)
/// stands in for a second driver process: the continue must error
/// `RunLocked`; once the lock is released, the continue succeeds and
/// drives the run to a terminal state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_same_run_id_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    // Produce a paused (stalled) run so `continue` is a valid next step.
    let request = InvestigateRunRequest::new(
        &repo,
        "why is startup slow",
        "sha-lock",
        vec![fake_investigator(
            "inv-a",
            &silent,
            &[],
            Duration::from_secs(60),
        )],
        4,
        1,
    );
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 120).await;
    let run_id = outcome.run_id.clone();
    assert!(
        store
            .load_state(&run_id)
            .expect("load")
            .expect("state")
            .is_paused()
    );

    // Snapshot the paused state.json BEFORE the losing continue (P1
    // regression: a continue that loses the flock must not have mutated
    // any state — the resume point must survive so the run stays
    // resumable if the active driver crashes).
    let state_path = store.state_path(&run_id).expect("state path");
    let before = std::fs::read(&state_path).expect("read state before");

    // Hold the run lock (simulating a concurrent driver); the continue
    // must fail closed with RunLocked.
    let lock = store.try_lock_run(&run_id).expect("hold run lock");
    let err = continue_investigate_with_sources(
        &store,
        &run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect_err("a concurrent continue on the same run must fail closed");
    match err {
        InvestigateRunError::RunLocked { run_id: locked } => assert_eq!(locked, run_id),
        other => panic!("expected RunLocked, got {other:?}"),
    }

    // P1 regression: the losing continue left state.json byte-identical —
    // pending_turn is intact and the run is still resumable.
    let after = std::fs::read(&state_path).expect("read state after");
    assert_eq!(
        before, after,
        "a continue that lost the flock must leave state.json byte-identical"
    );
    let paused = store.load_state(&run_id).expect("load").expect("state");
    assert!(paused.is_paused(), "the run stays paused/resumable");
    assert_eq!(
        paused.pending_turn.expect("pending_turn intact").reason,
        PauseReason::Stalled
    );

    // Release the lock — the continue now succeeds and reaches quorum.
    drop(lock);
    let resumed = continue_investigate_with_sources(
        &store,
        &run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect("continue succeeds once the lock is released");
    assert_eq!(
        resumed.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// CLI pagination: unified keyset page envelope (agent.md 强制补强项 #5)
// ---------------------------------------------------------------------------

fn list_page(repo: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["investigate", "list", "--json"];
    args.extend_from_slice(extra);
    let output = run_libra(&args, repo, &[]);
    assert_cli_success(&output, "investigate list --json");
    serde_json::from_slice(&output.stdout).expect("investigate list stdout is JSON")
}

fn page_ids(page: &serde_json::Value) -> Vec<String> {
    page["data"]["items"]
        .as_array()
        .expect("items is an array")
        .iter()
        .map(|item| {
            item["run_id"]
                .as_str()
                .expect("run_id is a string")
                .to_string()
        })
        .collect()
}

/// `investigate list --json --limit --cursor` through the real CLI: the
/// unified `{schema_version, items, next_cursor, has_more}` envelope, a
/// full no-duplicate/no-loss cursor walk over more runs than one page
/// (including a same-timestamp `run_id DESC` tiebreak), and a malformed
/// cursor failing closed as one usage error.
#[test]
fn investigate_list_cli_paginates_with_keyset_cursor_envelope() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(temp.path());
    let store = store_for(&repo);

    // Seed N=7 > limit=3 runs with controlled started_at values
    // (fixed-width RFC 3339 micros — the keyset contract). run-5/run-6
    // share a timestamp to exercise the run_id DESC tiebreak.
    for (run_id, started_at) in [
        ("run-1", "2026-07-01T00:00:00.000000Z"),
        ("run-2", "2026-07-02T00:00:00.000000Z"),
        ("run-3", "2026-07-03T00:00:00.000000Z"),
        ("run-4", "2026-07-04T00:00:00.000000Z"),
        ("run-5", "2026-07-05T00:00:00.000000Z"),
        ("run-6", "2026-07-05T00:00:00.000000Z"),
        ("run-7", "2026-07-06T00:00:00.000000Z"),
    ] {
        let mut state = store
            .create_run(
                run_id,
                "seed topic",
                &["codex".to_string()],
                4,
                1,
                "sha-seed",
            )
            .expect("seed run");
        state.started_at = started_at.to_string();
        state.updated_at = started_at.to_string();
        state.terminal_state = Some(InvestigateTerminalState::Quorum);
        store.write_state(&state).expect("write seeded state");
    }
    let expected_order = [
        "run-7", "run-6", "run-5", "run-4", "run-3", "run-2", "run-1",
    ];

    // ---- Page 1: envelope shape + newest-first order. ----
    let page1 = list_page(&repo, &["--limit", "3"]);
    assert_eq!(page1["ok"], true);
    assert_eq!(page1["command"], "investigate_list");
    let data = page1["data"].as_object().expect("data is an object");
    let mut envelope_keys: Vec<&str> = data.keys().map(String::as_str).collect();
    envelope_keys.sort_unstable();
    assert_eq!(
        envelope_keys,
        ["has_more", "items", "next_cursor", "schema_version"],
        "the page envelope must carry exactly the unified keys"
    );
    assert_eq!(page1["data"]["schema_version"], 1);
    assert_eq!(page1["data"]["has_more"], true);
    assert_eq!(page_ids(&page1), &expected_order[0..3]);
    let cursor1 = page1["data"]["next_cursor"]
        .as_str()
        .expect("next_cursor is an opaque string")
        .to_string();

    // ---- Page 2 via the opaque cursor (round-trip). ----
    let page2 = list_page(&repo, &["--limit", "3", "--cursor", &cursor1]);
    assert_eq!(page2["data"]["has_more"], true);
    assert_eq!(page_ids(&page2), &expected_order[3..6]);
    let cursor2 = page2["data"]["next_cursor"]
        .as_str()
        .expect("second next_cursor")
        .to_string();

    // ---- Final page: remainder, no further cursor. ----
    let page3 = list_page(&repo, &["--limit", "3", "--cursor", &cursor2]);
    assert_eq!(page3["data"]["has_more"], false);
    assert!(page3["data"]["next_cursor"].is_null());
    assert_eq!(page_ids(&page3), &expected_order[6..]);

    // ---- Whole walk: no duplicates, no loss. ----
    let mut walked: Vec<String> = Vec::new();
    walked.extend(page_ids(&page1));
    walked.extend(page_ids(&page2));
    walked.extend(page_ids(&page3));
    assert_eq!(walked, expected_order, "cursor walk must be exact");

    // ---- Default limit (50) returns everything in one page. ----
    let all = list_page(&repo, &[]);
    assert_eq!(all["data"]["has_more"], false);
    assert_eq!(page_ids(&all).len(), 7);

    // ---- Malformed cursor fails closed as one usage error. ----
    let output = run_libra(
        &["investigate", "list", "--cursor", "not-a-cursor!!"],
        &repo,
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(129),
        "a malformed cursor is a usage error: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid --cursor"),
        "the refusal must be actionable: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// P1 regression: `clean` refuses unfinished (running/paused) runs
// ---------------------------------------------------------------------------

/// Codex P1: `clean --run`/`--all` must NOT drop a PAUSED (resumable) run
/// and its findings. `--run` refuses a non-terminal run with an actionable
/// hint; `--all` skips non-terminal runs (reporting the count) and removes
/// only terminal ones; once cancelled, the run becomes cleanable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn investigate_clean_refuses_unfinished_runs_and_all_skips_them() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    // A paused (resumable) run — its findings must survive `clean`.
    let paused = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "keep me",
            "sha-keep",
            vec![fake_investigator(
                "inv-a",
                &silent,
                &[],
                Duration::from_secs(60),
            )],
            4,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    assert!(
        store
            .load_state(&paused.run_id)
            .unwrap()
            .unwrap()
            .is_paused()
    );

    // A terminal (quorum) run — this one IS removable.
    let terminal = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "done",
            "sha-done",
            vec![fake_investigator(
                "inv-a",
                &conclude,
                &[],
                Duration::from_secs(60),
            )],
            4,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    assert_eq!(
        terminal.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );

    // `clean --run <paused>` refuses (exit 128, actionable).
    let output = run_libra(
        &["investigate", "clean", "--run", &paused.run_id],
        &repo,
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "clean must refuse a paused run: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        stderr.contains("has not finished") && stderr.contains("cancel"),
        "refusal must be actionable: {stderr}"
    );
    assert!(
        store.load_state(&paused.run_id).unwrap().is_some(),
        "the paused run must survive a refused clean --run"
    );

    // `clean --all` removes only the terminal run, skips the paused one.
    let output = run_libra(&["investigate", "clean", "--all", "--json"], &repo, &[]);
    assert_cli_success(&output, "investigate clean --all --json");
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("clean --all stdout is JSON");
    assert_eq!(
        report["data"]["removed"], 1,
        "only the terminal run removed"
    );
    assert_eq!(
        report["data"]["skipped_running"], 1,
        "the paused run must be skipped, not removed"
    );
    assert!(
        store.load_state(&paused.run_id).unwrap().is_some(),
        "the paused run must survive clean --all"
    );
    assert!(
        store.load_state(&terminal.run_id).unwrap().is_none(),
        "the terminal run was removed"
    );

    // After cancelling, `clean --run` removes it.
    assert_cli_success(
        &run_libra(&["investigate", "cancel", &paused.run_id], &repo, &[]),
        "investigate cancel",
    );
    assert_cli_success(
        &run_libra(
            &["investigate", "clean", "--run", &paused.run_id],
            &repo,
            &[],
        ),
        "investigate clean --run after cancel",
    );
    assert!(store.load_state(&paused.run_id).unwrap().is_none());
}

#[test]
fn investigate_orphan_cancel_cleans_proven_managed_attempt() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let run_uuid = uuid::Uuid::new_v4();
    let run_id = run_uuid.to_string();
    store
        .create_run(
            &run_id,
            "interrupted driver",
            &["codex".into()],
            4,
            1,
            "sha",
        )
        .unwrap();
    let run_dir = store.run_dir(&run_id).unwrap();
    let descriptor = create_task_workspace(
        &repo.join(".libra"),
        &run_dir,
        run_uuid,
        TaskWorkspaceKind::Workspace,
    )
    .unwrap();
    std::fs::write(descriptor.canonical_path.join("copied.txt"), b"owned copy").unwrap();
    store.record_workspace(&run_id, &descriptor).unwrap();

    let cancelled = run_libra(&["investigate", "cancel", &run_id], &repo, &[]);
    assert_cli_success(&cancelled, "orphan investigate cancel");
    assert_eq!(
        store.load_state(&run_id).unwrap().unwrap().terminal_state,
        Some(InvestigateTerminalState::Cancelled)
    );
    assert!(run_dir.exists(), "cancel preserves the run record");
    workspace_descriptor(&store, &repo, &run_id);
    assert_eq!(
        std::fs::read_dir(run_dir.join("workspace-intents"))
            .unwrap()
            .count(),
        0
    );
    assert_no_leaked_workspace(&repo);
}

#[test]
fn investigate_orphan_cancel_refuses_substituted_attempt_and_preserves_retry_intent() {
    let temp = tempfile::tempdir().unwrap();
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let run_uuid = uuid::Uuid::new_v4();
    let run_id = run_uuid.to_string();
    store
        .create_run(
            &run_id,
            "interrupted driver",
            &["codex".into()],
            4,
            1,
            "sha",
        )
        .unwrap();
    let run_dir = store.run_dir(&run_id).unwrap();
    let descriptor = create_task_workspace(
        &repo.join(".libra"),
        &run_dir,
        run_uuid,
        TaskWorkspaceKind::Workspace,
    )
    .unwrap();
    store.record_workspace(&run_id, &descriptor).unwrap();
    let state_before = std::fs::read(run_dir.join("state.json")).unwrap();
    let manifest_before = std::fs::read(run_dir.join("manifest.json")).unwrap();
    let intent_path = run_dir
        .join("workspace-intents")
        .join(format!("{}.intent.json", descriptor.attempt_id));
    let intent_before = std::fs::read(&intent_path).unwrap();
    let saved_attempt = temp.path().join("saved-owned-attempt");
    std::fs::rename(descriptor.attempt_root(), &saved_attempt).unwrap();
    let outside = temp.path().join("outside-sentinel");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), b"outside data survives").unwrap();
    std::os::unix::fs::symlink(&outside, descriptor.attempt_root()).unwrap();

    let cancelled = run_libra(&["investigate", "cancel", &run_id], &repo, &[]);
    assert!(
        !cancelled.status.success(),
        "substituted attempt must refuse cancel cleanup"
    );
    assert_eq!(
        std::fs::read(outside.join("keep.txt")).unwrap(),
        b"outside data survives"
    );
    assert_eq!(
        std::fs::read(run_dir.join("state.json")).unwrap(),
        state_before
    );
    assert_eq!(
        std::fs::read(run_dir.join("manifest.json")).unwrap(),
        manifest_before
    );
    assert_eq!(std::fs::read(&intent_path).unwrap(), intent_before);
    assert!(
        std::fs::symlink_metadata(descriptor.attempt_root())
            .unwrap()
            .file_type()
            .is_symlink()
    );

    std::fs::remove_file(descriptor.attempt_root()).unwrap();
    std::fs::rename(&saved_attempt, descriptor.attempt_root()).unwrap();
    assert_cli_success(
        &run_libra(&["investigate", "cancel", &run_id], &repo, &[]),
        "retry cancellation after restoring the proven attempt",
    );
    assert_eq!(
        std::fs::read(outside.join("keep.txt")).unwrap(),
        b"outside data survives"
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// P1 regression: the run budget accumulates from the persisted started_at
// ---------------------------------------------------------------------------

/// Codex P1: the run-level timeout budget (`max_turns * 120s`, cap 3600s)
/// is measured from the PERSISTED `started_at`, so repeated `continue`
/// resumes cannot dodge the cap. A run whose start is backdated past the
/// cap terminates as `timeout` on the next continue, without running
/// another turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn investigate_run_budget_accumulates_across_continue() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    // Pause the run (stall). max_turns 2 → run budget cap = 240s.
    let paused = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "why is startup slow",
            "sha-budget",
            vec![fake_investigator(
                "inv-a",
                &silent,
                &[],
                Duration::from_secs(60),
            )],
            2,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    assert_eq!(paused.pause_reason, Some(PauseReason::Stalled));

    // Backdate started_at well past the cap (simulating budget accumulated
    // across many resumes).
    let long_ago = chrono::Utc::now() - chrono::Duration::seconds(10_000);
    store
        .update_state(&paused.run_id, |state| {
            state.started_at = long_ago.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        })
        .expect("backdate started_at");

    // A would-be-concluding resume must instead terminate as timeout,
    // never running another turn.
    let resumed = continue_investigate_with_sources(
        &store,
        &paused.run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect("continue completes");
    assert_eq!(
        resumed.terminal_state,
        Some(InvestigateTerminalState::Timeout),
        "an over-budget resume must terminate as timeout"
    );
    assert_eq!(resumed.turns_executed, 0, "no turn ran once over budget");
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// R2 P1 regression: `clean --run` takes the lock even for corrupt state
// ---------------------------------------------------------------------------

/// Codex R2 P1: `clean --run` must acquire the run lock BEFORE deleting,
/// even when state.json is unreadable — a live run (holding `.lock`) whose
/// state is momentarily corrupt must not be deleted out from under its
/// driver. Holding the lock in-test stands in for a live driver process
/// (the CLI runs in a subprocess, so the flock genuinely contends).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_run_takes_the_lock_even_for_corrupt_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    // A terminal run, then corrupt its state.json (unreadable).
    let outcome = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "corrupt me",
            "sha-corrupt",
            vec![fake_investigator(
                "inv-a",
                &conclude,
                &[],
                Duration::from_secs(60),
            )],
            4,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    let run_id = outcome.run_id.clone();
    std::fs::write(store.state_path(&run_id).unwrap(), b"{ this is not json").unwrap();

    // Hold the run lock (simulating a live driver); `clean --run` must
    // refuse even though the state is corrupt (the corrupt-state allowance
    // must NOT bypass the lock).
    let lock = store.try_lock_run(&run_id).expect("hold run lock");
    let output = run_libra(&["investigate", "clean", "--run", &run_id], &repo, &[]);
    assert_eq!(
        output.status.code(),
        Some(128),
        "clean must refuse a locked (live) run even with corrupt state: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("being driven by another process"),
        "the refusal must say the run is live: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        store.run_dir(&run_id).unwrap().is_dir(),
        "the locked run must survive the refused clean"
    );

    // Release the lock: the corrupt (but lock-free) run is now cleanable.
    drop(lock);
    assert_cli_success(
        &run_libra(&["investigate", "clean", "--run", &run_id], &repo, &[]),
        "clean --run of a lock-free corrupt run",
    );
    assert!(!store.run_dir(&run_id).unwrap().exists());
}

// ---------------------------------------------------------------------------
// R2 P1 regression: continue on a terminal run is refused, state unchanged
// ---------------------------------------------------------------------------

/// Codex R2 P1: a `continue` on a terminal run is refused and MUST NOT
/// re-finalize it or run another turn — the persisted state is byte-for-
/// byte unchanged. (The locked TOCTOU re-check in `drive` is the last line
/// of defense; the pre-lock precheck returns the same `AlreadyTerminal`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_on_terminal_run_refused_leaves_state_unchanged() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    let outcome = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "already done",
            "sha-terminal",
            vec![fake_investigator(
                "inv-a",
                &conclude,
                &[],
                Duration::from_secs(60),
            )],
            4,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    let before = std::fs::read(store.state_path(&outcome.run_id).unwrap()).unwrap();

    let err = continue_investigate_with_sources(
        &store,
        &outcome.run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect_err("a terminal run cannot be continued");
    assert!(matches!(err, InvestigateRunError::AlreadyTerminal { .. }));

    let after = std::fs::read(store.state_path(&outcome.run_id).unwrap()).unwrap();
    assert_eq!(
        before, after,
        "a refused continue must leave the terminal state.json byte-identical"
    );
    let state = store.load_state(&outcome.run_id).unwrap().unwrap();
    assert_eq!(state.turn, 1, "no new turn ran on the terminal run");
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// R2 P1 regression: a corrupt started_at fails closed (terminal timeout)
// ---------------------------------------------------------------------------

/// Codex R2 P1: a corrupt/unparseable `started_at` fails CLOSED — the
/// resume terminates as `timeout` rather than being granted a fresh full
/// budget (which would let a stalled/failed run evade the wall-clock cap).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupt_started_at_terminates_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");

    // Pause the run (stall).
    let paused = run_bounded(
        &store,
        InvestigateRunRequest::new(
            &repo,
            "why is startup slow",
            "sha-anchor",
            vec![fake_investigator(
                "inv-a",
                &silent,
                &[],
                Duration::from_secs(60),
            )],
            4,
            1,
        ),
        InvestigateCancelHandle::new(),
        120,
    )
    .await;
    assert_eq!(paused.pause_reason, Some(PauseReason::Stalled));

    // Corrupt the wall-clock anchor.
    store
        .update_state(&paused.run_id, |state| {
            state.started_at = "garbage-not-a-timestamp".to_string();
        })
        .expect("corrupt started_at");

    // A would-be-concluding resume must terminate closed (timeout).
    let resumed = continue_investigate_with_sources(
        &store,
        &paused.run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(60),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect("continue completes");
    assert_eq!(
        resumed.terminal_state,
        Some(InvestigateTerminalState::Timeout),
        "a corrupt started_at must fail closed as timeout, not a fresh budget"
    );
    assert_eq!(
        resumed.turns_executed, 0,
        "no turn ran with a corrupt anchor"
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// A0-04: run-level admission / queue enforcement (shared with review)
// ---------------------------------------------------------------------------

fn seed_admission(repo: &Path, slots: usize, queued: usize) {
    let admission = repo
        .join(".libra")
        .join("sessions")
        .join("agent-runs")
        .join(".admission");
    let pid = std::process::id().to_string();
    for (dir, n) in [("slots", slots), ("queue", queued)] {
        let d = admission.join(dir);
        std::fs::create_dir_all(&d).expect("create admission subdir");
        for i in 0..n {
            std::fs::write(d.join(format!("seed-{dir}-{i:03}")), &pid).expect("write ticket");
        }
    }
}

/// A0-04: `libra investigate` honours the same shared run-level admission
/// queue as `libra review` — a full queue (2 active + 10 queued) refuses a
/// fresh run fail-closed with `LBR-AGENT-014` (exit 128) on both surfaces.
#[test]
fn run_level_concurrency_rejects_when_queue_full() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    seed_admission(&repo, 2, 10);

    let output = run_libra(
        &[
            "investigate",
            "start",
            "--topic",
            "why is X slow",
            "--agent",
            "codex",
        ],
        &repo,
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "a full queue must refuse fatally (128): stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(
        stderr.contains("LBR-AGENT-014"),
        "stderr must carry the run-queue-full code: {stderr}"
    );

    let output = run_libra(
        &[
            "investigate",
            "start",
            "--topic",
            "why is X slow",
            "--agent",
            "codex",
        ],
        &repo,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let json_start = stderr
        .rfind("\n{")
        .map(|index| index + 1)
        .or_else(|| stderr.find('{'))
        .expect("structured stderr must carry a JSON error report");
    let report: serde_json::Value =
        serde_json::from_str(stderr[json_start..].trim()).expect("JSON error report parses");
    assert_eq!(report["error_code"], "LBR-AGENT-014");
    assert_eq!(report["exit_code"], 128);
}

// ---------------------------------------------------------------------------
// A0-06: manual attach command surface objectizes external files
// ---------------------------------------------------------------------------

/// `libra investigate attach <run_id> <file>` redacts the external file,
/// objectizes it, and records a `manual_attach` manifest entry.
#[test]
fn investigate_artifacts_objectized() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let run = store
        .create_run(
            "attach-run",
            "why is X slow",
            &["codex".to_string()],
            4,
            1,
            "sha-attach",
        )
        .expect("create run");

    let attach_file = temp.path().join("external-context.md");
    std::fs::write(
        &attach_file,
        format!("external context body\ncredential {FAKE_CREDENTIAL}\n"),
    )
    .expect("write attach file");

    let out = run_libra(
        &[
            "investigate",
            "attach",
            &run.run_id,
            attach_file.to_str().unwrap(),
        ],
        &repo,
        &[],
    );
    assert!(
        out.status.success(),
        "investigate attach must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let manifest = store
        .load_manifest(&run.run_id)
        .expect("load manifest")
        .expect("manifest exists");
    assert_eq!(manifest.manual_attach.len(), 1, "one attachment recorded");
    let entry = &manifest.manual_attach[0];
    assert_eq!(entry["provenance"], "manual");
    assert_eq!(entry["name"], "external-context.md");
    let oid = entry["oid"].as_str().expect("attachment oid");

    let obj_path = repo
        .join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    let raw = std::fs::read(&obj_path).expect("attachment object on disk");
    let mut decoder = flate2::read::ZlibDecoder::new(&raw[..]);
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("zlib decode attachment");
    let header_end = decoded.iter().position(|&b| b == 0).expect("object header");
    let text = String::from_utf8_lossy(&decoded[header_end + 1..]).to_string();
    assert!(
        text.contains("external context body"),
        "content preserved: {text}"
    );
    assert!(
        !text.contains(FAKE_CREDENTIAL),
        "the credential must be redacted out of the attachment: {text}"
    );

    // An untrusted basename (secret + newline/tab/ANSI) is redacted + fully
    // control-stripped before it is recorded.
    let leaky_name = format!("leak-{FAKE_CREDENTIAL}-\u{1b}\n\ty.md");
    let leaky_file = temp.path().join(&leaky_name);
    std::fs::write(&leaky_file, "second body\n").expect("write leaky-name file");
    let out = run_libra(
        &[
            "investigate",
            "attach",
            &run.run_id,
            leaky_file.to_str().unwrap(),
        ],
        &repo,
        &[],
    );
    assert!(
        out.status.success(),
        "leaky-name attach: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = store.load_manifest(&run.run_id).unwrap().unwrap();
    let name2 = manifest.manual_attach[1]["name"]
        .as_str()
        .expect("attachment name");
    assert!(
        !name2.contains(FAKE_CREDENTIAL),
        "the basename must be redacted: {name2}"
    );
    assert!(
        !name2.chars().any(|c| c.is_control()),
        "the basename must have every control char stripped: {name2:?}"
    );

    // A failed read of a hostile path must not leak the secret/path either.
    let missing = temp.path().join(format!("missing-{FAKE_CREDENTIAL}.md"));
    let out = run_libra(
        &[
            "investigate",
            "attach",
            &run.run_id,
            missing.to_str().unwrap(),
        ],
        &repo,
        &[],
    );
    assert!(!out.status.success(), "attaching a missing file must fail");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(FAKE_CREDENTIAL),
        "the read-error must not leak the secret from the path"
    );
}

// ---------------------------------------------------------------------------
// A0-09: findings retention GC removes an expired terminal run
// ---------------------------------------------------------------------------

/// A real finalized investigate run's manifest carries the retention fields;
/// once backdated past the `agent.retention.findings_days` window,
/// `libra agent clean --gc` removes the run dir and, since PD-04, reclaims
/// the objectized findings blob with it — unless a surviving run still names
/// that oid or a ref reaches it (content addressing lets a findings blob
/// collide with one history needs).
#[test]
fn findings_retention_manifest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    store
        .create_run(
            "gc-run",
            "why is X slow",
            &["codex".to_string()],
            4,
            1,
            "sha",
        )
        .expect("create run");
    store
        .write_findings("gc-run", "investigate finding body\n")
        .expect("write findings");
    store
        .write_manifest_terminal(
            "gc-run",
            Some(InvestigateTerminalState::Quorum),
            libra::internal::ai::review::store::RedactionReportSummary::default(),
        )
        .expect("finalize objectizes findings");
    // This test writes through the in-process store and then starts a separate
    // destructive-clean process. Drain the producer's object-index queue and
    // reconcile any budget-exhausted repair markers so the child sees a clean
    // catalog state without hitting transient SQLite contention leftovers.
    let db_path = repo.join(".libra").join(libra::utils::util::DATABASE);
    tokio::runtime::Runtime::new()
        .expect("create reconcile runtime")
        .block_on(async {
            assert!(
                libra::utils::client_storage::ClientStorage::wait_for_background_tasks_until(
                    Instant::now() + Duration::from_secs(60),
                )
                .await,
                "timed out waiting for findings retention object-index updates"
            );
            let mut reconciled = false;
            for _ in 0..100 {
                let outcome =
                    libra::utils::client_storage::ClientStorage::repair_pending_object_index_updates(
                        &db_path,
                    )
                    .await
                    .expect("reconcile findings retention object-index repair markers");
                if !outcome.remaining {
                    reconciled = true;
                    break;
                }
            }
            assert!(
                reconciled,
                "findings retention object-index repair markers did not reconcile within 100 replay pages"
            );
        });

    let run_dir = repo.join(".libra/sessions/agent-runs/gc-run");
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["terminal_state"], "quorum");
    let findings_oid = manifest["findings_oid"]
        .as_str()
        .expect("A0-06 findings_oid")
        .to_string();
    let blob = repo
        .join(".libra/objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    assert!(blob.exists(), "findings blob objectized");

    let mut backdated = manifest.clone();
    backdated["updated_at"] = serde_json::json!("2000-01-01T00:00:00.000000Z");
    std::fs::write(
        run_dir.join("manifest.json"),
        serde_json::to_vec(&backdated).unwrap(),
    )
    .unwrap();

    let out = run_libra(&["agent", "clean", "--gc"], &repo, &[]);
    assert!(
        out.status.success(),
        "clean --gc: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!run_dir.exists(), "the expired terminal run dir is GC'd");
    // PD-04: the findings blob is reclaimed with the run. Nothing else names
    // this oid and no ref reaches it, so it is genuinely garbage — the two
    // conservative exceptions (a surviving run's oid, a ref-reachable oid)
    // are covered by the unit test in `command::agent::clean`.
    assert!(
        !blob.exists(),
        "the expired run's findings blob is reclaimed with it, not leaked"
    );
}

// ---------------------------------------------------------------------------
// PD-02: checkpoint-scoped investigation (`start --checkpoint <id>`)
// ---------------------------------------------------------------------------

/// Write one raw git tree object; entries are `(mode, name, oid)`.
#[cfg(feature = "storage-sqlite")]
fn write_tree_object(libra_dir: &Path, entries: &[(&str, &str, &str)]) -> String {
    let mut body = Vec::new();
    for (mode, name, oid) in entries {
        body.extend_from_slice(mode.as_bytes());
        body.push(b' ');
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&hex::decode(oid).expect("valid oid hex"));
    }
    libra::utils::object::write_git_object(libra_dir, "tree", &body)
        .expect("write tree object")
        .to_string()
}

/// Fabricate a real legacy-v1 checkpoint (blobs + v1 tree chain + catalog
/// rows). Returns `(metadata_oid, transcript_oid)`.
#[cfg(feature = "storage-sqlite")]
async fn seed_v1_checkpoint(
    repo: &Path,
    checkpoint_id: &str,
    metadata: &[u8],
    transcript: &[u8],
) -> (String, String) {
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};

    let libra_dir = repo.join(".libra");
    let metadata_oid = libra::utils::object::write_git_object(&libra_dir, "blob", metadata)
        .expect("write metadata blob")
        .to_string();
    let transcript_oid = libra::utils::object::write_git_object(&libra_dir, "blob", transcript)
        .expect("write transcript blob")
        .to_string();
    let transcript_tree =
        write_tree_object(&libra_dir, &[("100644", "claude_code", &transcript_oid)]);
    let inner_tree = write_tree_object(
        &libra_dir,
        &[
            ("100644", "metadata.json", &metadata_oid),
            ("40000", "transcript", &transcript_tree),
        ],
    );
    let prefix_tree = write_tree_object(&libra_dir, &[("40000", &checkpoint_id[2..], &inner_tree)]);
    let checkpoint_tree =
        write_tree_object(&libra_dir, &[("40000", &checkpoint_id[..2], &prefix_tree)]);
    let root_tree = write_tree_object(&libra_dir, &[("40000", "checkpoint", &checkpoint_tree)]);

    let url = format!("sqlite://{}", libra_dir.join("libra.db").display());
    let mut opts = ConnectOptions::new(url);
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, \
         working_dir, started_at, last_event_at) \
         VALUES ('sess-pd02-inv', 'claude_code', 'sess-pd02-inv-provider', 'stopped', \
                 '/tmp/repo', 1, 1)",
        [],
    ))
    .await
    .expect("seed agent_session");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, \
         tree_oid, metadata_blob_oid, traces_commit, created_at) \
         VALUES (?, 'sess-pd02-inv', 'committed', NULL, ?, ?, \
                 '64c851d2df4228ecd86e0d7aa54d1ba8c4fa4efc', 1783206712)",
        [
            checkpoint_id.into(),
            root_tree.into(),
            metadata_oid.clone().into(),
        ],
    ))
    .await
    .expect("seed agent_checkpoint");
    (metadata_oid, transcript_oid)
}

/// Same v1 catalog as [`seed_v1_checkpoint`], plus one closed reasoning leaf.
/// Returns `(metadata_oid, transcript_oid, artifact_oid)`.
#[cfg(feature = "storage-sqlite")]
async fn seed_v1_checkpoint_with_closed_artifact(
    repo: &Path,
    checkpoint_id: &str,
    metadata: &[u8],
    transcript: &[u8],
    artifact: &[u8],
) -> (String, String, String, String) {
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};

    let libra_dir = repo.join(".libra");
    let metadata_oid = libra::utils::object::write_git_object(&libra_dir, "blob", metadata)
        .expect("write metadata blob")
        .to_string();
    let transcript_oid = libra::utils::object::write_git_object(&libra_dir, "blob", transcript)
        .expect("write transcript blob")
        .to_string();
    let artifact_oid = libra::utils::object::write_git_object(&libra_dir, "blob", artifact)
        .expect("write artifact blob")
        .to_string();
    use sha2::{Digest, Sha256};
    let artifact_name = hex::encode(Sha256::digest(artifact));
    let manifest = serde_json::json!({"schema_version":1,
        "entries":{"metadata":{"path":"metadata.json","oid":metadata_oid},
            "transcript":{"path":"transcript/claude_code","oid":transcript_oid}},
        "reasoning_artifacts":[{"path":format!("reasoning/encrypted/{artifact_name}"),"oid":artifact_oid,
            "sha256":artifact_name,"byte_len":artifact.len(),
            "locator":"claude_code:msg=0/part=0/metadata=signature","provider":"claude_code",
            "source_kind":"signature","availability":"encrypted_unavailable","decrypt_capability":"none"}]});
    let manifest_oid = libra::utils::object::write_git_object(
        &libra_dir,
        "blob",
        &serde_json::to_vec(&manifest).expect("synthetic manifest"),
    )
    .expect("manifest blob")
    .to_string();
    let encrypted_tree =
        write_tree_object(&libra_dir, &[("100644", &artifact_name, &artifact_oid)]);
    let reasoning_tree = write_tree_object(&libra_dir, &[("40000", "encrypted", &encrypted_tree)]);
    let transcript_tree =
        write_tree_object(&libra_dir, &[("100644", "claude_code", &transcript_oid)]);
    let inner_tree = write_tree_object(
        &libra_dir,
        &[
            ("100644", "manifest.json", &manifest_oid),
            ("100644", "metadata.json", &metadata_oid),
            ("40000", "reasoning", &reasoning_tree),
            ("40000", "transcript", &transcript_tree),
        ],
    );
    let prefix_tree = write_tree_object(&libra_dir, &[("40000", &checkpoint_id[2..], &inner_tree)]);
    let checkpoint_tree =
        write_tree_object(&libra_dir, &[("40000", &checkpoint_id[..2], &prefix_tree)]);
    let root_tree = write_tree_object(&libra_dir, &[("40000", "checkpoint", &checkpoint_tree)]);

    let url = format!("sqlite://{}", libra_dir.join("libra.db").display());
    let mut opts = ConnectOptions::new(url);
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, \
         working_dir, started_at, last_event_at) \
         VALUES ('sess-pd02-inv', 'claude_code', 'sess-pd02-inv-provider', 'stopped', \
                 '/tmp/repo', 1, 1)",
        [],
    ))
    .await
    .expect("seed agent_session");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, \
         tree_oid, metadata_blob_oid, traces_commit, created_at) \
         VALUES (?, 'sess-pd02-inv', 'committed', NULL, ?, ?, \
                 '64c851d2df4228ecd86e0d7aa54d1ba8c4fa4efc', 1783206712)",
        [
            checkpoint_id.into(),
            root_tree.into(),
            metadata_oid.clone().into(),
        ],
    ))
    .await
    .expect("seed agent_checkpoint");
    (metadata_oid, transcript_oid, artifact_oid, manifest_oid)
}

/// PD-02 acceptance for `investigate`: a checkpoint-scoped run consumes
/// ONLY the named checkpoint — the investigators' workspace is the
/// materialized checkpoint content, the scope is persisted in the run
/// state (so a resume can never fall back to the worktree), and a
/// missing checkpoint fails closed with no run residue.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn investigate_checkpoint_scoped() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let (metadata_oid, transcript_oid) =
        seed_v1_checkpoint(&repo, checkpoint_id, metadata, transcript).await;

    // ---- Engine-level consumption proof: the investigator lists its
    // workspace and concludes; the stance shows exactly the checkpoint
    // files and never the repo's tracked content. ----
    let store = store_for(&repo);
    let probe = checkpoint_probe(true);
    let mut request = InvestigateRunRequest::new(
        repo.clone(),
        "review the captured transcript",
        "0000000000000000000000000000000000000000",
        vec![fake_investigator(
            "lister",
            Path::new("/bin/sh"),
            &["-c", &probe],
            Duration::from_secs(30),
        )],
        2,
        1,
    );
    request.checkpoint_input = Some(CheckpointInputSpec {
        checkpoint_id: checkpoint_id.to_string(),
        files: vec![
            CheckpointInputFile {
                rel_path: "metadata.json".to_string(),
                oid: metadata_oid.clone(),
            },
            CheckpointInputFile {
                rel_path: "transcript/claude_code".to_string(),
                oid: transcript_oid.clone(),
            },
        ],
    });
    let outcome = run_bounded(&store, request, InvestigateCancelHandle::new(), 60).await;
    assert_eq!(
        outcome.terminal_state,
        Some(InvestigateTerminalState::Quorum),
        "the concluding lister reaches quorum: {outcome:?}"
    );
    let run_dir = outcome.run_dir.clone();
    let descriptor = workspace_descriptor(&store, &repo, &outcome.run_id);
    assert_eq!(descriptor.kind, TaskWorkspaceKind::CheckpointInput);
    assert!(!run_dir.join("checkpoint-input").exists());
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).expect("state.json"))
            .expect("state json");
    // The scope is persisted with the run: a resume re-materializes the
    // SAME checkpoint and can never fall back to the current worktree.
    assert_eq!(
        state["checkpoint_input"]["checkpoint_id"], checkpoint_id,
        "{state}"
    );
    let ws = state["workspace_root"].as_str().expect("workspace_root");
    assert!(
        ws.ends_with("checkpoint-input"),
        "the run's workspace IS the checkpoint input: {ws}"
    );
    let summary = state["stances"][0]["summary"]
        .as_str()
        .expect("stance summary");
    assert!(summary.contains("metadata.json"), "{summary}");
    assert!(summary.contains("claude_code"), "{summary}");
    assert!(
        summary.contains("exact checkpoint bytes verified"),
        "{summary}"
    );
    assert!(summary.contains("captured turn"), "{summary}");
    assert!(
        !summary.contains("tracked.txt"),
        "no repo content leaks into a scoped workspace: {summary}"
    );
    assert_no_leaked_workspace(&repo);

    // ---- CLI: a missing checkpoint fails closed with no run residue. ----
    let runs_root = repo.join(".libra/sessions/agent-runs");
    let runs_before: usize = std::fs::read_dir(&runs_root)
        .map(|d| d.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    let missing = run_libra(
        &[
            "investigate",
            "start",
            "--topic",
            "scoped",
            "--agent",
            "codex",
            "--checkpoint",
            "no-such-checkpoint",
        ],
        &repo,
        &[],
    );
    assert!(!missing.status.success(), "missing checkpoint fails closed");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("no checkpoint matches id 'no-such-checkpoint'"),
        "actionable refusal: {stderr}"
    );
    let runs_after: usize = std::fs::read_dir(&runs_root)
        .map(|d| d.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    assert_eq!(
        runs_before, runs_after,
        "no run residue for a missing checkpoint"
    );

    // ---- Doctor: scoped runs introduce no orphan/warning class. ----
    let doctor = run_libra(&["--json", "agent", "doctor"], &repo, &[]);
    assert!(
        doctor.status.success(),
        "agent doctor: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&doctor.stdout).trim()).expect("doctor json");
    assert_eq!(doc["data"]["orphan_checkpoints"], 0, "{doc}");
    assert_eq!(
        doc["data"]["checkpoint_store"]["findings"],
        serde_json::json!([]),
        "{doc}"
    );
    assert_eq!(
        doc["data"]["findings_store"]["findings"],
        serde_json::json!([]),
        "{doc}"
    );
}

/// A paused scoped run keeps its spec. Continue re-materializes through the
/// validating wrapper without chmod, and the ordinary bytes stay put.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_02_persisted_spec_resume() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let artifact = b"CLOSED-ARTIFACT-CANARY";
    let (metadata_oid, transcript_oid, artifact_oid, manifest_oid) =
        seed_v1_checkpoint_with_closed_artifact(
            &repo,
            checkpoint_id,
            metadata,
            transcript,
            artifact,
        )
        .await;
    let artifact_loose = repo
        .join(".libra")
        .join("objects")
        .join(&artifact_oid[..2])
        .join(&artifact_oid[2..]);
    std::fs::remove_file(&artifact_loose).expect("drop the closed artifact object");
    let store = store_for(&repo);
    let silent_probe = checkpoint_probe(false);
    let concluding_probe = checkpoint_probe(true);
    let mut request = InvestigateRunRequest::new(
        repo.clone(),
        "review the captured transcript",
        "0000000000000000000000000000000000000000",
        vec![fake_investigator(
            "inv-a",
            Path::new("/bin/sh"),
            &["-c", &silent_probe],
            Duration::from_secs(30),
        )],
        4,
        1,
    );
    request.checkpoint_input = Some(CheckpointInputSpec {
        checkpoint_id: checkpoint_id.to_string(),
        files: vec![
            CheckpointInputFile {
                rel_path: "manifest.json".into(),
                oid: manifest_oid,
            },
            CheckpointInputFile {
                rel_path: "metadata.json".to_string(),
                oid: metadata_oid,
            },
            CheckpointInputFile {
                rel_path: "transcript/claude_code".to_string(),
                oid: transcript_oid,
            },
        ],
    });
    let paused = run_bounded(&store, request, InvestigateCancelHandle::new(), 60).await;
    assert_eq!(paused.terminal_state, None, "silent investigator pauses");
    assert_eq!(paused.pause_reason, Some(PauseReason::Stalled));
    let first_attempt = workspace_descriptor(&store, &repo, &paused.run_id);
    assert_eq!(first_attempt.kind, TaskWorkspaceKind::CheckpointInput);
    assert!(!paused.run_dir.join("checkpoint-input").exists());
    std::fs::create_dir_all(&first_attempt.canonical_path).unwrap();
    let old_sentinel = first_attempt
        .canonical_path
        .join("previous-attempt-sentinel");
    std::fs::write(&old_sentinel, b"never overwrite an old attempt").unwrap();
    assert!(
        !artifact_loose.exists(),
        "the loose artifact object stays absent"
    );
    let mut catalog_retries = 0;
    let resumed = loop {
        let result = continue_investigate_with_sources(
            &store,
            &paused.run_id,
            vec![fake_investigator(
                "inv-a",
                Path::new("/bin/sh"),
                &["-c", &concluding_probe],
                Duration::from_secs(30),
            )],
            &repo,
            DEFAULT_INVESTIGATOR_TIMEOUT,
            true,
            DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
            InvestigateCancelHandle::new(),
        )
        .await;
        match result {
            Ok(outcome) => break outcome,
            Err(InvestigateRunError::Store(error))
                if error
                    .to_string()
                    .contains("checkpoint catalog is unavailable")
                    && catalog_retries < 8 =>
            {
                // The readonly catalog deliberately uses a zero SQLite busy
                // timeout. A concurrent repository writer is retryable here:
                // this continue path leaves the paused run unchanged.
                catalog_retries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("continue re-materializes the persisted spec: {error}"),
        }
    };
    assert_eq!(
        resumed.terminal_state,
        Some(InvestigateTerminalState::Quorum)
    );
    let second_attempt = workspace_descriptor(&store, &repo, &paused.run_id);
    assert_ne!(first_attempt.attempt_id, second_attempt.attempt_id);
    assert_eq!(
        std::fs::read(&old_sentinel).unwrap(),
        b"never overwrite an old attempt"
    );
    std::fs::remove_dir_all(first_attempt.attempt_root()).unwrap();
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(resumed.run_dir.join("state.json")).expect("state.json"),
    )
    .expect("state json");
    assert!(
        state["workspace_root"]
            .as_str()
            .unwrap_or("")
            .ends_with("checkpoint-input"),
        "{state}"
    );
    assert!(
        state["checkpoint_input"].get("root_oid").is_none(),
        "resume does not invent a historical root id: {state}"
    );
    assert!(
        !artifact_loose.exists(),
        "continue does not read the artifact"
    );
    assert!(
        state["stances"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("exact checkpoint bytes verified")
    );
    assert_no_leaked_workspace(&repo);
}

/// Real binary start/continue: the first pass genuinely pauses, then a legacy
/// full-list saved spec excludes only its exact proved artifact tuple. The
/// named codex executable is an isolated synthetic shell fixture, never an
/// installed agent or a model. The 0555 input is not manually chmodded.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_02_binary_legacy_full_list_resume() {
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let artifact = b"BINARY-CLOSED-ARTIFACT-CANARY";
    let (_, _, artifact_oid, _) = seed_v1_checkpoint_with_closed_artifact(
        &repo,
        checkpoint_id,
        metadata,
        transcript,
        artifact,
    )
    .await;
    let artifact_path = format!(
        "reasoning/encrypted/{}",
        hex::encode(Sha256::digest(artifact))
    );
    let loose = repo
        .join(".libra/objects")
        .join(&artifact_oid[..2])
        .join(&artifact_oid[2..]);
    std::fs::remove_file(&loose).expect("real missing-artifact-body trap");
    let fake_bin = temp.path().join("only-synthetic-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    let codex = fake_bin.join("codex");
    std::fs::write(&codex, format!("#!/bin/sh\n{}\n", checkpoint_probe(false))).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", fake_bin.display());
    let started = run_libra(
        &[
            "--json",
            "investigate",
            "start",
            "--topic",
            "captured only",
            "--checkpoint",
            checkpoint_id,
            "--agent",
            "codex",
            "--max-turns",
            "4",
            "--quorum",
            "1",
        ],
        &repo,
        &[("PATH", &path)],
    );
    assert_cli_success(&started, "actual binary first pass");
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).expect("start JSON");
    let row = &started["data"];
    assert!(
        row["terminal_state"].is_null(),
        "first pass is a real pause: {row}"
    );
    assert_eq!(row["pause_reason"], "stalled");
    let run_id = row["run_id"].as_str().unwrap();
    let run_dir = PathBuf::from(row["run_dir"].as_str().unwrap());
    let store = store_for(&repo);
    let first_attempt = workspace_descriptor(&store, &repo, run_id);
    assert!(!run_dir.join("checkpoint-input").exists());
    // Reconstruct a legacy readonly input to prove resume neither adopts nor
    // mutates it; the newly materialized attempt lives in the managed root.
    let input = seed_legacy_checkpoint_input(&run_dir, metadata, transcript);
    assert_eq!(
        std::fs::metadata(&input).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        std::fs::read(input.join("metadata.json")).unwrap(),
        metadata
    );
    assert_eq!(
        std::fs::read(input.join("transcript/claude_code")).unwrap(),
        transcript
    );
    assert!(!input.join("reasoning").exists());
    let state_path = run_dir.join("state.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(state["checkpoint_input"]["checkpoint_id"], checkpoint_id);
    state["checkpoint_input"]["files"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"rel_path":artifact_path,"oid":artifact_oid}));
    std::fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    // Only the synthetic executable changes. The prior readonly input and
    // all ordinary captured objects stay untouched before continue.
    std::fs::write(&codex, format!("#!/bin/sh\n{}\n", checkpoint_probe(true))).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let continued = run_libra(
        &["--json", "investigate", "continue", run_id],
        &repo,
        &[("PATH", &path)],
    );
    assert_cli_success(
        &continued,
        "actual binary legacy full-list continue without chmod",
    );
    let continued: serde_json::Value = serde_json::from_slice(&continued.stdout).unwrap();
    assert_eq!(continued["data"]["terminal_state"], "quorum");
    assert_eq!(
        std::fs::metadata(&input).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        std::fs::read(input.join("metadata.json")).unwrap(),
        metadata
    );
    assert_eq!(
        std::fs::read(input.join("transcript/claude_code")).unwrap(),
        transcript
    );
    assert!(!input.join("reasoning").exists());
    assert!(
        !loose.exists(),
        "neither binary pass opened/recreated the missing closed payload"
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state_path).unwrap()).unwrap();
    assert_eq!(state["checkpoint_input"]["checkpoint_id"], checkpoint_id);
    assert!(state["checkpoint_input"].get("root_oid").is_none());
    let second_attempt = workspace_descriptor(&store, &repo, run_id);
    assert_ne!(first_attempt.attempt_id, second_attempt.attempt_id);
    let findings = std::fs::read_to_string(run_dir.join("findings.md")).unwrap();
    assert!(findings.contains("exact checkpoint bytes verified"));
    assert!(!findings.contains(std::str::from_utf8(artifact).unwrap()));
    assert_no_leaked_workspace(&repo);
}

/// A paused continue whose catalog cannot be opened returns the store error
/// before any state or input mutation and does not launch an investigator.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_02_persisted_spec_resume_catalog_unavailable() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let (metadata_oid, transcript_oid) =
        seed_v1_checkpoint(&repo, checkpoint_id, metadata, transcript).await;
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let silent = stage_fixture(&fixtures, "investigator-silent.sh");
    let conclude = stage_fixture(&fixtures, "investigator-conclude.sh");
    let mut request = InvestigateRunRequest::new(
        repo.clone(),
        "review the captured transcript",
        "0000000000000000000000000000000000000000",
        vec![fake_investigator(
            "inv-a",
            &silent,
            &[],
            Duration::from_secs(30),
        )],
        4,
        1,
    );
    request.checkpoint_input = Some(CheckpointInputSpec {
        checkpoint_id: checkpoint_id.to_string(),
        files: vec![
            CheckpointInputFile {
                rel_path: "metadata.json".to_string(),
                oid: metadata_oid,
            },
            CheckpointInputFile {
                rel_path: "transcript/claude_code".to_string(),
                oid: transcript_oid,
            },
        ],
    });
    let paused = run_bounded(&store, request, InvestigateCancelHandle::new(), 60).await;
    assert_eq!(paused.terminal_state, None, "silent investigator pauses");
    workspace_descriptor(&store, &repo, &paused.run_id);
    let input =
        seed_legacy_checkpoint_input(&paused.run_dir, metadata, transcript).join("metadata.json");
    let state_before = std::fs::read(paused.run_dir.join("state.json")).expect("state");
    let bytes_before = std::fs::read(&input).expect("input");
    let mode_before = std::fs::metadata(&input)
        .expect("mode")
        .permissions()
        .mode();
    std::fs::remove_file(repo.join(".libra").join("libra.db")).expect("remove catalog");
    let err = continue_investigate_with_sources(
        &store,
        &paused.run_id,
        vec![fake_investigator(
            "inv-a",
            &conclude,
            &[],
            Duration::from_secs(30),
        )],
        &repo,
        DEFAULT_INVESTIGATOR_TIMEOUT,
        true,
        DEFAULT_CLAUDE_REVIEW_MAX_BUDGET_USD,
        InvestigateCancelHandle::new(),
    )
    .await
    .expect_err("missing catalog must not continue");
    assert!(
        matches!(err, InvestigateRunError::Store(_)),
        "catalog transport failure stays a store error: {err}"
    );
    assert!(
        err.to_string().contains("catalog"),
        "actionable catalog error: {err}"
    );
    assert_eq!(
        std::fs::read(paused.run_dir.join("state.json")).expect("state after"),
        state_before
    );
    assert_eq!(std::fs::read(&input).expect("input after"), bytes_before);
    assert_eq!(
        std::fs::metadata(&input)
            .expect("mode after")
            .permissions()
            .mode(),
        mode_before
    );
    assert_no_leaked_workspace(&repo);
}

/// A real synthetic run proves managed input consumption and cleanup, then an
/// explicit schema-1 readonly fixture exercises legacy run-directory cleanup.
#[cfg(feature = "storage-sqlite")]
async fn scoped03_completed_fixture(root: &Path) -> (PathBuf, String, PathBuf) {
    let repo = init_committed_repo(root);
    let id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    seed_v1_checkpoint(&repo, id, metadata, transcript).await;
    let bin = root.join("only-synthetic-bin");
    std::fs::create_dir(&bin).unwrap();
    let codex = bin.join("codex");
    std::fs::write(&codex, format!("#!/bin/sh\n{}\n", checkpoint_probe(true))).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
    let output = run_libra(
        &[
            "--json",
            "investigate",
            "start",
            "--topic",
            "captured only",
            "--checkpoint",
            id,
            "--agent",
            "codex",
            "--max-turns",
            "4",
            "--quorum",
            "1",
        ],
        &repo,
        &[("PATH", &path)],
    );
    assert_cli_success(&output, "actual synthetic scoped firstpass");
    let output: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["data"]["terminal_state"], "quorum");
    let id = output["data"]["run_id"].as_str().unwrap().to_owned();
    let run_root = repo.join(".libra/sessions/agent-runs").join(&id);
    workspace_descriptor(&store_for(&repo), &repo, &id);
    assert!(!run_root.join("checkpoint-input").exists());
    let input = seed_legacy_checkpoint_input(&run_root, metadata, transcript);
    for name in ["state.json", "manifest.json"] {
        let path = run_root.join(name);
        let mut document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        document["schema_version"] = serde_json::json!(1);
        document
            .as_object_mut()
            .unwrap()
            .remove("workspace_descriptor");
        if name == "state.json" {
            document["workspace_root"] = serde_json::json!(input);
        }
        std::fs::write(path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    }
    assert_eq!(
        std::fs::metadata(&input).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_eq!(
        std::fs::read(input.join("metadata.json")).unwrap(),
        metadata
    );
    assert_eq!(
        std::fs::read(input.join("transcript/claude_code")).unwrap(),
        transcript
    );
    assert_no_leaked_workspace(&repo);
    (repo, id, run_root)
}

#[cfg(feature = "storage-sqlite")]
fn scoped03_object_snapshot(repo: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(path: &Path, base: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                collect(&entry.path(), base, files);
            } else {
                files.push((
                    entry.path().strip_prefix(base).unwrap().to_owned(),
                    std::fs::read(entry.path()).unwrap(),
                ));
            }
        }
    }
    let base = repo.join(".libra/objects");
    let mut files = Vec::new();
    collect(&base, &base, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_03_completed_investigate_clean() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, id, root) = scoped03_completed_fixture(temp.path()).await;
    let store = store_for(&repo);
    store
        .create_run("keep-own", "keep", &["codex".into()], 4, 1, "sha")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let keep_bytes = std::fs::read(&keep).unwrap();
    let objects = scoped03_object_snapshot(&repo);
    let catalog = std::fs::read(repo.join(".libra/libra.db")).unwrap();
    let tracked = std::fs::read(repo.join("tracked.txt")).unwrap();
    let output = run_libra(
        &["--json", "investigate", "clean", "--run", &id],
        &repo,
        &[],
    );
    assert_cli_success(
        &output,
        "actual finished readonly scoped clean without chmod",
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"]["removed"], 1);
    assert!(!root.exists());
    assert_eq!(std::fs::read(&keep).unwrap(), keep_bytes);
    assert_eq!(scoped03_object_snapshot(&repo), objects);
    assert_eq!(
        std::fs::read(repo.join(".libra/libra.db")).unwrap(),
        catalog
    );
    assert_eq!(std::fs::read(repo.join("tracked.txt")).unwrap(), tracked);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_03_clean_all() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, _id, root) = scoped03_completed_fixture(temp.path()).await;
    let store = store_for(&repo);
    store
        .create_run("plain-finished", "done", &["codex".into()], 4, 1, "sha")
        .unwrap();
    assert!(store.mark_cancelled("plain-finished").unwrap());
    store
        .create_run("corrupt-finished", "done", &["codex".into()], 4, 1, "sha")
        .unwrap();
    assert!(store.mark_cancelled("corrupt-finished").unwrap());
    let corrupt = store.state_path("corrupt-finished").unwrap();
    std::fs::write(&corrupt, b"{ not json").unwrap();
    let unknown = store.runs_root().join("unknown-kind");
    std::fs::create_dir(&unknown).unwrap();
    std::fs::write(unknown.join("state.json"), br#"{"kind":"unknown"}"#).unwrap();
    std::fs::write(unknown.join("findings.md"), b"unknown survivor").unwrap();
    let other = libra::internal::ai::review::ReviewRunStore::new(store.sessions_root());
    other
        .create_run("foreign-unfinished", &["codex".into()], "sha", "scope")
        .unwrap();
    let foreign_id = "foreign-unfinished".to_owned();
    let foreign_root = other.run_dir(&foreign_id).unwrap();

    let foreign_state = std::fs::read(foreign_root.join("state.json")).unwrap();
    let foreign_findings = std::fs::read(foreign_root.join("findings.md")).unwrap();
    let foreign_input = foreign_root.join("checkpoint-input");
    let foreign_input_snapshot = foreign_input.exists().then(|| {
        (
            std::fs::read(foreign_input.join("metadata.json")).unwrap(),
            std::fs::metadata(&foreign_input)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
        )
    });
    let refused = run_libra(&["investigate", "clean", "--run", &foreign_id], &repo, &[]);
    assert_eq!(refused.status.code(), Some(128));
    assert_eq!(
        std::fs::read(foreign_root.join("state.json")).unwrap(),
        foreign_state
    );
    let objects = scoped03_object_snapshot(&repo);
    let output = run_libra(&["--json", "investigate", "clean", "--all"], &repo, &[]);
    assert_cli_success(&output, "actual clean all mixed kinds");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["data"]["removed"], 2,
        "only finished own scoped/plain runs"
    );
    assert!(!root.exists());
    assert!(!store.run_dir("plain-finished").unwrap().exists());
    assert_eq!(std::fs::read(&corrupt).unwrap(), b"{ not json");
    assert_eq!(
        std::fs::read(unknown.join("findings.md")).unwrap(),
        b"unknown survivor"
    );
    assert_eq!(
        std::fs::read(foreign_root.join("state.json")).unwrap(),
        foreign_state
    );
    assert_eq!(
        std::fs::read(foreign_root.join("findings.md")).unwrap(),
        foreign_findings
    );
    if let Some((bytes, mode)) = foreign_input_snapshot {
        assert_eq!(
            std::fs::read(foreign_input.join("metadata.json")).unwrap(),
            bytes
        );
        assert_eq!(
            std::fs::metadata(&foreign_input)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            mode
        );
    }
    assert_eq!(scoped03_object_snapshot(&repo), objects);
    // Exercise the public branch that skips an own unfinished run as well.
    store
        .create_run("keep-own", "keep", &["codex".into()], 4, 1, "sha")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let bytes = std::fs::read(&keep).unwrap();
    store
        .create_run("plain-finished", "done", &["codex".into()], 4, 1, "sha")
        .unwrap();
    assert!(store.mark_cancelled("plain-finished").unwrap());
    let output = run_libra(&["--json", "investigate", "clean", "--all"], &repo, &[]);
    assert_cli_success(&output, "clean all retains unfinished own run");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"]["removed"], 1);
    assert_eq!(report["data"]["skipped_running"], 1);
    assert_eq!(std::fs::read(&keep).unwrap(), bytes);
    assert_eq!(
        std::fs::read(foreign_root.join("state.json")).unwrap(),
        foreign_state
    );
}

/// Ordered finalization can leave state terminal while the matching manifest
/// still has no terminal marker. Exercise both actual --all caller branches.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_03_interrupted_finalize_clean_all() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, id, root) = scoped03_completed_fixture(temp.path()).await;
    let store = store_for(&repo);
    let mut manifest = store.load_manifest(&id).unwrap().unwrap();
    manifest.terminal_state = None;
    store.write_manifest(&manifest).unwrap();
    // No own running run: investigate uses its locked per-run sweep.
    let output = run_libra(&["--json", "investigate", "clean", "--all"], &repo, &[]);
    assert_cli_success(
        &output,
        "ordered terminal-state/unfinished-manifest bulk clean",
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"]["removed"], 1);
    assert_eq!(report["data"]["skipped_running"], 0);
    assert!(
        !root.exists(),
        "real 0555 scoped input was removed without manual chmod"
    );

    store
        .create_run("state-first", "interrupted", &["codex".into()], 4, 1, "sha")
        .unwrap();
    assert!(
        store
            .update_state("state-first", |state| {
                state.terminal_state = Some(InvestigateTerminalState::Cancelled);
            })
            .unwrap()
    );
    assert!(
        store
            .load_manifest("state-first")
            .unwrap()
            .unwrap()
            .terminal_state
            .is_none()
    );
    store
        .create_run("keep-own", "interrupted", &["codex".into()], 4, 1, "sha")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let bytes = std::fs::read(&keep).unwrap();
    // An own unfinished run is skipped by the same locked per-run sweep.
    let output = run_libra(&["--json", "investigate", "clean", "--all"], &repo, &[]);
    assert_cli_success(
        &output,
        "ordered terminal-state/unfinished-manifest filtered clean",
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"]["removed"], 1);
    assert_eq!(report["data"]["skipped_running"], 1);
    assert!(!store.run_dir("state-first").unwrap().exists());
    assert_eq!(std::fs::read(&keep).unwrap(), bytes);
}
