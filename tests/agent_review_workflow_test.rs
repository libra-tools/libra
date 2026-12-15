//! AG-22 read-only agent review workflow tests
//! (`docs/development/tracing/plan.md` Task A7; `agent.md` E8 +
//! 落地执行补充规格 §5 / test-matrix pins).
//!
//! **Layer:** L1 — deterministic. Reviewers are fake `/bin/sh` scripts
//! from `tests/fixtures/agent_workflows/` (see the provenance README
//! there), driven through the `ReviewerSource::Custom` /
//! `ReviewerCommand` test seam — no network, no credentials, no real
//! agent CLIs. CLI-surface scenarios (`list` pagination,
//! `cancel` idempotency) go through the real binary
//! (`CARGO_BIN_EXE_libra`) with an isolated `HOME`, matching the
//! `tests/command/mod.rs` helper shape.
//!
//! Pinned scenario names (agent.md test matrix, AG-22 / E8 row):
//! - `fake_reviewers_cover_success_error_cancel_and_slow_output`
//! - `review_sink_is_not_blocked_by_high_frequency_reviewer`
//! - `review_read_only_emits_findings_manifest_and_manual_attach`
//! - `review_fix_flag_is_unknown`
//! - `cancel_releases_reviewer_processes_and_locks`
//!
//! plus the plan.md:961 stress case (cancel during pending output) and
//! the 强制补强项 #5 keyset-pagination envelope through the real CLI.
//! The former review-fix bridge is gone: `--fix` is an unknown flag.
//!
//! No test changes the process working directory or process
//! environment, so none of them need `#[serial]`.

#![cfg(unix)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use libra::internal::ai::review::{
    REVIEW_SINK_BUFFER_BYTES, REVIEW_SINK_TRUNCATION_MARKER, ReviewCancelHandle, ReviewRunOutcome,
    ReviewRunRequest, ReviewRunStore, ReviewTerminalState, ReviewerCommand, ReviewerOutcome,
    ReviewerSource, UNTRUSTED_FINDINGS_CLOSE, UNTRUSTED_FINDINGS_OPEN_PREFIX, process_start_ticks,
    run_review,
};

/// The fake `sk-` credential `reviewer-success.sh` assembles at run time
/// (never a literal in the fixture); it must never survive redaction.
const FAKE_CREDENTIAL: &str = "sk-abcdefghijklmnopqrstuvwx123456";

// ---------------------------------------------------------------------------
// Helpers: real-CLI invocation (isolated HOME), repo + fixture staging
// ---------------------------------------------------------------------------

/// Run the Libra binary with an isolated HOME so host config never leaks
/// into tests (`tests/command/mod.rs::base_libra_command` shape).
fn libra_command(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Command {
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
    command
}

fn run_libra(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
    libra_command(args, cwd, extra_env)
        .output()
        .expect("failed to execute libra binary")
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
        &run_libra(&["config", "user.name", "Libra Review Test"], &repo, &[]),
        "config user.name",
    );
    assert_cli_success(
        &run_libra(
            &["config", "user.email", "review-test@example.com"],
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
fn store_for(repo: &Path) -> ReviewRunStore {
    ReviewRunStore::new(repo.join(".libra").join("sessions"))
}

/// Copy a fixture reviewer script into `dir` and (re-)apply `0o755` so a
/// checkout that dropped file modes cannot break the suite.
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

/// Directly constructed `ReviewerCommand` — the documented test seam.
/// The environment is deliberately EMPTY: fixtures must survive the
/// production `env_clear()` spawn contract. There is no cwd knob:
/// the engine unconditionally runs every reviewer inside the isolated
/// workspace (plan.md:947).
fn fake_reviewer(slug: &str, program: &Path, args: &[&str], timeout: Duration) -> ReviewerSource {
    ReviewerSource::Custom(ReviewerCommand {
        slug: slug.to_string(),
        program: program.to_path_buf(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        env: Vec::new(),
        timeout,
    })
}

/// Drive one run to a terminal state under a firm test deadline —
/// a hang is a test failure, never a stuck CI job.
async fn run_bounded(
    store: &ReviewRunStore,
    request: ReviewRunRequest,
    cancel: ReviewCancelHandle,
    deadline_secs: u64,
) -> ReviewRunOutcome {
    tokio::time::timeout(
        Duration::from_secs(deadline_secs),
        run_review(store, request, cancel),
    )
    .await
    .expect("review run must finish within the test deadline")
    .expect("review run reaches a terminal state")
}

/// Direct engine runs use the in-process store, so their object-index writes
/// outlive [`run_bounded`]. Keep the test process live under unrelated queue
/// trouble while making a subsequent child process or destructive assertion
/// observe the producer's completed state.
#[cfg(feature = "storage-sqlite")]
async fn drain_review_object_index_updates(context: &str) {
    const DRAIN_BUDGET: Duration = Duration::from_secs(60);
    assert!(
        libra::utils::client_storage::ClientStorage::wait_for_background_tasks_until(
            Instant::now() + DRAIN_BUDGET,
        )
        .await,
        "timed out waiting for review object-index updates before {context}"
    );
}

/// Every managed run directory may remain as an empty parent; no attempt
/// workspace is allowed to survive a terminal review run.
fn assert_no_leaked_workspace(repo: &Path) {
    let tasks_dir = repo.join(".libra/worktree/tasks");
    if !tasks_dir.exists() {
        return;
    }
    let leaked: Vec<_> = walkdir::WalkDir::new(&tasks_dir)
        .min_depth(2)
        .into_iter()
        .map(|entry| entry.expect("read task workspace tree"))
        .map(|entry| entry.path().to_path_buf())
        .collect();
    assert!(
        leaked.is_empty(),
        "review run leaked isolated workspace attempts: {leaked:?}"
    );
}

// ---------------------------------------------------------------------------
// Pinned scenario 1: success / error / cancel / slow output
// ---------------------------------------------------------------------------

/// One mixed run (success + error + slow reviewer) reaches `partial`
/// with per-reviewer outcomes and captured late output; a second run
/// with a long-sleeping reviewer is cancelled through the shared handle
/// and terminates promptly as `cancelled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fake_reviewers_cover_success_error_cancel_and_slow_output() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let success = stage_fixture(&fixtures, "reviewer-success.sh");
    let error = stage_fixture(&fixtures, "reviewer-error.sh");
    let slow = stage_fixture(&fixtures, "reviewer-slow.sh");

    // ---- Run A: success + error + slow(1s) → partial. ----
    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-workflow-a",
        vec![
            fake_reviewer("fake-success", &success, &[], Duration::from_secs(60)),
            fake_reviewer("fake-error", &error, &[], Duration::from_secs(60)),
            fake_reviewer("fake-slow", &slow, &["1"], Duration::from_secs(60)),
        ],
    );
    let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 120).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Partial);
    assert_eq!(outcome.reviewers.len(), 3);
    assert_eq!(outcome.reviewers[0].outcome, ReviewerOutcome::Ok);
    assert_eq!(outcome.reviewers[0].exit_code, Some(0));
    assert_eq!(outcome.reviewers[1].outcome, ReviewerOutcome::Failed);
    assert_eq!(outcome.reviewers[1].exit_code, Some(3));
    assert_eq!(
        outcome.reviewers[2].outcome,
        ReviewerOutcome::Ok,
        "slow reviewer output after its sleep must still count as success"
    );

    let findings = store
        .read_findings(&outcome.run_id)
        .expect("read findings")
        .expect("findings exist");
    assert!(findings.contains("looks-good"), "{findings}");
    assert!(
        findings.contains("slow-finding-after-sleep"),
        "late output must be captured: {findings}"
    );
    let stderr_log = store
        .reviewer_stderr_log_path(&outcome.run_id, "fake-error")
        .expect("stderr log path");
    let stderr_text = std::fs::read_to_string(stderr_log).expect("stderr log");
    assert!(
        stderr_text.contains("reviewer exploded"),
        "failed reviewer's stderr must persist: {stderr_text}"
    );
    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(state.terminal_state, Some(ReviewTerminalState::Partial));
    assert_no_leaked_workspace(&repo);

    // ---- Run B: long sleeper cancelled through the shared handle. ----
    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-workflow-b",
        vec![fake_reviewer(
            "fake-sleeper",
            &slow,
            &["30"],
            Duration::from_secs(120),
        )],
    );
    let cancel = ReviewCancelHandle::new();
    let started = Instant::now();
    let run = tokio::spawn({
        let store = store.clone();
        let cancel = cancel.clone();
        async move { run_review(&store, request, cancel).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("cancelled run must finish promptly")
        .expect("join run task")
        .expect("run reaches a terminal state");
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Cancelled);
    assert_eq!(outcome.reviewers[0].outcome, ReviewerOutcome::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "cancel must not wait out the 30s sleeper (took {:?})",
        started.elapsed()
    );
    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(state.terminal_state, Some(ReviewTerminalState::Cancelled));
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 2: sink is not blocked by a flooding reviewer
// ---------------------------------------------------------------------------

/// A reviewer flooding ~1 MiB of stdout never starves a quiet sibling:
/// the quiet reviewer's full output persists verbatim, the flood log is
/// truncated at the 64 KiB per-sink cap with the marker appended, and
/// the whole run completes well inside its deadline
/// (`agent.md` perf row: review sink).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_sink_is_not_blocked_by_high_frequency_reviewer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let flood = stage_fixture(&fixtures, "reviewer-flood.sh");
    let quiet = stage_fixture(&fixtures, "reviewer-quiet.sh");

    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-sink-flood",
        vec![
            fake_reviewer("fake-flood", &flood, &[], Duration::from_secs(120)),
            fake_reviewer("fake-quiet", &quiet, &[], Duration::from_secs(120)),
        ],
    );
    let started = Instant::now();
    let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 120).await;
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "flooded run must complete promptly (took {:?})",
        started.elapsed()
    );
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Success);
    assert!(
        outcome.reviewers[0].stdout_truncated,
        "the flooding reviewer must be truncated"
    );
    assert!(
        !outcome.reviewers[1].stdout_truncated,
        "the quiet reviewer must not be truncated"
    );

    // Quiet reviewer: FULL output persisted, in order.
    let quiet_log = store
        .reviewer_stdout_log_path(&outcome.run_id, "fake-quiet")
        .expect("quiet log path");
    let quiet_text = std::fs::read_to_string(quiet_log).expect("quiet log");
    assert!(
        quiet_text.contains("quiet-finding-alpha\nquiet-finding-beta\n"),
        "the flooder must not starve or corrupt the quiet reviewer's output: {quiet_text}"
    );

    // Flood reviewer: capped at 64 KiB (+ marker slack) with the marker.
    let flood_log = store
        .reviewer_stdout_log_path(&outcome.run_id, "fake-flood")
        .expect("flood log path");
    let flood_text = std::fs::read_to_string(flood_log).expect("flood log");
    assert!(
        flood_text.contains(REVIEW_SINK_TRUNCATION_MARKER),
        "truncated flood log must carry the truncation marker"
    );
    assert!(
        flood_text.len() <= REVIEW_SINK_BUFFER_BYTES + 256,
        "flood log must stay within the per-sink cap plus marker slack (got {} bytes)",
        flood_text.len()
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 3: E8 findings/manifest/manual_attach wire
// ---------------------------------------------------------------------------

/// A read-only run persists the schema-2 E8-libra run wire:
/// `manifest.json` with the E8 keys plus its workspace descriptor and the empty
/// `manual_attach` placeholder, `findings.md` with spotlighting
/// delimiters around redacted reviewer text, and both
/// `reviewers/<slug>.{stdout,stderr}.redacted.log` files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_read_only_emits_findings_manifest_and_manual_attach() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let success = stage_fixture(&fixtures, "reviewer-success.sh");

    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-e8-wire",
        vec![fake_reviewer(
            "fake-success",
            &success,
            &[],
            Duration::from_secs(60),
        )],
    );
    let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 120).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Success);

    // ---- manifest.json: the E8 keys plus managed workspace ownership (agent.md:876/:1321). ----
    let manifest_path = store.manifest_path(&outcome.run_id).expect("manifest path");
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
        "schema-2 manifest must carry the E8 keys and managed workspace descriptor"
    );
    assert_eq!(manifest["schema_version"], 2);
    assert_eq!(manifest["run_id"], outcome.run_id.as_str());
    assert_eq!(manifest["kind"], "review");
    assert_eq!(manifest["agents"], serde_json::json!(["fake-success"]));
    assert_eq!(manifest["starting_sha"], "sha-e8-wire");
    assert_eq!(manifest["target_scope"], "HEAD~1..HEAD");
    assert_eq!(manifest["terminal_state"], "success");
    // A0-06: findings.md is objectized at finalize; findings_oid is a real
    // git object id (verified against the content hash after findings.md is
    // read below).
    let findings_oid = manifest["findings_oid"]
        .as_str()
        .expect("A0-06 populates findings_oid with a real object id");
    assert!(
        findings_oid.len() == 40 || findings_oid.len() == 64,
        "findings_oid must be a git object id: {findings_oid}"
    );
    // No `review attach` was invoked, so manual_attach stays empty (populated
    // only by the attach command surface — see review_artifacts_objectized).
    assert_eq!(manifest["manual_attach"], serde_json::json!([]));
    assert!(
        manifest["redaction_report"]["matches"]
            .as_u64()
            .expect("matches is a number")
            >= 1,
        "the fake credential must have hit at least one redaction rule: {manifest}"
    );

    // ---- findings.md: spotlighting delimiters + redacted text. ----
    let findings = store
        .read_findings(&outcome.run_id)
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
    assert!(
        findings.contains(&format!(
            "{UNTRUSTED_FINDINGS_OPEN_PREFIX} slug=\"fake-success\">>>"
        )),
        "findings must open a spotlighting block per reviewer: {findings}"
    );
    assert!(
        findings.contains(UNTRUSTED_FINDINGS_CLOSE),
        "findings must close the spotlighting block: {findings}"
    );
    assert!(findings.contains("looks-good"), "{findings}");
    assert!(
        !findings.contains(FAKE_CREDENTIAL),
        "the fake credential must never survive redaction into findings.md"
    );

    // ---- reviewers/<slug>.{stdout,stderr}.redacted.log exist. ----
    let stdout_log = store
        .reviewer_stdout_log_path(&outcome.run_id, "fake-success")
        .expect("stdout log path");
    let stderr_log = store
        .reviewer_stderr_log_path(&outcome.run_id, "fake-success")
        .expect("stderr log path");
    assert!(stdout_log.is_file(), "stdout redacted log must exist");
    assert!(stderr_log.is_file(), "stderr redacted log must exist");
    let stdout_text = std::fs::read_to_string(stdout_log).expect("stdout log");
    assert!(stdout_text.contains("looks-good"), "{stdout_text}");
    assert!(
        !stdout_text.contains(FAKE_CREDENTIAL),
        "the fake credential must never survive redaction into the log"
    );
    assert!(
        !stdout_text.contains('\u{1b}'),
        "persisted logs must be control-scrubbed (no raw ESC): {stdout_text:?}"
    );
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// Pinned scenario 4: `--fix` is no longer a command surface
// ---------------------------------------------------------------------------

/// `review --fix` used to be a mutating Code-runtime bridge. After RC-10
/// the flag is gone: clap must reject it as unknown, never as a
/// successful or LBR-AGENT-010 bridge path.
#[test]
fn review_fix_flag_is_unknown() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(temp.path());

    let output = run_libra(&["review", "--fix"], &repo, &[]);
    assert_ne!(
        output.status.code(),
        Some(0),
        "review --fix must not succeed: stderr={}",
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
    assert!(
        stderr.contains("--fix")
            || stderr.contains("unexpected")
            || stderr.contains("unrecognized"),
        "stderr should reject the unknown flag: {stderr}"
    );
}

/// writes) terminates a live run: the reviewer process is no longer
/// alive afterwards (`kill -0` fails), the isolated workspace is
/// released, the run is stamped `cancelled`, and a second cancel — both
/// store-level and through the real CLI — is idempotent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_releases_reviewer_processes_and_locks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let pidfile_script = stage_fixture(&fixtures, "reviewer-pidfile.sh");
    let pidfile = temp.path().join("reviewer.pid");
    let pidfile_arg = pidfile.display().to_string();

    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-cancel-pid",
        vec![fake_reviewer(
            "fake-pidfile",
            &pidfile_script,
            &[pidfile_arg.as_str()],
            Duration::from_secs(120),
        )],
    );
    let run = tokio::spawn({
        let store = store.clone();
        async move { run_review(&store, request, ReviewCancelHandle::new()).await }
    });

    // Wait until the reviewer recorded its PID and the run dir exists.
    let deadline = Instant::now() + Duration::from_secs(30);
    let (run_id, pid) = loop {
        assert!(
            Instant::now() < deadline,
            "reviewer never started (pidfile missing or run not listed)"
        );
        if pidfile.is_file()
            && let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            let runs = store.list_runs().expect("list runs");
            if let Some(run) = runs.first() {
                break (run.run_id.clone(), pid);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        // SAFETY: signal 0 only probes liveness of a PID we spawned.
        unsafe { libc::kill(pid, 0) },
        0,
        "reviewer must be alive before cancel"
    );

    // Cross-process cancel: drop the marker the runner polls.
    assert!(
        store.mark_cancel_requested(&run_id).expect("mark cancel"),
        "the run directory must accept the cancel marker"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(30), run)
        .await
        .expect("cancelled run must finish promptly")
        .expect("join run task")
        .expect("run reaches a terminal state");
    assert_eq!(outcome.run_id, run_id);
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Cancelled);
    assert_eq!(outcome.reviewers[0].outcome, ReviewerOutcome::Cancelled);

    // The reviewer process (the exec'd sleep) must be gone.
    let dead_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        // SAFETY: signal 0 only probes liveness of a PID we spawned.
        if unsafe { libc::kill(pid, 0) } == -1 {
            break;
        }
        assert!(
            Instant::now() < dead_deadline,
            "reviewer PID {pid} still alive after cancel"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Workspace lease released; terminal state persisted.
    assert_no_leaked_workspace(&repo);
    let state = store
        .load_state(&run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(state.terminal_state, Some(ReviewTerminalState::Cancelled));

    // Second cancel is idempotent: store-level…
    assert!(
        !store.mark_cancelled(&run_id).expect("second cancel"),
        "a terminal run must not transition again"
    );
    // …and through the real CLI.
    let output = run_libra(&["review", "cancel", &run_id], &repo, &[]);
    assert_cli_success(&output, "second `review cancel` must succeed");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("already terminal"),
        "second cancel must report the terminal state: {stdout}"
    );

    // ---- Orphaned-run path: the runner is gone (simulated: a seeded
    // non-terminal run with a live decoy process group and a recorded
    // fake workspace, and no process polling the marker). `review
    // cancel` must NOT merely stamp the state: it must kill the
    // recorded pgid (only under verified start-time provenance — pid
    // reuse must never murder an unrelated process), remove the
    // recorded workspace, and report exactly what it did. ----
    let orphan_uuid = uuid::Uuid::now_v7();
    let orphan_id = orphan_uuid.to_string();
    store
        .create_run(&orphan_id, &["decoy".to_string()], "sha-orphan", "scope")
        .expect("create orphan run");
    // Live decoy sleeper in its own process group — stands in for a
    // reviewer left behind by a crashed runner.
    let mut decoy_cmd = Command::new("/bin/sleep");
    decoy_cmd.arg("300");
    std::os::unix::process::CommandExt::process_group(&mut decoy_cmd, 0);
    let mut decoy = decoy_cmd.spawn().expect("spawn decoy sleeper");
    let decoy_pid = decoy.id();
    // Process provenance, exactly as the runner records it at spawn
    // (`/proc/<pid>/stat` field 22; `None` on non-Linux platforms).
    let decoy_ticks = process_start_ticks(decoy_pid);
    let descriptor = libra::internal::ai::workspace_isolation::create_task_workspace(
        &repo.join(".libra"),
        &store.run_dir(&orphan_id).unwrap(),
        orphan_uuid,
        libra::internal::ai::workspace_isolation::TaskWorkspaceKind::Workspace,
    )
    .expect("owned orphan workspace");
    let orphan_workspace = descriptor.canonical_path.clone();
    let orphan_cleanup_root = orphan_workspace.parent().unwrap().to_path_buf();
    store.record_workspace(&orphan_id, &descriptor).unwrap();
    store
        .update_state(&orphan_id, |state| {
            state.agents[0].pid = Some(decoy_pid);
            state.agents[0].pgid = Some(decoy_pid);
            state.agents[0].proc_start_ticks = decoy_ticks;
            state.workspace_root = Some(orphan_workspace.display().to_string());
        })
        .expect("seed orphan state");

    let output = run_libra(&["review", "cancel", &orphan_id, "--json"], &repo, &[]);
    assert_cli_success(&output, "orphaned `review cancel` must succeed");
    let payload: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cancel --json emits JSON");
    assert_eq!(payload["data"]["cancelled"], true);
    assert_eq!(payload["data"]["mode"], "orphaned");
    let released = &payload["data"]["released"];
    assert_eq!(released["had_recorded_processes"], true);
    if decoy_ticks.is_some() {
        // Provenance verifiable (Linux): the live decoy is provably the
        // recorded reviewer incarnation → killed.
        assert_eq!(
            released["killed_pgids"],
            serde_json::json!([decoy_pid]),
            "the provenance-verified decoy pgid must be killed: {payload}"
        );

        // The decoy is our direct child: reap it (bounded) and confirm
        // it was killed — a zombie would still answer kill(pid, 0), so
        // the reaped exit status is the honest liveness proof.
        let reap_deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = decoy.try_wait().expect("try_wait decoy") {
                break status;
            }
            assert!(
                Instant::now() < reap_deadline,
                "decoy sleeper (pid {decoy_pid}) was not killed by the orphaned cancel"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(!status.success(), "the decoy must have been SIGKILLed");
    } else {
        // No /proc provenance on this platform: the engine must refuse
        // the kill and report the pgid as unverifiable.
        assert_eq!(
            released["stale_unsafe_pgids"],
            serde_json::json!([decoy_pid]),
            "an unverifiable live pgid must be reported, never killed: {payload}"
        );
        assert!(
            decoy.try_wait().expect("try_wait decoy").is_none(),
            "the unverifiable decoy must still be alive"
        );
        decoy.kill().expect("kill decoy ourselves");
        decoy.wait().expect("reap decoy");
    }
    assert_eq!(released["workspace_action"], "removed");
    assert!(
        !orphan_cleanup_root.exists(),
        "the recorded orphan workspace must be removed"
    );
    let state = store
        .load_state(&orphan_id)
        .expect("load orphan state")
        .expect("orphan state exists");
    assert_eq!(state.terminal_state, Some(ReviewTerminalState::Cancelled));
}

// ---------------------------------------------------------------------------
// Stress: cancel during pending output (plan.md:961)
// ---------------------------------------------------------------------------

/// Cancelling while reviewers are mid-flood (megabytes of pending
/// output) neither deadlocks nor drags: the run terminates `cancelled`
/// within a firm bound and the terminal state is persisted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_pending_output_is_bounded_and_deadlock_free() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let fixtures = temp.path().join("fixtures");
    let flood = stage_fixture(&fixtures, "reviewer-flood.sh");

    // Two concurrent floods of ~130 MiB each (2M lines) — several
    // seconds of sustained output, so a cancel at ~500ms lands squarely
    // mid-flood with both pipes full.
    let request = ReviewRunRequest::new(
        &repo,
        "review the changes",
        "HEAD~1..HEAD",
        "sha-cancel-flood",
        vec![
            fake_reviewer(
                "fake-flood-a",
                &flood,
                &["2000000"],
                Duration::from_secs(120),
            ),
            fake_reviewer(
                "fake-flood-b",
                &flood,
                &["2000000"],
                Duration::from_secs(120),
            ),
        ],
    );
    let cancel = ReviewCancelHandle::new();
    let started = Instant::now();
    let run = tokio::spawn({
        let store = store.clone();
        let cancel = cancel.clone();
        async move { run_review(&store, request, cancel).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("cancel during pending output must not deadlock")
        .expect("join run task")
        .expect("run reaches a terminal state");
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(45),
        "cancel with pending output must stay bounded (took {:?})",
        started.elapsed()
    );
    let state = store
        .load_state(&outcome.run_id)
        .expect("load state")
        .expect("state exists");
    assert_eq!(state.terminal_state, Some(ReviewTerminalState::Cancelled));
    assert_no_leaked_workspace(&repo);
}

// ---------------------------------------------------------------------------
// CLI pagination: unified keyset page envelope (agent.md 强制补强项 #5)
// ---------------------------------------------------------------------------

fn list_page(repo: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["review", "list", "--json"];
    args.extend_from_slice(extra);
    let output = run_libra(&args, repo, &[]);
    assert_cli_success(&output, "review list --json");
    serde_json::from_slice(&output.stdout).expect("review list stdout is JSON")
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

/// `review list --json --limit --cursor` through the real CLI: the
/// unified `{schema_version, items, next_cursor, has_more}` envelope,
/// a full no-duplicate/no-loss cursor walk over more runs than one page
/// (including a same-timestamp `run_id DESC` tiebreak), and a malformed
/// cursor failing closed as one usage error.
#[test]
fn review_list_cli_paginates_with_keyset_cursor_envelope() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_repo(temp.path());
    let store = store_for(&repo);

    // Seed N=7 > limit=3 runs with controlled created_at values
    // (fixed-width RFC 3339 micros — the keyset contract). run-5/run-6
    // share a timestamp to exercise the run_id DESC tiebreak.
    for (run_id, created_at) in [
        ("run-1", "2026-07-01T00:00:00.000000Z"),
        ("run-2", "2026-07-02T00:00:00.000000Z"),
        ("run-3", "2026-07-03T00:00:00.000000Z"),
        ("run-4", "2026-07-04T00:00:00.000000Z"),
        ("run-5", "2026-07-05T00:00:00.000000Z"),
        ("run-6", "2026-07-05T00:00:00.000000Z"),
        ("run-7", "2026-07-06T00:00:00.000000Z"),
    ] {
        let mut state = store
            .create_run(run_id, &["fake-success".to_string()], "sha-seed", "seed")
            .expect("seed run");
        state.created_at = created_at.to_string();
        state.updated_at = created_at.to_string();
        state.terminal_state = Some(ReviewTerminalState::Success);
        store.write_state(&state).expect("write seeded state");
    }
    let expected_order = [
        "run-7", "run-6", "run-5", "run-4", "run-3", "run-2", "run-1",
    ];

    // ---- Page 1: envelope shape + newest-first order. ----
    let page1 = list_page(&repo, &["--limit", "3"]);
    assert_eq!(page1["ok"], true);
    assert_eq!(page1["command"], "review_list");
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
        &["review", "list", "--cursor", "not-a-cursor!!"],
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
// A0-04: run-level admission / queue enforcement
// ---------------------------------------------------------------------------

/// Seed the shared run-admission directory with `slots` occupied-slot tickets
/// and `queued` waiting tickets, each owned by this (live) test process so the
/// spawned CLI's stale-reclaim keeps them.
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

/// A0-04: with the run-level concurrency budget saturated (2 active) AND the
/// wait queue at its cap (10), a fresh `libra review` run is refused
/// fail-closed with the stable `LBR-AGENT-014` code (exit 128) — never
/// silently overrunning the budget — on both the human and JSON surfaces.
#[test]
fn run_level_concurrency_rejects_when_queue_full() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    // 2 active (default max_concurrent_runs) + 10 queued (cap) → full.
    seed_admission(&repo, 2, 10);

    // Human surface.
    let output = run_libra(&["review", "--agent", "codex"], &repo, &[]);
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
    assert!(
        stderr.contains("concurrent"),
        "the refusal must explain the concurrency limit: {stderr}"
    );

    // Structured JSON error surface.
    let output = run_libra(
        &["review", "--agent", "codex"],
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

/// `libra review attach <run_id> <file>` redacts the external file, writes it
/// to the object store, and records a `manual_attach` manifest entry
/// (`{oid, name, provenance:"manual", size, attached_at}`).
#[test]
fn review_artifacts_objectized() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    let run = store
        .create_run(
            "attach-run",
            &["codex".to_string()],
            "sha-attach",
            "HEAD~1..HEAD",
        )
        .expect("create run");

    // An external file carrying a secret that must be redacted on attach.
    let attach_file = temp.path().join("external-finding.md");
    std::fs::write(
        &attach_file,
        format!("external finding body\ncredential {FAKE_CREDENTIAL}\n"),
    )
    .expect("write attach file");

    let out = run_libra(
        &[
            "review",
            "attach",
            &run.run_id,
            attach_file.to_str().unwrap(),
        ],
        &repo,
        &[],
    );
    assert!(
        out.status.success(),
        "review attach must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let manifest = store
        .load_manifest(&run.run_id)
        .expect("load manifest")
        .expect("manifest exists");
    assert_eq!(manifest.manual_attach.len(), 1, "one attachment recorded");
    let entry = &manifest.manual_attach[0];
    assert_eq!(entry["provenance"], "manual");
    assert_eq!(entry["name"], "external-finding.md");
    let oid = entry["oid"].as_str().expect("attachment oid");
    assert!(oid.len() == 40 || oid.len() == 64, "oid: {oid}");

    // The attachment object is readable, preserves content, and is redacted.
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
        text.contains("external finding body"),
        "attachment content preserved: {text}"
    );
    assert!(
        !text.contains(FAKE_CREDENTIAL),
        "the credential must be redacted out of the attachment object: {text}"
    );

    // A second attach appends AND redacts/scrubs an untrusted basename: a
    // filename can itself carry a secret, a newline, a tab, or ANSI.
    let leaky_name = format!("leak-{FAKE_CREDENTIAL}-\u{1b}\n\tx.md");
    let leaky_file = temp.path().join(&leaky_name);
    std::fs::write(&leaky_file, "second attachment body\n").expect("write leaky-name file");
    let out = run_libra(
        &[
            "review",
            "attach",
            &run.run_id,
            leaky_file.to_str().unwrap(),
        ],
        &repo,
        &[],
    );
    assert!(
        out.status.success(),
        "second attach: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = store.load_manifest(&run.run_id).unwrap().unwrap();
    assert_eq!(manifest.manual_attach.len(), 2, "second attach appends");
    let name2 = manifest.manual_attach[1]["name"]
        .as_str()
        .expect("attachment name");
    assert!(
        !name2.contains(FAKE_CREDENTIAL),
        "the basename must be redacted before persist: {name2}"
    );
    assert!(
        !name2.chars().any(|c| c.is_control()),
        "the basename must have every control char (incl \\n/\\t/ESC) stripped: {name2:?}"
    );

    // A failed read of a hostile path must not leak the secret/path either.
    let missing = temp.path().join(format!("missing-{FAKE_CREDENTIAL}.md"));
    let out = run_libra(
        &["review", "attach", &run.run_id, missing.to_str().unwrap()],
        &repo,
        &[],
    );
    assert!(!out.status.success(), "attaching a missing file must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains(FAKE_CREDENTIAL),
        "the read-error must not leak the secret from the path: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// A0-09: findings retention GC removes an expired terminal run
// ---------------------------------------------------------------------------

/// A real finalized review run's manifest carries the retention fields
/// (`terminal_state`, `updated_at`, `findings_oid`); once backdated past the
/// `agent.retention.findings_days` window, `libra agent clean --gc` removes the
/// whole run directory and, since PD-04, reclaims the objectized findings blob
/// with it — unless a surviving run still names that oid or a ref reaches it
/// (content addressing lets a findings blob collide with one history needs).
#[test]
fn findings_retention_manifest() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let store = store_for(&repo);
    store
        .create_run("gc-run", &["codex".to_string()], "sha", "HEAD~1..HEAD")
        .expect("create run");
    store
        .write_findings("gc-run", "review finding body\n")
        .expect("write findings");
    store
        .finalize_run(
            "gc-run",
            ReviewTerminalState::Success,
            &[],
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
    assert_eq!(manifest["terminal_state"], "success");
    let findings_oid = manifest["findings_oid"]
        .as_str()
        .expect("A0-06 findings_oid")
        .to_string();
    let blob = repo
        .join(".libra/objects")
        .join(&findings_oid[..2])
        .join(&findings_oid[2..]);
    assert!(blob.exists(), "findings blob objectized");

    // Backdate updated_at past the retention window, then GC via the binary.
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
// PD-02: checkpoint-scoped review (`--checkpoint <id>`)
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

/// Fabricate a real legacy-v1 checkpoint — blobs, the v1 tree chain, and
/// the `agent_session` / `agent_checkpoint` catalog rows — exactly the
/// shape the pre-AG-20 writer produced. Returns
/// `(metadata_oid, transcript_oid)`.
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
         VALUES ('sess-pd02', 'claude_code', 'sess-pd02-provider', 'stopped', '/tmp/repo', 1, 1)",
        [],
    ))
    .await
    .expect("seed agent_session");
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, \
         tree_oid, metadata_blob_oid, traces_commit, created_at) \
         VALUES (?, 'sess-pd02', 'committed', NULL, ?, ?, \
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

/// PD-02 acceptance: a checkpoint-scoped review consumes ONLY the named
/// checkpoint. End-to-end via the CLI: the run's workspace is the
/// materialized checkpoint content in a managed task attempt, the
/// manifest records `checkpoint:<id>`, no worktree snapshot is
/// materialized at all, and the engine's reviewers see exactly the
/// checkpoint files. A missing checkpoint fails closed with NO run
/// residue, and `agent doctor` reports zero findings afterwards.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn review_checkpoint_scoped() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let (_metadata_oid, transcript_oid) =
        seed_v1_checkpoint(&repo, checkpoint_id, metadata, transcript).await;
    let linked = repo.join(".libra/worktree/linked/checkpoint-review");
    let added = run_libra(
        &["worktree", "add", "checkpoint-review", "--detach"],
        &repo,
        &[],
    );
    assert_cli_success(
        &added,
        "linked worktree for common-storage checkpoint review",
    );

    // ---- CLI end-to-end (codex is absent on PATH, so the run terminates
    // as error, but scope resolution + materialization are real). ----
    let out = run_libra(
        &[
            "--json",
            "review",
            "--agent",
            "codex",
            "--checkpoint",
            checkpoint_id,
        ],
        &linked,
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let envelope: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("review envelope is JSON ({e}): {stdout}"));
    assert_eq!(
        envelope["data"]["target_scope"],
        format!("checkpoint:{checkpoint_id}"),
        "{envelope}"
    );
    let run_id = envelope["data"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    let run_dir = repo.join(".libra/sessions/agent-runs").join(&run_id);
    assert!(
        !run_dir.join("checkpoint-input").exists(),
        "metadata and workspace roots stay separate"
    );
    // The scoped run must not have materialized a worktree snapshot.
    assert_no_leaked_workspace(&repo);
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.join("state.json")).expect("state.json"))
            .expect("state json");
    let ws = state["workspace_root"].as_str().expect("workspace_root");
    assert!(
        ws.ends_with("checkpoint-input"),
        "the run's workspace IS the checkpoint input: {ws}"
    );
    assert_eq!(state["schema_version"], 2);
    assert_eq!(state["workspace_descriptor"]["run_id"], run_id);
    assert!(
        Path::new(ws).starts_with(
            std::fs::canonicalize(&repo)
                .expect("physical repository root")
                .join(".libra/worktree/tasks")
        ),
        "{ws}"
    );
    assert!(
        !Path::new(ws).exists(),
        "terminal checkpoint workspace must be released"
    );
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(run_dir.join("manifest.json")).expect("manifest.json"),
    )
    .expect("manifest json");
    assert_eq!(
        manifest["target_scope"],
        format!("checkpoint:{checkpoint_id}"),
        "{manifest}"
    );

    // ---- Engine-level consumption proof: a fake reviewer lists its
    // workspace; the findings show exactly the checkpoint files and
    // never the repo's tracked content. ----
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};
    let store = store_for(&repo);
    let mut request = ReviewRunRequest::new(
        linked,
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![fake_reviewer(
            "lister",
            Path::new("/bin/sh"),
            &[
                "-c",
                "ls {workspace} {workspace}/transcript; cat {workspace}/metadata.json {workspace}/transcript/claude_code",
            ],
            Duration::from_secs(30),
        )],
    );
    request.checkpoint_input = Some(CheckpointInputSpec {
        checkpoint_id: checkpoint_id.to_string(),
        files: vec![
            CheckpointInputFile {
                rel_path: "metadata.json".to_string(),
                oid: _metadata_oid.clone(),
            },
            CheckpointInputFile {
                rel_path: "transcript/claude_code".to_string(),
                oid: transcript_oid.clone(),
            },
        ],
    });
    let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 60).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Success);
    drain_review_object_index_updates("the separate agent doctor process").await;
    let findings =
        std::fs::read_to_string(outcome.run_dir.join("findings.md")).expect("scoped findings");
    assert!(findings.contains("captured turn"), "{findings}");
    assert!(findings.contains("agent_kind"), "{findings}");
    assert!(findings.contains("metadata.json"), "{findings}");
    assert!(findings.contains("claude_code"), "{findings}");
    assert!(
        !findings.contains("tracked.txt"),
        "no repo content leaks into a scoped workspace: {findings}"
    );

    // ---- Doctor: the scoped runs introduce no orphan/warning class. ----
    let doctor = run_libra(&["--json", "agent", "doctor"], &repo, &[]);
    assert_cli_success(&doctor, "agent doctor after scoped runs");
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

    // ---- Missing checkpoint: fail-closed with no run residue. ----
    let runs_before: usize = std::fs::read_dir(repo.join(".libra/sessions/agent-runs"))
        .map(|d| d.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    let missing = run_libra(
        &[
            "review",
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
    let runs_after: usize = std::fs::read_dir(repo.join(".libra/sessions/agent-runs"))
        .map(|d| d.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    assert_eq!(
        runs_before, runs_after,
        "no run residue for a missing checkpoint"
    );
}

/// Wrapped ordinary input materializes, and a parent-escaping spec is refused
/// before any byte is written outside the run.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_02_review_revalidation() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let (metadata_oid, transcript_oid) =
        seed_v1_checkpoint(&repo, checkpoint_id, metadata, transcript).await;
    let outside = repo.join("outside.txt");
    std::fs::write(&outside, b"UNTOUCHED").unwrap();
    let store = store_for(&repo);
    let mut hostile = ReviewRunRequest::new(
        repo.clone(),
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![fake_reviewer(
            "lister",
            Path::new("/bin/sh"),
            &["-c", "echo should-not-run"],
            Duration::from_secs(30),
        )],
    );
    hostile.checkpoint_input = Some(CheckpointInputSpec {
        checkpoint_id: checkpoint_id.to_string(),
        files: vec![CheckpointInputFile {
            rel_path: "../outside.txt".to_string(),
            oid: metadata_oid.clone(),
        }],
    });
    let refused = run_bounded(&store, hostile, ReviewCancelHandle::new(), 60).await;
    assert_eq!(refused.terminal_state, ReviewTerminalState::Error);
    drain_review_object_index_updates("the follow-up scoped review").await;
    assert_eq!(std::fs::read(&outside).unwrap(), b"UNTOUCHED");

    let mut request = ReviewRunRequest::new(
        repo.clone(),
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![fake_reviewer(
            "lister",
            Path::new("/bin/sh"),
            &["-c", "ls {workspace}"],
            Duration::from_secs(30),
        )],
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
    let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 60).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Success);
    drain_review_object_index_updates("removing the checkpoint catalog").await;
    let state = store.load_state(&outcome.run_id).unwrap().unwrap();
    let descriptor = state
        .workspace_descriptor
        .as_ref()
        .expect("managed checkpoint descriptor");
    assert!(
        !descriptor.canonical_path.exists(),
        "finished input is cleaned before finalization"
    );
    assert_no_leaked_workspace(&repo);
    assert_eq!(std::fs::read(&outside).unwrap(), b"UNTOUCHED");

    std::fs::remove_file(repo.join(".libra").join("libra.db")).expect("remove catalog");
    let mut missing_catalog = ReviewRunRequest::new(
        repo.clone(),
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![fake_reviewer(
            "lister",
            Path::new("/bin/sh"),
            &["-c", "echo should-not-run"],
            Duration::from_secs(30),
        )],
    );
    missing_catalog.checkpoint_input = Some(CheckpointInputSpec {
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
    let refused_catalog = run_bounded(&store, missing_catalog, ReviewCancelHandle::new(), 60).await;
    assert_eq!(refused_catalog.terminal_state, ReviewTerminalState::Error);
    drain_review_object_index_updates("tearing down the missing-catalog fixture").await;
    let infra = refused_catalog
        .infra_error
        .expect("catalog transport stays an infrastructure error");
    assert!(infra.contains("catalog"), "{infra}");
    assert!(!refused_catalog.run_dir.join("checkpoint-input").exists());
    assert_no_leaked_workspace(&repo);
}

/// A zero setup budget and a cancel raised before scoped materialization both
/// stop before the ordinary payload exists. The zero budget stays an
/// infrastructure error; cancel stays cancelled. Neither launches the reviewer.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_02_review_revalidation_setup_stop() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = init_committed_repo(temp.path());
    let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    let (metadata_oid, transcript_oid) =
        seed_v1_checkpoint(&repo, checkpoint_id, metadata, transcript).await;
    let spec = CheckpointInputSpec {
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
    };
    let store = store_for(&repo);
    let reviewer = fake_reviewer(
        "lister",
        Path::new("/bin/sh"),
        &["-c", "echo RAN"],
        Duration::from_secs(30),
    );

    let mut expired = ReviewRunRequest::new(
        repo.clone(),
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![reviewer.clone()],
    );
    expired.checkpoint_input = Some(spec.clone());
    expired.reviewer_timeout = Duration::ZERO;
    let outcome = run_bounded(&store, expired, ReviewCancelHandle::new(), 60).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Error);
    let infra = outcome
        .infra_error
        .expect("setup deadline is an infra error");
    assert!(infra.contains("deadline"), "{infra}");
    assert!(!outcome.run_dir.join("checkpoint-input").exists());
    let findings = std::fs::read_to_string(outcome.run_dir.join("findings.md")).unwrap();
    assert!(!findings.contains("RAN"), "{findings}");

    let mut request = ReviewRunRequest::new(
        repo.clone(),
        "list the workspace",
        format!("checkpoint:{checkpoint_id}"),
        "0000000000000000000000000000000000000000",
        vec![reviewer],
    );
    request.checkpoint_input = Some(spec);
    let cancel = ReviewCancelHandle::new();
    cancel.cancel();
    let outcome = run_bounded(&store, request, cancel, 60).await;
    assert_eq!(outcome.terminal_state, ReviewTerminalState::Cancelled);
    assert!(outcome.infra_error.is_none());
    assert!(!outcome.run_dir.join("checkpoint-input").exists());
    let findings = std::fs::read_to_string(outcome.run_dir.join("findings.md")).unwrap();
    assert!(!findings.contains("RAN"), "{findings}");
    assert_no_leaked_workspace(&repo);
}

/// A synthetic firstpass releases its input; a retained owned 0555 attempt
/// then exercises recovery when terminal cleanup was interrupted.
#[cfg(feature = "storage-sqlite")]
async fn scoped03_completed_fixture(root: &Path) -> (PathBuf, String, PathBuf) {
    let repo = init_committed_repo(root);
    let id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
    let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
    let transcript = b"{\"role\":\"user\",\"text\":\"captured turn\"}\n";
    seed_v1_checkpoint(&repo, id, metadata, transcript).await;
    let script = stage_fixture(&root.join("fixtures"), "reviewer-success.sh");
    let bin = root.join("only-synthetic-bin");
    std::fs::create_dir(&bin).unwrap();
    let codex = bin.join("codex");
    std::fs::copy(&script, &codex).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display());
    let output = run_libra(
        &["--json", "review", "--agent", "codex", "--checkpoint", id],
        &repo,
        &[("PATH", &path)],
    );
    assert_cli_success(&output, "actual synthetic scoped firstpass");
    let output: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["data"]["terminal_state"], "success");
    let id = output["data"]["run_id"].as_str().unwrap().to_owned();
    let run_root = repo.join(".libra/sessions/agent-runs").join(&id);
    assert_no_leaked_workspace(&repo);
    // Simulate terminal cleanup interrupted after finalization: a durable
    // owned read-only attempt remains, and `clean` must release it first.
    let store = store_for(&repo);
    let descriptor = libra::internal::ai::workspace_isolation::create_task_workspace(
        &repo.join(".libra"),
        &run_root,
        uuid::Uuid::parse_str(&id).unwrap(),
        libra::internal::ai::workspace_isolation::TaskWorkspaceKind::CheckpointInput,
    )
    .unwrap();
    let input = &descriptor.canonical_path;
    std::fs::create_dir(input.join("transcript")).unwrap();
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
    store.record_workspace(&id, &descriptor).unwrap();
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
async fn fix_rg_scoped_03_completed_review_clean() {
    let temp = tempfile::tempdir().unwrap();
    let (repo, id, root) = scoped03_completed_fixture(temp.path()).await;
    let store = store_for(&repo);
    store
        .create_run("keep-own", &["codex".into()], "sha", "scope")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let keep_bytes = std::fs::read(&keep).unwrap();
    let objects = scoped03_object_snapshot(&repo);
    let catalog = std::fs::read(repo.join(".libra/libra.db")).unwrap();
    let tracked = std::fs::read(repo.join("tracked.txt")).unwrap();
    let output = run_libra(&["--json", "review", "clean", "--run", &id], &repo, &[]);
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
        .create_run("plain-finished", &["codex".into()], "sha", "scope")
        .unwrap();
    assert!(store.mark_cancelled("plain-finished").unwrap());
    store
        .create_run("corrupt-finished", &["codex".into()], "sha", "scope")
        .unwrap();
    assert!(store.mark_cancelled("corrupt-finished").unwrap());
    let corrupt = store.state_path("corrupt-finished").unwrap();
    std::fs::write(&corrupt, b"{ not json").unwrap();
    let unknown = store.runs_root().join("unknown-kind");
    std::fs::create_dir(&unknown).unwrap();
    std::fs::write(unknown.join("state.json"), br#"{"kind":"unknown"}"#).unwrap();
    std::fs::write(unknown.join("findings.md"), b"unknown survivor").unwrap();
    // Genuinely paused foreign investigate through the actual binary, not a
    // hand-edited terminal flag. The isolated fake codex emits no conclusion.
    let silent = stage_fixture(&temp.path().join("fixtures"), "investigator-silent.sh");
    let codex = temp.path().join("only-synthetic-bin/codex");
    std::fs::copy(&silent, &codex).unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:/usr/bin:/bin:/usr/sbin:/sbin",
        temp.path().join("only-synthetic-bin").display()
    );
    let paused = run_libra(
        &[
            "--json",
            "investigate",
            "start",
            "--topic",
            "foreign pause",
            "--checkpoint",
            "cafe75d2-4c53-465a-b890-a9f861a50cc7",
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
    assert_cli_success(&paused, "actual foreign investigate firstpass pause");
    let paused: serde_json::Value = serde_json::from_slice(&paused.stdout).unwrap();
    assert!(paused["data"]["terminal_state"].is_null());
    assert_eq!(paused["data"]["pause_reason"], "stalled");
    let foreign_id = paused["data"]["run_id"].as_str().unwrap().to_owned();
    let foreign_root = repo.join(".libra/sessions/agent-runs").join(&foreign_id);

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
    let refused = run_libra(&["review", "clean", "--run", &foreign_id], &repo, &[]);
    assert_eq!(refused.status.code(), Some(128));
    assert_eq!(
        std::fs::read(foreign_root.join("state.json")).unwrap(),
        foreign_state
    );
    let objects = scoped03_object_snapshot(&repo);
    let output = run_libra(&["--json", "review", "clean", "--all"], &repo, &[]);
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
        .create_run("keep-own", &["codex".into()], "sha", "scope")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let bytes = std::fs::read(&keep).unwrap();
    store
        .create_run("plain-finished", &["codex".into()], "sha", "scope")
        .unwrap();
    assert!(store.mark_cancelled("plain-finished").unwrap());
    let output = run_libra(&["--json", "review", "clean", "--all"], &repo, &[]);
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
    // No own running run: review takes its direct library bulk branch.
    let output = run_libra(&["--json", "review", "clean", "--all"], &repo, &[]);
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
        .create_run("state-first", &["codex".into()], "sha", "scope")
        .unwrap();
    assert!(
        store
            .update_state("state-first", |state| {
                state.terminal_state = Some(ReviewTerminalState::Cancelled);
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
        .create_run("keep-own", &["codex".into()], "sha", "scope")
        .unwrap();
    let keep = store.state_path("keep-own").unwrap();
    let bytes = std::fs::read(&keep).unwrap();
    // With an own unfinished run: review takes the filtered per-run branch.
    let output = run_libra(&["--json", "review", "clean", "--all"], &repo, &[]);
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

/// Preserve every schema object and every logical table row, including audit,
/// checkpoint/catalog and config. SQLite may checkpoint WAL/change its physical
/// page header when the library's live connection and CLI open the same store.
/// Hash values so a failure never prints repository metadata or credentials.
#[cfg(feature = "storage-sqlite")]
async fn scoped03_database_logical_snapshot(repo: &Path) -> Vec<(String, String)> {
    use sea_orm::{ConnectionTrait, Statement};
    use sha2::{Digest, Sha256};
    let path = repo.join(".libra/libra.db");
    let mut options = sea_orm::ConnectOptions::new(format!("sqlite://{}?mode=ro", path.display()));
    options.sqlx_logging(false);
    let conn = sea_orm::Database::connect(options).await.unwrap();
    let schema = conn.query_all_raw(Statement::from_string(conn.get_database_backend(),
        "SELECT type, name, tbl_name, coalesce(sql, '') AS definition FROM sqlite_schema ORDER BY type, name".to_owned())).await.unwrap();
    let mut schema_digest = Sha256::new();
    let mut tables = Vec::new();
    for row in schema {
        let kind: String = row.try_get_by("type").unwrap();
        let name: String = row.try_get_by("name").unwrap();
        let table: String = row.try_get_by("tbl_name").unwrap();
        let definition: String = row.try_get_by("definition").unwrap();
        for value in [&kind, &name, &table, &definition] {
            schema_digest.update((value.len() as u64).to_be_bytes());
            schema_digest.update(value.as_bytes());
        }
        if kind == "table" {
            tables.push(name);
        }
    }
    let mut snapshot = vec![(
        "schema".to_owned(),
        format!("{:x}", schema_digest.finalize()),
    )];
    for table in tables {
        let table_ident = format!("\"{}\"", table.replace('"', "\"\""));
        let columns = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                format!("PRAGMA table_info({table_ident})"),
            ))
            .await
            .unwrap();
        let encoded = columns
            .iter()
            .map(|row| {
                let name: String = row.try_get_by("name").unwrap();
                let ident = format!("\"{}\"", name.replace('"', "\"\""));
                format!("typeof({ident}) || ':' || CASE WHEN typeof({ident})='real' THEN hex(printf('%!.26g',{ident})) ELSE hex(CAST({ident} AS BLOB)) END")
            })
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        let rows = conn
            .query_all_raw(Statement::from_string(
                conn.get_database_backend(),
                format!("SELECT {encoded} AS encoded FROM {table_ident} ORDER BY encoded"),
            ))
            .await
            .unwrap();
        let mut digest = Sha256::new();
        for row in rows {
            let encoded: String = row.try_get_by("encoded").unwrap();
            digest.update((encoded.len() as u64).to_be_bytes());
            digest.update(encoded.as_bytes());
        }
        snapshot.push((table, format!("{:x}", digest.finalize())));
    }
    conn.close().await.unwrap();
    snapshot.sort();
    snapshot
}

/// Genuine setup infrastructure failure writes Error with no reviewer rows.
/// Clean it through --run and both real review --all command branches.
#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fix_rg_scoped_03_infrastructure_error_clean() {
    use libra::internal::ai::checkpoint_input::{CheckpointInputFile, CheckpointInputSpec};
    for mode in ["run", "bulk", "filtered"] {
        let temp = tempfile::tempdir().unwrap();
        let repo = init_committed_repo(temp.path());
        let checkpoint_id = "cafe75d2-4c53-465a-b890-a9f861a50cc7";
        let metadata = br#"{"schema_version":1,"agent_kind":"claude_code"}"#;
        let (metadata_oid, transcript_oid) =
            seed_v1_checkpoint(&repo, checkpoint_id, metadata, b"captured ordinary").await;
        let store = store_for(&repo);
        let mut request = ReviewRunRequest::new(
            repo.clone(),
            "list workspace",
            format!("checkpoint:{checkpoint_id}"),
            "0000000000000000000000000000000000000000",
            vec![fake_reviewer(
                "lister",
                Path::new("/bin/sh"),
                &["-c", "echo SCOPED03_SHOULD_NOT_RUN"],
                Duration::from_secs(30),
            )],
        );
        request.checkpoint_input = Some(CheckpointInputSpec {
            checkpoint_id: checkpoint_id.into(),
            files: vec![
                CheckpointInputFile {
                    rel_path: "metadata.json".into(),
                    oid: metadata_oid,
                },
                CheckpointInputFile {
                    rel_path: "transcript/claude_code".into(),
                    oid: transcript_oid,
                },
            ],
        });
        request.reviewer_timeout = Duration::ZERO;
        let outcome = run_bounded(&store, request, ReviewCancelHandle::new(), 60).await;
        assert_eq!(outcome.terminal_state, ReviewTerminalState::Error);
        drain_review_object_index_updates("the catalog snapshot and review clean process").await;
        let db_path = repo.join(".libra").join(libra::utils::util::DATABASE);
        let mut reconciled = false;
        for _ in 0..100 {
            let outcome =
                libra::utils::client_storage::ClientStorage::repair_pending_object_index_updates(
                    &db_path,
                )
                .await
                .expect("reconcile scoped review clean object-index repair markers");
            if !outcome.remaining {
                reconciled = true;
                break;
            }
        }
        assert!(
            reconciled,
            "scoped review clean object-index repair markers did not reconcile within 100 replay pages"
        );
        assert!(outcome.infra_error.as_deref().unwrap().contains("deadline"));
        assert!(!outcome.run_dir.join("checkpoint-input").exists());
        assert!(
            !std::fs::read_to_string(outcome.run_dir.join("findings.md"))
                .unwrap()
                .contains("SCOPED03_SHOULD_NOT_RUN")
        );
        let state = store.load_state(&outcome.run_id).unwrap().unwrap();
        assert!(
            state.agents.is_empty(),
            "real infrastructure finalizer wrote no reviewer rows"
        );
        let manifest = store.load_manifest(&outcome.run_id).unwrap().unwrap();
        assert_eq!(manifest.agents, ["lister"]);
        assert_eq!(manifest.terminal_state, Some(ReviewTerminalState::Error));
        let keep = if mode == "filtered" {
            store
                .create_run("keep-own", &["codex".into()], "sha", "scope")
                .unwrap();
            let path = store.state_path("keep-own").unwrap();
            Some((path.clone(), std::fs::read(path).unwrap()))
        } else {
            None
        };
        let objects = scoped03_object_snapshot(&repo);
        let catalog = scoped03_database_logical_snapshot(&repo).await;
        let tracked = std::fs::read(repo.join("tracked.txt")).unwrap();
        let args = if mode == "run" {
            vec![
                "--json",
                "review",
                "clean",
                "--run",
                outcome.run_id.as_str(),
            ]
        } else {
            vec!["--json", "review", "clean", "--all"]
        };
        let output = run_libra(&args, &repo, &[]);
        assert_cli_success(&output, "real empty-report infrastructure Error cleanup");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["data"]["removed"], 1, "mode={mode}");
        if mode != "run" {
            assert_eq!(
                report["data"]["skipped_running"],
                if mode == "filtered" { 1 } else { 0 }
            );
        }
        assert!(
            !outcome.run_dir.exists(),
            "Error run is genuinely removed, mode={mode}"
        );
        if let Some((path, bytes)) = keep {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        assert_eq!(scoped03_object_snapshot(&repo), objects);
        assert_eq!(scoped03_database_logical_snapshot(&repo).await, catalog);
        assert_eq!(std::fs::read(repo.join("tracked.txt")).unwrap(), tracked);
        assert_no_leaked_workspace(&repo);
    }
}
