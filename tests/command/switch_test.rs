//! Tests switch command for branch creation, switching, and dirty-state checks.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use git_internal::internal::index::Index;
use libra::{
    internal::{
        branch::{Branch as InternalBranch, TRACES_BRANCH},
        head::Head,
    },
    utils::{client_storage::ClientStorage, path, test::ChangeDirGuard},
};
use tempfile::tempdir;

use super::*;

mod gitlink_preflight;

#[test]
fn test_switch_cli_missing_branch_returns_cli_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "no-such"], repo.path());

    assert_eq!(output.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&output.stderr).contains("branch 'no-such' not found"));
}

/// opencode.md OC-Phase 3 acceptance criterion 5 requires that
/// `switch` refuse to create a branch named `intent` or
/// `traces`. The runtime guard at
/// `src/command/switch.rs::is_locked_branch` covers both, but the
/// `switch_test` suite previously had no coverage at all for the
/// locked-name refusal — a regression that dropped the guard could
/// have shipped silently.
#[test]
fn test_switch_create_intent_branch_is_blocked() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "-c", "intent"], repo.path());

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("intent"),
        "expected the locked branch name in the message, got: {stderr}"
    );
}

/// Companion to `test_switch_create_intent_branch_is_blocked` for the
/// `traces` locked name. Without the guard, `switch -c
/// traces` could shadow the reserved capture ref locally and
/// then propagate via `push`.
#[test]
fn test_switch_create_agent_traces_branch_is_blocked() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "-c", "traces"], repo.path());

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("traces"),
        "expected the traces branch name in the message, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_switch_existing_agent_traces_branch_is_blocked() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit()
            .await
            .expect("committed repo should have HEAD");
        InternalBranch::update_branch(TRACES_BRANCH, &head.to_string(), None)
            .await
            .expect("seed traces branch");
    }

    let output = run_libra_command(&["switch", TRACES_BRANCH], repo.path());

    assert!(!output.status.success());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains(TRACES_BRANCH),
        "expected the traces branch name in the message, got: {stderr}"
    );
}

#[test]
fn test_switch_json_create_output_reports_new_branch() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "switch", "-c", "feature"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "switch");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["created"], true);
    assert_eq!(json["data"]["detached"], false);
}

#[test]
fn test_switch_force_create_resets_existing_branch() {
    let repo = create_committed_repo_via_cli();

    // Create an old branch from HEAD and make a new commit on main
    let output = run_libra_command(&["switch", "-c", "feature"], repo.path());
    assert_cli_success(&output, "create feature should succeed");

    let output = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&output, "switch back to main should succeed");
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.feature.custom", "keep"],
            repo.path(),
        ),
        "set feature config",
    );

    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    let output = run_libra_command(&["add", "second.txt"], repo.path());
    assert_cli_success(&output, "add second.txt should succeed");
    let output = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&output, "commit second should succeed");

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    // -C should reset feature to current main and switch
    let output = run_libra_command(&["switch", "-C", "feature"], repo.path());
    assert_cli_success(&output, "force-create feature should succeed");

    let output = run_libra_command(&["rev-parse", "feature"], repo.path());
    let feature_hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(
        feature_hash, head_hash,
        "feature should point to current HEAD"
    );
    let config = run_libra_command(&["config", "get", "branch.feature.custom"], repo.path());
    assert_cli_success(&config, "feature config survives reset");
    assert_eq!(String::from_utf8_lossy(&config.stdout).trim(), "keep");
}

#[test]
fn test_switch_force_create_refuses_current_branch() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "-c", "feature"], repo.path());
    assert_cli_success(&output, "create feature should succeed");

    let output = run_libra_command(&["switch", "-C", "feature"], repo.path());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot force-create the currently checked-out branch"),
        "got: {stderr}"
    );
}

#[cfg(debug_assertions)]
fn make_competing_creator_tip(root: &std::path::Path) -> String {
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "competitor"], root),
        "create competitor",
    );
    std::fs::write(root.join("tracked.txt"), "competitor\n").expect("write competitor commit");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage competitor",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "competitor", "--no-verify"], root),
        "commit competitor",
    );
    let competing = run_libra_command(&["rev-parse", "HEAD"], root);
    assert_cli_success(&competing, "read competing tip");
    let competing_oid = String::from_utf8_lossy(&competing.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "main"], root),
        "return to main",
    );
    competing_oid
}

#[cfg(debug_assertions)]
fn assert_switch_create_preserves_competing_creator_tip(repo: tempfile::TempDir) {
    let root = repo.path();
    let competing_oid = make_competing_creator_tip(root);

    let output = run_libra_command_with_env(
        &["switch", "-c", "raced", "main"],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_CREATE_RACE_OID", competing_oid.as_str()),
        ],
    );
    assert!(!output.status.success(), "second creator must lose");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");

    let raced = run_libra_command(&["rev-parse", "raced"], root);
    assert_cli_success(&raced, "read competing creator tip");
    assert_eq!(String::from_utf8_lossy(&raced.stdout).trim(), competing_oid);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "main"
    );
}

#[cfg(debug_assertions)]
#[test]
fn switch_create_preserves_competing_creator_tip_1257() {
    assert_switch_create_preserves_competing_creator_tip(create_committed_repo_via_cli());
}

#[cfg(all(debug_assertions, feature = "storage-sqlite"))]
#[test]
fn switch_create_preserves_competing_creator_tip_sqlite_1257() {
    assert_switch_create_preserves_competing_creator_tip(create_committed_sqlite_repo_via_cli());
}

#[cfg(debug_assertions)]
fn assert_switch_tracked_create_preserves_competing_creator_tip(
    repo: tempfile::TempDir,
    dwim: bool,
) {
    let root = repo.path();
    let main = run_libra_command(&["rev-parse", "main"], root);
    assert_cli_success(&main, "read original main");
    let main_oid = String::from_utf8_lossy(&main.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "https://example.com/repo.git"],
            root,
        ),
        "add origin remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/remotes/origin/raced", &main_oid],
            root,
        ),
        "seed remote-tracking branch",
    );
    let competing_oid = make_competing_creator_tip(root);
    assert_ne!(competing_oid, main_oid);

    let args = if dwim {
        vec!["switch", "raced"]
    } else {
        vec!["switch", "--track", "origin/raced"]
    };
    let output = run_libra_command_with_env(
        &args,
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_CREATE_RACE_OID", competing_oid.as_str()),
        ],
    );
    assert!(!output.status.success(), "second creator must lose");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists"), "{args:?}: {stderr}");
    assert!(stderr.contains("LBR-CONFLICT-002"), "{args:?}: {stderr}");

    let raced = run_libra_command(&["rev-parse", "raced"], root);
    assert_cli_success(&raced, "read competing creator tip");
    assert_eq!(String::from_utf8_lossy(&raced.stdout).trim(), competing_oid);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "main"
    );
}

#[cfg(debug_assertions)]
#[test]
fn switch_track_preserves_competing_creator_tip_1257() {
    assert_switch_tracked_create_preserves_competing_creator_tip(
        create_committed_repo_via_cli(),
        false,
    );
}

#[cfg(debug_assertions)]
#[test]
fn switch_dwim_preserves_competing_creator_tip_1257() {
    assert_switch_tracked_create_preserves_competing_creator_tip(
        create_committed_repo_via_cli(),
        true,
    );
}

#[cfg(all(debug_assertions, feature = "storage-sqlite"))]
#[test]
fn switch_track_preserves_competing_creator_tip_sqlite_1257() {
    assert_switch_tracked_create_preserves_competing_creator_tip(
        create_committed_sqlite_repo_via_cli(),
        false,
    );
}

#[cfg(all(debug_assertions, feature = "storage-sqlite"))]
#[test]
fn switch_dwim_preserves_competing_creator_tip_sqlite_1257() {
    assert_switch_tracked_create_preserves_competing_creator_tip(
        create_committed_sqlite_repo_via_cli(),
        true,
    );
}

fn assert_switch_force_create_refuses_main_in_other_worktree(repo: tempfile::TempDir) {
    let root = repo.path();
    let main = run_libra_command(&["rev-parse", "main"], root);
    assert_cli_success(&main, "read original main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "src"], root),
        "create src",
    );
    std::fs::write(root.join("tracked.txt"), "src\n").expect("write src commit");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage src",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "src", "--no-verify"], root),
        "commit src",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-main", "main"], root),
        "attach main in a linked worktree",
    );

    let output = run_libra_command(&["switch", "-C", "main", "src"], root);
    assert!(
        !output.status.success(),
        "switch -C must refuse occupied main"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("checked out"), "{stderr}");
    assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");
    let after = run_libra_command(&["rev-parse", "main"], root);
    assert_cli_success(&after, "read main after refusal");
    assert_eq!(main.stdout, after.stdout);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "src"
    );
}

#[test]
fn switch_force_create_refuses_main_in_other_worktree_1257() {
    assert_switch_force_create_refuses_main_in_other_worktree(create_committed_repo_via_cli());
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn switch_force_create_refuses_main_in_other_worktree_sqlite_1257() {
    assert_switch_force_create_refuses_main_in_other_worktree(
        create_committed_sqlite_repo_via_cli(),
    );
}

fn assert_create_refuses_unborn_branch_in_other_worktree(repo: tempfile::TempDir) {
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "src"], root),
        "create source branch",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-unborn", "main"], root),
        "attach main in a linked worktree",
    );
    let linked = root.join(".libra/worktree/linked/wt-unborn");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "topic"], &linked),
        "make linked HEAD unborn on topic",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "src",
        "linked orphan setup must not move the main worktree HEAD"
    );
    let linked_head = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], &linked);
    assert_cli_success(&linked_head, "read linked unborn HEAD before operations");
    assert_eq!(
        String::from_utf8_lossy(&linked_head.stdout).trim(),
        "refs/heads/topic"
    );

    for args in [
        vec!["branch", "topic", "src"],
        vec!["switch", "-c", "topic", "src"],
    ] {
        let output = run_libra_command(&args, root);
        assert!(
            !output.status.success(),
            "{args:?} must refuse occupied topic"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("checked out"), "{args:?}: {stderr}");
        assert!(stderr.contains("LBR-CONFLICT-002"), "{args:?}: {stderr}");
        let topic = run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root);
        assert!(
            !topic.status.success(),
            "{args:?} must not materialize the unborn topic ref"
        );
    }

    let linked_head = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], &linked);
    assert_cli_success(&linked_head, "read linked unborn HEAD");
    assert_eq!(
        String::from_utf8_lossy(&linked_head.stdout).trim(),
        "refs/heads/topic"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "src"
    );
}

#[test]
fn create_refuses_unborn_branch_in_other_worktree_1257() {
    assert_create_refuses_unborn_branch_in_other_worktree(create_committed_repo_via_cli());
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn create_refuses_unborn_branch_in_other_worktree_sqlite_1257() {
    assert_create_refuses_unborn_branch_in_other_worktree(create_committed_sqlite_repo_via_cli());
}

#[test]
fn test_switch_orphan_keeps_head_unborn_until_first_commit() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "--orphan", "fresh"], repo.path());
    assert_cli_success(&output, "create orphan branch should succeed");

    let output = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], repo.path());
    assert_cli_success(&output, "orphan branch should become symbolic HEAD");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "refs/heads/fresh"
    );

    let output = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(
        !output.status.success(),
        "orphan HEAD should be unborn before the first user commit"
    );

    std::fs::write(repo.path().join("orphan-root.txt"), "root\n").expect("write orphan file");
    let output = run_libra_command(&["add", "orphan-root.txt"], repo.path());
    assert_cli_success(&output, "stage new file on orphan branch");

    let output = run_libra_command(&["commit", "-m", "fresh root", "--no-verify"], repo.path());
    assert_cli_success(&output, "first orphan commit should succeed");

    let output = run_libra_command(&["log", "--pretty=%P", "-1"], repo.path());
    assert_cli_success(&output, "parent list should be printable");
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "first orphan commit should have no parents"
    );
}

#[test]
fn switch_and_checkout_orphan_main_are_allowed_1257() {
    for command in ["switch", "checkout"] {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "-m", "main", "master"], root),
            "free the main name",
        );
        let output = run_libra_command(&[command, "--orphan", "main"], root);
        assert_cli_success(&output, "{command} --orphan main");
        let output = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], root);
        assert_cli_success(&output, "read orphan HEAD");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "refs/heads/main"
        );
        let output = run_libra_command(&["rev-parse", "HEAD"], root);
        assert!(!output.status.success(), "orphan main must remain unborn");
    }
}

#[test]
fn orphan_ai_managed_names_remain_blocked_1257() {
    for (command, name) in [("switch", "intent"), ("checkout", "traces")] {
        let repo = create_committed_repo_via_cli();
        let output = run_libra_command(&[command, "--orphan", name], repo.path());
        assert!(!output.status.success(), "{command} --orphan {name}");
        assert!(String::from_utf8_lossy(&output.stderr).contains(name));
    }
}

#[test]
fn orphan_main_allows_unborn_df_name_1257() {
    for command in ["switch", "checkout"] {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "-m", "main", "master"], root),
            "free the main name",
        );
        assert_cli_success(
            &run_libra_command(&["branch", "main/topic"], root),
            "create conflicting descendant branch",
        );
        let descendant = run_libra_command(&["rev-parse", "main/topic"], root);
        assert_cli_success(&descendant, "read descendant branch");

        let output = run_libra_command(&[command, "--orphan", "main"], root);
        assert_cli_success(&output, "{command} --orphan main");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], root).stdout
            )
            .trim(),
            "refs/heads/main"
        );
        assert!(
            !run_libra_command(&["rev-parse", "HEAD"], root)
                .status
                .success()
        );
        let after = run_libra_command(&["rev-parse", "main/topic"], root);
        assert_eq!(descendant.stdout, after.stdout);
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_switch_json_track_output_stays_clean() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );
    assert_cli_success(&output, "add origin remote for track test");

    Branch::update_branch(
        "refs/remotes/origin/feature",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    let output = run_libra_command(
        &["--json", "switch", "--track", "origin/feature"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "switch");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["tracking"]["remote"], "origin");
    assert_eq!(json["data"]["tracking"]["remote_branch"], "feature");
}

#[tokio::test]
#[serial(cwd)]
async fn test_switch_track_human_output_keeps_tracking_message() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );
    assert_cli_success(&output, "add origin remote for track test");

    Branch::update_branch(
        "refs/remotes/origin/feature",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    let output = run_libra_command(&["switch", "--track", "origin/feature"], repo.path());
    assert_cli_success(&output, "switch --track");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Branch 'feature' set up to track remote branch 'origin/feature'"),
        "expected upstream tracking message in stdout, got: {stdout}"
    );
}

/// Default-on DWIM guess: `libra switch <name>` with no local branch but a
/// unique remote-tracking branch creates a local tracking branch and switches.
#[tokio::test]
#[serial(cwd)]
async fn test_switch_guess_creates_tracking_branch() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );
    assert_cli_success(&output, "add origin remote for guess test");

    Branch::update_branch(
        "refs/remotes/origin/guessed",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    // No --guess flag: guessing is enabled by default (Git parity).
    let output = run_libra_command(&["switch", "guessed"], repo.path());
    assert_cli_success(&output, "switch guessed (default guess)");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Branch 'guessed' set up to track remote branch 'origin/guessed'"),
        "expected upstream tracking message in stdout, got: {stdout}"
    );

    let output = run_libra_command(&["branch", "--show-current"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("guessed"),
        "expected to be on the guessed branch, got: {stdout}"
    );
}

/// `--no-guess` disables the DWIM behaviour: a remote-only name is rejected as
/// not-found instead of being auto-created.
#[tokio::test]
#[serial(cwd)]
async fn test_switch_no_guess_rejects_remote_only_branch() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );
    assert_cli_success(&output, "add origin remote for no-guess test");

    Branch::update_branch(
        "refs/remotes/origin/guessed",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    let output = run_libra_command(&["switch", "--no-guess", "guessed"], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("branch 'guessed' not found"),
        "expected not-found error with --no-guess, got: {stderr}"
    );

    // The guess must not have created a local branch as a side effect.
    let output = run_libra_command(&["branch", "--list"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("guessed"),
        "no local 'guessed' branch should exist after --no-guess, got: {stdout}"
    );
}

/// `checkout.guess=false` disables guessing when neither flag is supplied; an
/// explicit `--guess` still overrides the config back on.
#[tokio::test]
#[serial(cwd)]
async fn test_switch_guess_config_disables_then_flag_overrides() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );
    assert_cli_success(&output, "add origin remote for guess-config test");

    Branch::update_branch(
        "refs/remotes/origin/guessed",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    let output = run_libra_command(&["config", "set", "checkout.guess", "false"], repo.path());
    assert_cli_success(&output, "set checkout.guess=false");

    // Config off, no flag: guessing disabled -> not found.
    let output = run_libra_command(&["switch", "guessed"], repo.path());
    assert_eq!(output.status.code(), Some(129));

    // Explicit --guess overrides the config.
    let output = run_libra_command(&["switch", "--guess", "guessed"], repo.path());
    assert_cli_success(&output, "switch --guess overrides checkout.guess=false");
    let output = run_libra_command(&["branch", "--show-current"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("guessed"),
        "expected to be on guessed after explicit --guess, got: {stdout}"
    );
}

/// When several remotes carry the guessed name the switch is blocked as
/// ambiguous, but `checkout.defaultRemote` breaks the tie.
#[tokio::test]
#[serial(cwd)]
async fn test_switch_guess_ambiguous_resolved_by_default_remote() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.unwrap();
    for remote in ["origin", "upstream"] {
        let output = run_libra_command(
            &[
                "remote",
                "add",
                remote,
                &format!("https://example.com/{remote}.git"),
            ],
            repo.path(),
        );
        assert_cli_success(&output, "add remote for ambiguity test");
        Branch::update_branch(
            &format!("refs/remotes/{remote}/feature"),
            &head.to_string(),
            Some(remote),
        )
        .await
        .unwrap();
    }

    // Two remotes match -> ambiguous, exit 128, nothing created.
    let output = run_libra_command(&["switch", "feature"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("matched multiple (2) remote tracking branches"),
        "expected ambiguity error, got: {stderr}"
    );
    let output = run_libra_command(&["branch", "--list"], repo.path());
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("feature"),
        "ambiguous guess must not create a local branch"
    );

    // checkout.defaultRemote breaks the tie.
    let output = run_libra_command(
        &["config", "set", "checkout.defaultRemote", "upstream"],
        repo.path(),
    );
    assert_cli_success(&output, "set checkout.defaultRemote=upstream");

    let output = run_libra_command(&["switch", "feature"], repo.path());
    assert_cli_success(&output, "switch feature resolved by defaultRemote");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Branch 'feature' set up to track remote branch 'upstream/feature'"),
        "expected upstream tracking via defaultRemote, got: {stdout}"
    );
}

// async fn test_check_status() {
//     println!("\n\x1b[1mTest check_status function.\x1b[0m");
//
//     // Test the check_status
//     // Expect false when no changes
//     assert!(!check_status().await);
//
//     // Create a file and add it to the index
//     // Expect true when there are unstaged changes
//     fs::File::create("foo.txt").unwrap();
//     let add_args = add::AddArgs {
//         pathspec: vec!["foo.txt".to_string()],
//         all: false,
//         update: false,
//         verbose: true,
//         dry_run: false,
//         ignore_errors: false,
//         refresh: false,
//     };
//     add::execute(add_args).await;
//     assert!(check_status().await);
//
//     // Modify a file
//     // Expect true when there are uncommitted changes
//     fs::write("foo.txt", "modified content").unwrap();
//     assert!(check_status().await);
// }

async fn test_switch_function() {
    println!("\n\x1b[1mTest switch function.\x1b[0m");

    // create first empty commit
    {
        let args = CommitArgs {
            message: Some("first".to_string()),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;
    }

    // create a new branch and switch to it
    {
        let args = SwitchArgs {
            no_progress: false,
            branch: None,
            create: Some("test_branch".to_string()),
            force_create: None,
            orphan: None,
            detach: false,
            track: None,
            no_track: false,
            force: false,
            ignore_other_worktrees: false,
            guess: false,
            no_guess: false,
        };
        switch::execute(args).await;
        let head = Head::current().await;
        let ref_name = match head {
            Head::Branch(name) => name,
            _ => panic!("head not in branch,unreachable"),
            // Head::Detached(name) => name.to_string(),
        };
        assert_eq!(
            ref_name, "test_branch",
            "create a new branch and switch to it failed!"
        );
    }

    //detach the head to a commit
    {
        let head = Head::current().await;
        let ref_name = match head {
            Head::Branch(name) => name,
            _ => panic!("head not in branch,unreachable"),
            // Head::Detached(name) => name.to_string(),
        };
        // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
        let branch = Branch::find_branch_result(&ref_name, None)
            .await
            .expect("failed to query current branch")
            .expect("current branch should exist");
        let commit: Commit = load_object(&branch.commit).unwrap();
        let commit_id_str = commit.id.to_string();

        let args = CommitArgs {
            message: Some("second".to_string()),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;

        let args = SwitchArgs {
            no_progress: false,
            branch: Some(commit_id_str.clone()),
            create: None,
            force_create: None,
            orphan: None,
            detach: true,
            track: None,
            no_track: false,
            force: false,
            ignore_other_worktrees: false,
            guess: false,
            no_guess: false,
        };
        switch::execute(args).await;
        let head = Head::current().await;
        let ref_name = match head {
            Head::Detached(name) => name.to_string(),
            _ => panic!("head not detached,unreachable"),
            // Head::Detached(name) => name.to_string(),
        };
        println!("detach {ref_name:?}");
        assert_eq!(
            ref_name, commit_id_str,
            "detach the head to a commit failed!"
        );
    }

    //switch branch back to the master
    {
        let args = SwitchArgs {
            no_progress: false,
            branch: Some("main".to_string()),
            create: None,
            force_create: None,
            orphan: None,
            detach: false,
            track: None,
            no_track: false,
            force: false,
            ignore_other_worktrees: false,
            guess: false,
            no_guess: false,
        };
        switch::execute(args).await;
        let head = Head::current().await;
        let ref_name = match head {
            Head::Branch(name) => name,
            _ => panic!("head not in branch,unreachable"),
            // Head::Detached(name) => name.to_string(),
        };
        assert_eq!(ref_name, "main", "switch back to the master failed!");
    }
}
#[tokio::test]
#[serial(cwd)]
/// Tests the core functionality of the switch command module.
/// Validates branch switching operations and working directory status checks.
async fn test_parts_of_switch_module_function() {
    println!("\n\x1b[1mTest some functions of the switch module.\x1b[0m");
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    println!("temp_path {temp_path:?}");

    //Test check the branch
    test_switch_function().await;

    // Test the switch module funsctions
    // test_check_status().await;
}

#[test]
fn test_switch_current_branch_with_dirty_worktree_is_noop() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified content\n").unwrap();

    let output = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&output, "switch current branch");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Already on 'main'"),
        "switch current branch should remain a no-op, got: {stdout}"
    );
    assert!(
        !stdout.contains("Changes not staged") && !stdout.contains("On branch"),
        "switch current branch should not print a status summary, got: {stdout}"
    );
    let content = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    assert_eq!(content, "modified content\n");
}

#[test]
fn test_switch_create_branch_from_valid_commit() {
    let repo = create_committed_repo_via_cli();

    std::fs::write(repo.path().join("tracked.txt"), "tracked second\n").unwrap();
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add tracked.txt");
    let commit = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&commit, "commit second");

    let output = run_libra_command(&["switch", "-c", "feature-from-base", "HEAD^"], repo.path());
    assert_cli_success(&output, "switch -c feature-from-base HEAD^");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Switched to a new branch 'feature-from-base'"),
        "expected branch creation message, got: {stdout}"
    );

    let log_output = run_libra_command(&["log", "--oneline", "-1"], repo.path());
    assert_cli_success(&log_output, "log -1 after switch");
    let log_stdout = String::from_utf8_lossy(&log_output.stdout);
    assert!(
        log_stdout.contains("base"),
        "expected new branch to point at the requested base commit, got: {log_stdout}"
    );

    let content = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    assert_eq!(content, "tracked\n");
}

#[tokio::test]
#[serial(cwd)]
async fn test_switch_track_sets_upstream() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let args = CommitArgs {
        message: Some("base".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;

    let output = run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        temp_path.path(),
    );
    assert_cli_success(&output, "add origin remote for track test");

    let master_commit = Head::current_commit().await.unwrap();
    Branch::update_branch(
        "refs/remotes/origin/feature",
        &master_commit.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    let args = SwitchArgs {
        no_progress: false,
        branch: Some("origin/feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: Some(libra::command::branch::BranchTrackMode::Direct),
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    };
    switch::execute(args).await;

    let head = Head::current().await;
    let branch_name = match head {
        Head::Branch(name) => name,
        _ => panic!("head not in branch, unreachable"),
    };
    assert_eq!(branch_name, "feature");

    let branch_config = libra::internal::config::ConfigKv::branch_config("feature")
        .await
        .ok()
        .flatten()
        .unwrap();
    assert_eq!(branch_config.remote, "origin");
    assert_eq!(branch_config.merge, "feature");
}

#[tokio::test]
#[serial(cwd)]
/// Tests basic HEAD detachment capabilities with simple reference paths.
/// Validates relative references (HEAD^, HEAD~), numeric references (HEAD^1, HEAD~1),
/// and complex reference combinations (HEAD^^^, HEAD~~~, HEAD^~^~).
async fn test_detach_head_basic() {
    println!("\n\x1b[1mTest detach use the head's ref basically.\x1b[0m");
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    println!("temp_path {temp_path:?}");

    for i in 0..6 {
        let args = CommitArgs {
            message: Some(format!("commit_{i}")),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;
    }
    //detach to head
    {
        switch_to_branch("main".to_string()).await;

        let commit_message = switch_to_detach("HEAD".to_string()).await;
        assert_eq!(&commit_message, "commit_5");
    }

    //detach to the before commit
    {
        let commit_message = switch_to_detach("HEAD^".to_string()).await;
        assert_eq!(&commit_message, "commit_4");
    }

    {
        let commit_message = switch_to_detach("HEAD~".to_string()).await;
        assert_eq!(&commit_message, "commit_3");
    }
    {
        let commit_message = switch_to_detach("HEAD^1".to_string()).await;
        assert_eq!(&commit_message, "commit_2");
    }

    {
        let commit_message = switch_to_detach("HEAD~1".to_string()).await;
        assert_eq!(&commit_message, "commit_1");
    }
    switch_to_branch("main".to_string()).await;

    for i in 6..12 {
        let args = CommitArgs {
            message: Some(format!("commit_{i}")),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;
    }

    //detach use head's ref
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("HEAD~11".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("HEAD~~~~~~~~~~~".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("HEAD^^^^^^^^^^^".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }

    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("HEAD^~^~^~^~^~^".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    //detach use branch's ref
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("main~11".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("main~~~~~~~~~~~".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("main^^^^^^^^^^^".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }

    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach("main^~^~^~^~^~^".to_string()).await;
        assert_eq!(&commit_message, "commit_0");
    }
    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
    let master_commit_id = Branch::find_branch_result("main", None)
        .await
        .expect("failed to query main branch")
        .expect("main branch should exist")
        .commit;
    //detach use commit's ref
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach(format!("{master_commit_id}~11")).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach(format!("{master_commit_id}~11")).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach(format!("{master_commit_id}~~~~~~~~~~~")).await;
        assert_eq!(&commit_message, "commit_0");
    }
    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach(format!("{master_commit_id}^^^^^^^^^^^")).await;
        assert_eq!(&commit_message, "commit_0");
    }

    {
        switch_to_branch("main".to_string()).await;
        let commit_message = switch_to_detach(format!("{master_commit_id}^~^~^~^~^~^")).await;
        assert_eq!(&commit_message, "commit_0");
    }
}

// a tree with many parents.
async fn create_commit_tree() {
    let index = Index::load(path::index()).unwrap();
    let storage = ClientStorage::try_init(path::objects()).expect("storage");

    let tree = commit::create_tree(&index, &storage, "".into())
        .await
        .unwrap();

    let mut commit_1 = Commit::from_tree_id(tree.id, vec![], &format_commit_msg("commit_0", None));
    commit_1.committer.timestamp = 1;
    save_object(&commit_1, &commit_1.id).unwrap();

    let mut parents_ids = vec![];
    for i in 1..12 {
        let tree = commit::create_tree(&index, &storage, "".into())
            .await
            .unwrap();

        let mut commit = Commit::from_tree_id(
            tree.id,
            vec![commit_1.id],
            &format_commit_msg(&format!("commit_{i}"), None),
        );
        commit.committer.timestamp = (i + 1) as usize;
        save_object(&commit, &commit.id).unwrap();
        parents_ids.push(commit.id);
    }
    {
        let tree = commit::create_tree(&index, &storage, "".into())
            .await
            .unwrap();

        let mut commit_last = Commit::from_tree_id(
            tree.id,
            parents_ids,
            &format_commit_msg("commit_last", None),
        );
        commit_last.committer.timestamp = 100;
        save_object(&commit_last, &commit_last.id).unwrap();
        Branch::update_branch("main", &commit_last.id.to_string(), None)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[serial(cwd)]
// Comprehensive tests for HEAD reference navigation using Git-style paths
// Validates support for ^ (parent selection), ~ (ancestry traversal), and their combinations
async fn test_detach_head_extra() {
    println!("\n\x1b[1mTest detach use the head's ref extra.\x1b[0m");
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    println!("temp_path {temp_path:?}");

    create_commit_tree().await;
    //detach to head
    {
        let commit_message = switch_to_detach("HEAD".to_string()).await;
        assert_eq!(commit_message, "commit_last".to_string());
    }

    for i in 1..12 {
        let commit_message = switch_to_detach(format!("HEAD^{i}")).await;
        assert_eq!(commit_message, format!("commit_{i}"));

        //back to the last commit
        switch_to_branch("main".to_string()).await;
    }
    //detach use the branch's ref
    for i in 1..12 {
        let commit_message = switch_to_detach(format!("main^{i}")).await;
        assert_eq!(commit_message, format!("commit_{i}"));

        //back to the last commit
        switch_to_branch("main".to_string()).await;
    }
    //detach use head's ref
    {
        let commit_message = switch_to_detach("HEAD^11~".to_string()).await;
        assert_eq!(commit_message, "commit_0".to_string());
        switch_to_branch("main".to_string()).await;
    }
    //detach use branch's ref
    {
        let commit_message = switch_to_detach("main^11~".to_string()).await;
        assert_eq!(commit_message, "commit_0".to_string());
        switch_to_branch("main".to_string()).await;
    }
    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
    let master_commit_id = Branch::find_branch_result("main", None)
        .await
        .expect("failed to query main branch")
        .expect("main branch should exist")
        .commit;
    //detach use commit's ref
    {
        let commit_message = switch_to_detach(format!("{master_commit_id}^11~")).await;
        assert_eq!(commit_message, "commit_0".to_string());
        switch_to_branch("main".to_string()).await;
    }
}

async fn switch_to_detach(branch_test: String) -> String {
    let args = SwitchArgs {
        no_progress: false,
        branch: Some(branch_test),
        create: None,
        force_create: None,
        orphan: None,
        detach: true,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    };
    switch::execute(args).await;
    let head = Head::current().await;
    let commit_id = match head {
        Head::Detached(commit) => commit,
        _ => panic!("head not detached,unreachable"),
    };
    let commit = load_object::<Commit>(&commit_id).unwrap();
    commit.message.trim().to_string()
}

async fn switch_to_branch(branch_test: String) {
    let args = SwitchArgs {
        no_progress: false,
        branch: Some(branch_test),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    };
    switch::execute(args).await;
}

#[test]
fn test_switch_force_discards_local_changes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("tracked.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], p),
        "commit v1",
    );

    // `other` advances tracked.txt to v2; main stays at v1.
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");
    assert_cli_success(&run_libra_command(&["switch", "other"], p), "switch other");
    std::fs::write(p.join("tracked.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], p),
        "commit v2",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    // Dirty the tracked file on main.
    std::fs::write(p.join("tracked.txt"), "dirty\n").unwrap();

    // A plain switch is refused while dirty (would clobber local changes)...
    let blocked = run_libra_command(&["switch", "other"], p);
    assert!(
        !blocked.status.success(),
        "dirty switch should be refused without -f"
    );

    // ...but -f discards the local change and switches to the target.
    let forced = run_libra_command(&["switch", "-f", "other"], p);
    assert_cli_success(&forced, "switch -f other");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "v2\n",
        "-f should restore the target branch's content"
    );
}

#[test]
fn switch_no_progress_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert!(
        run_libra_command(&["branch", "feature"], p)
            .status
            .success(),
        "create feature"
    );
    // `--no-progress` is accepted and a no-op: Libra's switch renders no progress
    // meter, so the switch proceeds normally.
    let out = run_libra_command(&["switch", "--no-progress", "feature"], p);
    assert!(
        out.status.success(),
        "switch --no-progress feature: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        String::from_utf8_lossy(&current.stdout).contains("feature"),
        "switched to feature"
    );
}

/// M-DETACH D2, D3, D4 (switch), D6, D7: bare `--detach` detaches at HEAD;
/// `HEAD~1` still works; unborn HEAD is refused with Git wording.
#[test]
fn test_switch_bare_detach_detaches_at_head() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("second.txt"), "two\n").expect("second.txt");
    assert_cli_success(&run_libra_command(&["add", "second.txt"], p), "add second");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    let parent = {
        let out = run_libra_command(&["rev-parse", "HEAD~1"], p);
        assert_cli_success(&out, "rev-parse HEAD~1");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let d2 = run_libra_command(&["switch", "--detach"], p);
    assert_cli_success(&d2, "D2 switch --detach");
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert!(!symbolic.status.success(), "D2 symbolic-ref HEAD must fail");
    let d2_json = run_libra_command(&["--json", "switch", "--detach"], p);
    assert_cli_success(&d2_json, "D6 switch --json --detach");
    let parsed = parse_json_stdout(&d2_json);
    assert_eq!(parsed["data"]["detached"], true);
    let status = run_libra_command(&["status"], p);
    assert_cli_success(&status, "D7 status after D2");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("HEAD detached at"),
        "D7: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    let d3 = run_libra_command(&["switch", "--detach", "HEAD~1"], p);
    assert_cli_success(&d3, "D3 switch --detach HEAD~1");
    let detached = {
        let out = run_libra_command(&["rev-parse", "HEAD"], p);
        assert_cli_success(&out, "rev-parse after D3");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(detached, parent, "D3 detaches at HEAD~1");
    let status = run_libra_command(&["status"], p);
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("HEAD detached at"),
        "D7 after D3"
    );

    let unborn = tempdir().expect("unborn");
    init_repo_via_cli(unborn.path());
    let before = run_libra_command(&["symbolic-ref", "HEAD"], unborn.path());
    assert_cli_success(&before, "unborn symbolic-ref");
    let before_out = String::from_utf8_lossy(&before.stdout).into_owned();
    let d4 = run_libra_command(&["switch", "--detach"], unborn.path());
    let (stderr, report) = parse_cli_error_stderr(&d4.stderr);
    assert_eq!(d4.status.code(), Some(128), "D4: {stderr}");
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        stderr.contains("You are on a branch yet to be born"),
        "D4 wording: {stderr}"
    );
    let after = run_libra_command(&["symbolic-ref", "HEAD"], unborn.path());
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        before_out.trim(),
        "D4 zero-write"
    );
}

/// FM-01 (M-MAT T5): switching to a branch whose entry is 100644 clears the
/// execute bit, and switching back to the 100755 entry sets it again.
#[cfg(unix)]
#[test]
fn test_switch_sets_and_clears_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("failed to create repository root");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    std::fs::write(repo_path.join("tool"), "v1\n").expect("write tool");
    assert_cli_success(
        &run_libra_command(&["add", "tool"], repo_path),
        "stage plain tool",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "plain tool", "--no-verify"], repo_path),
        "commit plain tool",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], repo_path),
        "create feature branch",
    );
    let tool = repo_path.join("tool");
    std::fs::write(&tool, "v2\n").expect("rewrite tool");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).expect("chmod tool");
    assert_cli_success(
        &run_libra_command(&["add", "tool"], repo_path),
        "stage executable tool",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "executable tool", "--no-verify"],
            repo_path,
        ),
        "commit executable tool",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo_path),
        "switch to main",
    );
    assert_eq!(
        std::fs::symlink_metadata(&tool)
            .expect("tool metadata")
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "switching to a 100644 entry must clear the execute bit"
    );

    assert_cli_success(
        &run_libra_command(&["switch", "feature"], repo_path),
        "switch to feature",
    );
    assert_eq!(
        std::fs::symlink_metadata(&tool)
            .expect("tool metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "switching to a 100755 entry must set the execute bit"
    );
}

#[test]
fn i1062_consumer_switch_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_switch_accepts_clean_representation_and_preserves_real_edits(false);
}

#[test]
fn i861_consumer_switch_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_switch_accepts_clean_representation_and_preserves_real_edits(true);
}

fn eol_consumer_switch_accepts_clean_representation_and_preserves_real_edits(auto: bool) {
    use super::{
        add_test::{i1062_ok, i1062_run},
        status_test::i1062_fast_forward_scripts,
    };
    for dirty in [false, true] {
        let (temp, _orig_tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let repo = temp.path().join("repo");
        // Advance `upstream` so `probe.ps1` differs between `main` and `upstream`:
        // under Git 2-way merge (`CSR-18`/`CSR-20`), a clean CRLF representation
        // still switches cleanly while a real edit to `probe.ps1` is refused.
        i1062_ok(&repo, &["switch", "upstream"]);
        std::fs::write(repo.join("probe.ps1"), b"one\ntwo\nupstream\n").unwrap();
        i1062_ok(&repo, &["add", "probe.ps1"]);
        i1062_ok(&repo, &["commit", "--no-verify", "-m", "upstream probe"]);
        let tip = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        i1062_ok(&repo, &["switch", "main"]);
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            std::fs::write(repo.join(name), b"one\r\ntwo\r\n").unwrap();
        }
        if dirty {
            std::fs::write(repo.join("probe.ps1"), b"real change\r\n").unwrap();
        }
        let before = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        let bytes = std::fs::read(repo.join("probe.ps1")).unwrap();
        let output = i1062_run(&repo, &["switch", "upstream"]);
        assert_eq!(output.status.success(), !dirty, "{output:?}");
        if dirty {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), before);
            assert_eq!(std::fs::read(repo.join("probe.ps1")).unwrap(), bytes);
        } else {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), tip);
            assert!(repo.join("upstream.txt").is_file());
        }
    }
}

// =========================================================================
// Issue #1045 (`I1045-01` & `I1045-02`): `switch --orphan` index/worktree clear
// =========================================================================

fn create_issue1045_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create issue1045 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("first.t"), "initial tracked\n").expect("write first.t");
    assert_cli_success(&run_libra_command(&["add", "first.t"], p), "add first.t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );
    repo
}

#[test]
fn switch_issue1045_orphan_empties_index() {
    let repo = create_issue1045_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "fresh"], p),
        "switch --orphan fresh",
    );
    let ls = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls, "ls-files after orphan switch");
    assert!(
        ls.stdout.is_empty(),
        "expected empty ls-files stdout after switch --orphan, got {:?}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn switch_issue1045_orphan_removes_tracked() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    assert!(p.join("first.t").exists());

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "fresh"], p),
        "switch --orphan fresh",
    );
    assert!(
        !p.join("first.t").exists(),
        "tracked file first.t must be removed after switch --orphan"
    );
}

#[test]
fn switch_issue1045_libra_metadata_path_refused() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    let index_path = p.join(".libra/index");
    let mut index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    let existing_hash = index.get("first.t", 0).expect("first.t in index").hash;
    let bad_entry = git_internal::internal::index::IndexEntry::new_from_blob(
        ".libra/metadata-escape".to_string(),
        existing_hash,
        16,
    );
    index.add(bad_entry);
    index.save(&index_path).expect("save crafted index");
    let index_before = std::fs::read(&index_path).expect("read index before");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "stage-0 path starting with .libra must be refused with exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&index_path).expect("read index after"),
        index_before,
        "refused switch must not modify index"
    );
    assert!(
        p.join("first.t").exists(),
        "refused switch must not delete files"
    );
}

#[test]
fn switch_issue1045_checkout_orphan_keeps_index() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    let ls_before = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls_before, "ls-files before checkout --orphan");

    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "fresh"], p),
        "checkout --orphan fresh",
    );
    let ls_after = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls_after, "ls-files after checkout --orphan");
    assert_eq!(
        ls_after.stdout, ls_before.stdout,
        "checkout --orphan must preserve index"
    );
    assert!(
        p.join("first.t").exists(),
        "checkout --orphan must preserve tracked worktree files"
    );
}

#[cfg(unix)]
#[test]
fn switch_issue1045_symlink_ancestor_refused() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    std::fs::write(p.join("sub/file.txt"), "tracked\n").expect("write sub/file.txt");
    assert_cli_success(&run_libra_command(&["add", "sub/file.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    let outside = tempdir().expect("outside dir");
    std::fs::write(outside.path().join("file.txt"), "outside secret\n").expect("write outside");
    std::fs::remove_dir_all(p.join("sub")).expect("remove real sub");
    std::os::unix::fs::symlink(outside.path(), p.join("sub")).expect("symlink sub -> outside");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "symlink ancestor must be refused with exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("file.txt")).expect("read outside"),
        "outside secret\n",
        "external file behind symlink must not be deleted"
    );
}

#[test]
fn switch_issue1045_nonempty_gitlink_refused() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    let gitlink_oid = "0123456789abcdef0123456789abcdef01234567";
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{gitlink_oid},sub"),
            ],
            p,
        ),
        "register gitlink sub",
    );
    std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    std::fs::write(p.join("sub/user.txt"), "precious\n").expect("write nested file");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "non-empty gitlink directory must be refused with exit 128 even with --discard-changes; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("sub/user.txt")).expect("read nested file"),
        "precious\n"
    );
}

#[cfg(unix)]
#[test]
fn switch_issue1045_delete_failure_keeps_index() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::create_dir_all(p.join("ro")).expect("mkdir ro");
    std::fs::write(p.join("ro/locked.txt"), "keep me\n").expect("write locked.txt");
    assert_cli_success(&run_libra_command(&["add", "ro/locked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    let index_path = p.join(".libra/index");
    let index_before = std::fs::read(&index_path).expect("read index before");

    std::fs::set_permissions(p.join("ro"), std::fs::Permissions::from_mode(0o555))
        .expect("chmod ro 0555");
    let out = run_libra_command(&["switch", "--orphan", "fresh"], p);
    // Restore permissions before assertions so tempdir cleanup always succeeds.
    let _ = std::fs::set_permissions(p.join("ro"), std::fs::Permissions::from_mode(0o755));

    assert!(
        !out.status.success(),
        "deletion failure in read-only parent directory must fail"
    );
    assert_eq!(
        std::fs::read(&index_path).expect("read index after"),
        index_before,
        "delete failure must leave .libra/index byte-for-byte identical"
    );
}

#[test]
fn switch_issue1045_discard_changes_removes_modified() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::write(p.join("first.t"), "modified content\n").expect("modify first.t");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_cli_success(&out, "switch --discard-changes --orphan fresh");
    assert!(
        !p.join("first.t").exists(),
        "modified tracked file first.t must be removed"
    );
    let ls = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls, "ls-files");
    assert!(ls.stdout.is_empty(), "index must be empty");
}

#[cfg(unix)]
#[test]
fn switch_issue1045_discard_failure_restores_dirty_bytes() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("first.t"), "clean v1\n").expect("write first.t");
    std::fs::create_dir_all(p.join("ro")).expect("mkdir ro");
    std::fs::write(p.join("ro/z.txt"), "locked\n").expect("write ro/z.txt");
    assert_cli_success(
        &run_libra_command(&["add", "first.t", "ro/z.txt"], p),
        "add files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit",
    );

    // Dirty first.t; alphabetically `first.t` is deleted before `ro/z.txt` fails.
    let dirty_bytes = b"unsaved dirty user bytes\n";
    std::fs::write(p.join("first.t"), dirty_bytes).expect("dirty first.t");
    let index_path = p.join(".libra/index");
    let index_before = std::fs::read(&index_path).expect("read index before");

    std::fs::set_permissions(p.join("ro"), std::fs::Permissions::from_mode(0o555))
        .expect("chmod ro 0555");
    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    let _ = std::fs::set_permissions(p.join("ro"), std::fs::Permissions::from_mode(0o755));

    assert!(
        !out.status.success(),
        "mid-deletion failure must fail --discard-changes --orphan"
    );
    assert_eq!(
        std::fs::read(p.join("first.t")).expect("read restored first.t"),
        dirty_bytes,
        "mid-deletion failure must restore dirty bytes of first.t"
    );
    assert_eq!(
        std::fs::read(&index_path).expect("read index after"),
        index_before,
        "mid-deletion failure must preserve index"
    );
}

#[test]
fn switch_issue1045_dirty_without_force_refused() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::write(p.join("first.t"), "dirty change\n").expect("modify first.t");

    let out = run_libra_command(&["switch", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "dirty worktree without --discard-changes must exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("first.t")).expect("read first.t"),
        "dirty change\n"
    );
}

#[test]
fn switch_issue1045_discard_changes_keeps_untracked() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::write(p.join("first.t"), "dirty\n").expect("dirty first.t");
    std::fs::write(p.join("foo.txt"), "untracked user file\n").expect("write foo.txt");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_cli_success(&out, "switch --discard-changes --orphan fresh");
    assert!(
        p.join("foo.txt").exists(),
        "untracked file foo.txt must still exist"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo.txt")).expect("read foo.txt"),
        "untracked user file\n"
    );
    assert!(!p.join("first.t").exists());
}

#[test]
fn switch_issue1045_discard_changes_switch_main_exits_0() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::write(p.join("first.t"), "dirty\n").expect("dirty first.t");
    std::fs::write(p.join("foo.txt"), "keep untracked\n").expect("write foo.txt");

    assert_cli_success(
        &run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p),
        "switch --discard-changes --orphan fresh",
    );
    let back = run_libra_command(&["switch", "main"], p);
    assert_eq!(
        back.status.code(),
        Some(0),
        "switching back to main after --discard-changes --orphan must exit 0; stderr={}",
        String::from_utf8_lossy(&back.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("first.t")).expect("read restored first.t"),
        "initial tracked\n"
    );
    assert!(p.join("foo.txt").exists());
}

#[test]
fn switch_issue1045_recovery_record_failure_keeps_index() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::write(p.join("first.t"), "dirty bytes\n").expect("dirty first.t");
    let index_path = p.join(".libra/index");
    let index_before = std::fs::read(&index_path).expect("read index before");

    // Block creation of `.libra/switch-orphan-recovery/` by placing a regular file there.
    std::fs::write(p.join(".libra/switch-orphan-recovery"), b"blocker")
        .expect("write recovery blocker file");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert!(
        !out.status.success(),
        "recovery record write failure must fail before deleting or changing index"
    );
    assert_eq!(
        std::fs::read(&index_path).expect("read index after"),
        index_before,
        "recovery record failure must leave .libra/index byte-for-byte identical"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("first.t")).expect("read first.t"),
        "dirty bytes\n",
        "recovery record failure must not delete tracked files"
    );
}

#[test]
fn switch_issue1045_discard_changes_missing_ok() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    std::fs::remove_file(p.join("first.t")).expect("pre-remove tracked file");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(0),
        "missing tracked file must be treated as already deleted; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls, "ls-files");
    assert!(ls.stdout.is_empty());
}

// ---------------------------------------------------------------------------
// Issue #671 (I671-01): `switch --orphan <same>` stays rejected
// ---------------------------------------------------------------------------

fn setup_i671_switch_unborn_orphan_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orph"], p),
        "switch --orphan orph",
    );
    std::fs::write(p.join("f"), b"a").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
    repo
}

#[test]
fn switch_orphan_same_still_rejected_exit() {
    let repo = setup_i671_switch_unborn_orphan_fixture();
    let out = run_libra_command(&["switch", "--orphan", "orph"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn switch_orphan_same_still_rejected_code() {
    let repo = setup_i671_switch_unborn_orphan_fixture();
    let out = run_libra_command(&["switch", "--orphan", "orph"], repo.path());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn switch_orphan_same_refs_unchanged() {
    let repo = setup_i671_switch_unborn_orphan_fixture();
    let before = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
        repo.path(),
    );
    let _ = run_libra_command(&["switch", "--orphan", "orph"], repo.path());
    let after = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
        repo.path(),
    );
    assert_eq!(after.stdout, before.stdout);
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-30): `switch` `-c checkout.defaultRemote` & `checkout.guess`
// ---------------------------------------------------------------------------

struct DualRemoteSwitchFixture {
    repo: tempfile::TempDir,
    origin_commit: String,
    upstream_commit: String,
}

fn setup_cfg30_dual_remote_fixture() -> DualRemoteSwitchFixture {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Commit on distinct origin-tip branch.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "origin-tip"], p),
        "switch -c origin-tip",
    );
    std::fs::write(p.join("origin.txt"), "from origin\n").expect("write origin.txt");
    assert_cli_success(&run_libra_command(&["add", "origin.txt"], p), "add origin");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "origin commit", "--no-verify"], p),
        "commit origin",
    );
    let origin_out = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&origin_out, "rev-parse origin");
    let origin_commit = String::from_utf8_lossy(&origin_out.stdout)
        .trim()
        .to_string();

    // Commit on distinct upstream-tip branch from main.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch back to main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "upstream-tip"], p),
        "switch -c upstream-tip",
    );
    std::fs::write(p.join("upstream.txt"), "from upstream\n").expect("write upstream.txt");
    assert_cli_success(
        &run_libra_command(&["add", "upstream.txt"], p),
        "add upstream",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "upstream commit", "--no-verify"], p),
        "commit upstream",
    );
    let upstream_out = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&upstream_out, "rev-parse upstream");
    let upstream_commit = String::from_utf8_lossy(&upstream_out.stdout)
        .trim()
        .to_string();
    assert_ne!(
        origin_commit, upstream_commit,
        "dual-remote fixture must point remotes at distinct commits"
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch to main");
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "origin-tip"], p),
        "delete origin-tip",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "upstream-tip"], p),
        "delete upstream-tip",
    );

    for (remote, commit) in [("origin", &origin_commit), ("upstream", &upstream_commit)] {
        assert_cli_success(
            &run_libra_command(
                &[
                    "remote",
                    "add",
                    remote,
                    &format!("https://example.com/{remote}.git"),
                ],
                p,
            ),
            "add remote",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "update-ref",
                    &format!("refs/remotes/{remote}/feature"),
                    commit,
                ],
                p,
            ),
            "update remote tracking ref",
        );
    }

    DualRemoteSwitchFixture {
        repo,
        origin_commit,
        upstream_commit,
    }
}

#[test]
fn cfg30_override_target() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    let out = run_libra_command(
        &["-c", "checkout.defaultRemote=upstream", "switch", "feature"],
        p,
    );
    assert_cli_success(&out, "-c checkout.defaultRemote=upstream switch feature");

    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head, "rev-parse HEAD");
    let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(
        head_sha, fixture.upstream_commit,
        "switch must check out the commit belonging to the overridden remote"
    );
    assert_ne!(head_sha, fixture.origin_commit);
    assert!(p.join("upstream.txt").exists());
    assert!(!p.join("origin.txt").exists());
}

#[test]
fn cfg30_override_upstream() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    let out = run_libra_command(
        &["-c", "checkout.defaultRemote=upstream", "switch", "feature"],
        p,
    );
    assert_cli_success(&out, "-c checkout.defaultRemote=upstream switch feature");

    let remote = run_libra_command(&["config", "get", "branch.feature.remote"], p);
    assert_cli_success(&remote, "config get branch.feature.remote");
    assert_eq!(
        String::from_utf8_lossy(&remote.stdout).trim(),
        "upstream",
        "newly created branch upstream remote must match overridden defaultRemote"
    );

    let merge = run_libra_command(&["config", "get", "branch.feature.merge"], p);
    assert_cli_success(&merge, "config get branch.feature.merge");
    assert_eq!(
        String::from_utf8_lossy(&merge.stdout).trim(),
        "refs/heads/feature"
    );
}

#[test]
fn cfg30_last_wins() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    let out = run_libra_command(
        &[
            "-c",
            "checkout.defaultRemote=origin",
            "-c",
            "CHECKOUT.DEFAULTREMOTE=upstream",
            "switch",
            "feature",
        ],
        p,
    );
    assert_cli_success(&out, "repeated -c checkout.defaultRemote switch feature");

    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        fixture.upstream_commit,
        "last override must win"
    );
    let remote = run_libra_command(&["config", "get", "branch.feature.remote"], p);
    assert_cli_success(&remote, "branch.feature.remote");
    assert_eq!(String::from_utf8_lossy(&remote.stdout).trim(), "upstream");
}

#[test]
fn cfg30_no_persistence() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    // Case 1: no persisted checkout.defaultRemote -> remains absent after switch.
    let out = run_libra_command(
        &["-c", "checkout.defaultRemote=upstream", "switch", "feature"],
        p,
    );
    assert_cli_success(&out, "-c checkout.defaultRemote=upstream switch feature");
    let persisted = run_libra_command(&["config", "--local", "get", "checkout.defaultRemote"], p);
    assert!(
        !persisted.status.success(),
        "override must not persist checkout.defaultRemote into local config"
    );

    // Case 2: persisted value (`origin`) stays intact after overriding with `upstream`.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch back to main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "feature"], p),
        "delete feature",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "checkout.defaultRemote", "origin"], p),
        "persist checkout.defaultRemote=origin",
    );
    let out2 = run_libra_command(
        &["-c", "checkout.defaultRemote=upstream", "switch", "feature"],
        p,
    );
    assert_cli_success(&out2, "override over persisted defaultRemote");
    let persisted_after =
        run_libra_command(&["config", "--local", "get", "checkout.defaultRemote"], p);
    assert_cli_success(&persisted_after, "read persisted checkout.defaultRemote");
    assert_eq!(
        String::from_utf8_lossy(&persisted_after.stdout).trim(),
        "origin",
        "persisted checkout.defaultRemote must remain unchanged"
    );
}

#[test]
fn cfg30_empty_shadows() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    // Persist a valid defaultRemote first.
    assert_cli_success(
        &run_libra_command(&["config", "set", "checkout.defaultRemote", "upstream"], p),
        "persist checkout.defaultRemote=upstream",
    );

    // Present-empty override shadows the persisted remote and falls into AmbiguousGuessRemote (128).
    let out = run_libra_command(&["-c", "checkout.defaultRemote=", "switch", "feature"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "present-empty checkout.defaultRemote must fail with AmbiguousGuessRemote (128); stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("matched multiple (2) remote tracking branches"),
        "expected AmbiguousGuessRemote diagnostic, got: {stderr}"
    );
    let branches = run_libra_command(&["branch", "--list"], p);
    assert_cli_success(&branches, "branch --list");
    assert!(
        !String::from_utf8_lossy(&branches.stdout).contains("feature"),
        "ambiguous switch must not create local feature branch"
    );
}

#[test]
fn cfg30_no_guess() {
    let fixture = setup_cfg30_dual_remote_fixture();
    let p = fixture.repo.path();

    let out = run_libra_command(
        &[
            "-c",
            "checkout.defaultRemote=upstream",
            "-c",
            "checkout.guess=true",
            "switch",
            "--no-guess",
            "feature",
        ],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "--no-guess must take precedence over -c overrides; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let branches = run_libra_command(&["branch", "--list"], p);
    assert_cli_success(&branches, "branch --list");
    assert!(
        !String::from_utf8_lossy(&branches.stdout).contains("feature"),
        "--no-guess must not create feature branch"
    );
}

#[test]
fn cfg30_guess_false_disables() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head, "rev-parse HEAD");
    let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "https://example.com/origin.git"],
            p,
        ),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/guessed", &head_sha], p),
        "add remote tracking branch",
    );
    // Persist checkout.guess=true to confirm `-c checkout.guess=false` shadows it.
    assert_cli_success(
        &run_libra_command(&["config", "set", "checkout.guess", "true"], p),
        "persist checkout.guess=true",
    );

    let disabled = run_libra_command(&["-c", "checkout.guess=false", "switch", "guessed"], p);
    assert_eq!(
        disabled.status.code(),
        Some(129),
        "-c checkout.guess=false must disable DWIM guessing; stderr={}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let branches = run_libra_command(&["branch", "--list"], p);
    assert_cli_success(&branches, "branch --list");
    assert!(
        !String::from_utf8_lossy(&branches.stdout).contains("guessed"),
        "disabled guess must not create local guessed branch"
    );

    // Malformed checkout.guess override keeps existing invalid configuration error contract.
    let malformed = run_libra_command(&["-c", "checkout.guess=notabool", "switch", "guessed"], p);
    assert!(!malformed.status.success());
    let stderr = String::from_utf8_lossy(&malformed.stderr);
    assert!(
        stderr.contains("invalid checkout.guess configuration") && stderr.contains("LBR-CLI-002"),
        "malformed checkout.guess override must preserve error contract; stderr={stderr}"
    );
}

// =========================================================================
// CSR-11 / CSR-29 / CSR-14 / CSR-17 / CSR-18 / CSR-20 / CSR-30 / CSR-22
// =========================================================================

fn csr_sw_run_git(root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("spawn git")
}

fn csr_sw_init_git(root: &Path) {
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let out = csr_sw_run_git(root, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn csr_sw_worktree_snapshot(root: &Path) -> Vec<(String, String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".libra" || name_str == ".git" || name_str == ".libra-test-home" {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            let rel = path
                .strip_prefix(base)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&path)
                    .expect("read_link")
                    .to_string_lossy()
                    .into_owned()
                    .into_bytes();
                out.push((rel, "symlink".to_string(), target));
            } else if meta.is_dir() {
                out.push((rel, "dir".to_string(), Vec::new()));
                walk(base, &path, out);
            } else {
                #[cfg(unix)]
                let exec = {
                    use std::os::unix::fs::PermissionsExt;
                    (meta.permissions().mode() & 0o111) != 0
                };
                #[cfg(not(unix))]
                let exec = false;
                let kind = if exec { "file+x" } else { "file" };
                out.push((rel, kind.to_string(), fs::read(&path).expect("read file")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn csr_sw_libra_index_snapshot(root: &Path) -> Vec<String> {
    let out = run_libra_command(&["ls-files", "--stage"], root);
    assert_cli_success(&out, "libra ls-files --stage");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

fn csr_sw_git_index_snapshot(root: &Path) -> Vec<String> {
    let out = csr_sw_run_git(root, &["ls-files", "--stage"]);
    assert!(out.status.success(), "git ls-files --stage");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

#[derive(Debug, PartialEq, Eq)]
struct CsrSwitchSnapshot {
    wt: Vec<(String, String, Vec<u8>)>,
    idx: Vec<String>,
    refs: String,
    head_sym: String,
    head_oid: String,
}

fn csr_sw_snapshot(root: &Path) -> CsrSwitchSnapshot {
    let refs = String::from_utf8_lossy(&run_libra_command(&["show-ref"], root).stdout).into_owned();
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], root);
    let head_sym = if sym.status.success() {
        String::from_utf8_lossy(&sym.stdout).trim().to_string()
    } else {
        "DETACHED".to_string()
    };
    let rev = run_libra_command(&["rev-parse", "HEAD"], root);
    let head_oid = if rev.status.success() {
        String::from_utf8_lossy(&rev.stdout).trim().to_string()
    } else {
        "UNBORN".to_string()
    };
    CsrSwitchSnapshot {
        wt: csr_sw_worktree_snapshot(root),
        idx: csr_sw_libra_index_snapshot(root),
        refs,
        head_sym,
        head_oid,
    }
}

fn csr_sw_head_sym(root: &Path) -> Option<String> {
    let out = run_libra_command(&["symbolic-ref", "HEAD"], root);
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn csr_sw_rev_parse(root: &Path, spec: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], root);
    assert_cli_success(&out, &format!("libra rev-parse {spec}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// CSR-11 (V2 / AC4–AC6): `switch -f old` does not follow a leading symlink
/// when deleting tracked paths absent from the target tree.
#[cfg(unix)]
#[test]
fn force_switch_does_not_follow_leading_symlink() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        let libra_repo = tempdir().expect("csr11 switch libra tempdir");
        let git_repo = tempdir().expect("csr11 switch git tempdir");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("a.txt"), "A1\n").expect("write a1");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "add a1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        assert_cli_success(&run_libra_command(&["branch", "old"], lp), "branch old");
        fs::write(lp.join("a.txt"), "A2\n").expect("write a2");
        fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
        fs::write(lp.join("dir/f"), "F\n").expect("write dir/f");
        assert_cli_success(&run_libra_command(&["add", "a.txt", "dir/f"], lp), "add C2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
            "commit C2",
        );
        fs::rename(lp.join("dir"), lp.join("untracked")).expect("mv dir untracked");
        std::os::unix::fs::symlink("untracked", lp.join("dir")).expect("symlink dir");
        fs::write(lp.join("u.txt"), "U\n").expect("write u.txt");

        csr_sw_init_git(gp);
        fs::write(gp.join("a.txt"), "A1\n").expect("git write a1");
        assert!(csr_sw_run_git(gp, &["add", "a.txt"]).status.success());
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "C1"])
                .status
                .success()
        );
        assert!(csr_sw_run_git(gp, &["branch", "old"]).status.success());
        fs::write(gp.join("a.txt"), "A2\n").expect("git write a2");
        fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
        fs::write(gp.join("dir/f"), "F\n").expect("git write dir/f");
        assert!(
            csr_sw_run_git(gp, &["add", "a.txt", "dir/f"])
                .status
                .success()
        );
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "C2"])
                .status
                .success()
        );
        fs::rename(gp.join("dir"), gp.join("untracked")).expect("git mv dir untracked");
        std::os::unix::fs::symlink("untracked", gp.join("dir")).expect("git symlink dir");
        fs::write(gp.join("u.txt"), "U\n").expect("git write u.txt");

        let ext_before = csr_sw_worktree_snapshot(&lp.join("untracked"));
        assert!(
            csr_sw_run_git(gp, &["switch", "-f", "old"])
                .status
                .success()
        );
        let out = run_libra_command(&["switch", "-f", "old"], lp);
        assert_cli_success(&out, "AC4 libra switch -f old");

        assert_eq!(
            csr_sw_worktree_snapshot(&lp.join("untracked")),
            ext_before,
            "AC4 untracked/ must stay intact"
        );
        assert_eq!(
            csr_sw_worktree_snapshot(lp),
            csr_sw_worktree_snapshot(gp),
            "AC5 worktree must match Git"
        );
        assert_eq!(
            csr_sw_libra_index_snapshot(lp),
            csr_sw_git_index_snapshot(gp),
            "AC5 index must match Git"
        );
        assert_eq!(
            csr_sw_head_sym(lp).as_deref(),
            Some("refs/heads/old"),
            "AC6 HEAD must point to refs/heads/old"
        );
    }
}

/// CSR-29 (V2 / AC3–AC4): `switch -f t` deletes the blocking regular file `dir`,
/// restores `dir/file` and `F.t`, removes `z.txt`, and switches HEAD to `t`.
#[test]
fn force_switch_recovers_dir_and_ft() {
    let libra_repo = tempdir().expect("csr29 libra tempdir");
    let git_repo = tempdir().expect("csr29 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
    fs::write(lp.join("dir/file"), "D\n").expect("write dir/file");
    fs::write(lp.join("F.t"), "T1\n").expect("write F.t");
    assert_cli_success(
        &run_libra_command(&["add", "dir/file", "F.t"], lp),
        "add C1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );
    assert_cli_success(&run_libra_command(&["branch", "t"], lp), "branch t");
    fs::write(lp.join("z.txt"), "Z\n").expect("write z.txt");
    assert_cli_success(&run_libra_command(&["add", "z.txt"], lp), "add z.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "commit C2",
    );
    fs::remove_dir_all(lp.join("dir")).expect("rm -r dir");
    fs::write(lp.join("dir"), "X\n").expect("write file dir");
    fs::write(lp.join("F.t"), "T2\n").expect("modify F.t");

    csr_sw_init_git(gp);
    fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
    fs::write(gp.join("dir/file"), "D\n").expect("git write dir/file");
    fs::write(gp.join("F.t"), "T1\n").expect("git write F.t");
    assert!(
        csr_sw_run_git(gp, &["add", "dir/file", "F.t"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "C1"])
            .status
            .success()
    );
    assert!(csr_sw_run_git(gp, &["branch", "t"]).status.success());
    fs::write(gp.join("z.txt"), "Z\n").expect("git write z.txt");
    assert!(csr_sw_run_git(gp, &["add", "z.txt"]).status.success());
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "C2"])
            .status
            .success()
    );
    fs::remove_dir_all(gp.join("dir")).expect("git rm -r dir");
    fs::write(gp.join("dir"), "X\n").expect("git write file dir");
    fs::write(gp.join("F.t"), "T2\n").expect("git modify F.t");

    assert!(csr_sw_run_git(gp, &["switch", "-f", "t"]).status.success());
    let out = run_libra_command(&["switch", "-f", "t"], lp);
    assert_cli_success(&out, "AC3 libra switch -f t");

    assert!(!lp.join("z.txt").exists(), "AC3 z.txt must be removed");
    assert_eq!(
        csr_sw_worktree_snapshot(lp),
        csr_sw_worktree_snapshot(gp),
        "AC3 worktree must match Git"
    );
    assert_eq!(
        csr_sw_libra_index_snapshot(lp),
        csr_sw_git_index_snapshot(gp),
        "AC3 index must match Git"
    );
    assert_eq!(
        csr_sw_head_sym(lp).as_deref(),
        Some("refs/heads/t"),
        "AC4 HEAD must point to refs/heads/t"
    );
}

/// CSR-14 (V2 / AC4–AC6): `switch -f t` replaces a leading directory symlink
/// with a real directory without modifying external `<ext>` and switches HEAD.
#[cfg(unix)]
#[test]
fn force_replaces_leading_dir_symlink() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        let libra_repo = tempdir().expect("csr14 sw libra tempdir");
        let git_repo = tempdir().expect("csr14 sw git tempdir");
        let libra_ext = tempdir().expect("csr14 sw libra ext");
        let git_ext = tempdir().expect("csr14 sw git ext");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        fs::write(libra_ext.path().join("e"), "E\n").expect("write libra ext/e");
        fs::write(git_ext.path().join("e"), "E\n").expect("write git ext/e");

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
        fs::write(lp.join("dir/file"), "F\n").expect("write F");
        assert_cli_success(&run_libra_command(&["add", "dir/file"], lp), "add F");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main", "--no-verify"], lp),
            "commit main",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "t"], lp),
            "switch -c t",
        );
        fs::write(lp.join("dir/file"), "F2\n").expect("write F2");
        assert_cli_success(&run_libra_command(&["add", "dir/file"], lp), "add F2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "t", "--no-verify"], lp),
            "commit t",
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], lp), "back to main");
        fs::remove_dir_all(lp.join("dir")).expect("rm -r dir");
        std::os::unix::fs::symlink(libra_ext.path(), lp.join("dir")).expect("symlink dir");

        csr_sw_init_git(gp);
        fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
        fs::write(gp.join("dir/file"), "F\n").expect("git write F");
        assert!(csr_sw_run_git(gp, &["add", "dir/file"]).status.success());
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "main"])
                .status
                .success()
        );
        assert!(
            csr_sw_run_git(gp, &["switch", "-q", "-c", "t"])
                .status
                .success()
        );
        fs::write(gp.join("dir/file"), "F2\n").expect("git write F2");
        assert!(csr_sw_run_git(gp, &["add", "dir/file"]).status.success());
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "t"])
                .status
                .success()
        );
        assert!(
            csr_sw_run_git(gp, &["switch", "-q", "main"])
                .status
                .success()
        );
        fs::remove_dir_all(gp.join("dir")).expect("git rm -r dir");
        std::os::unix::fs::symlink(git_ext.path(), gp.join("dir")).expect("git symlink dir");

        let ext_before = csr_sw_worktree_snapshot(libra_ext.path());
        assert!(csr_sw_run_git(gp, &["switch", "-f", "t"]).status.success());
        let out = run_libra_command(&["switch", "-f", "t"], lp);
        assert_cli_success(&out, "AC4 libra switch -f t");

        assert_eq!(
            csr_sw_worktree_snapshot(lp),
            csr_sw_worktree_snapshot(gp),
            "AC4 worktree must match Git"
        );
        assert_eq!(
            csr_sw_libra_index_snapshot(lp),
            csr_sw_git_index_snapshot(gp),
            "AC4 index must match Git"
        );
        assert_eq!(
            csr_sw_worktree_snapshot(libra_ext.path()),
            ext_before,
            "AC5 external symlink target must be untouched"
        );
        assert_eq!(
            csr_sw_head_sym(lp).as_deref(),
            Some("refs/heads/t"),
            "AC6 HEAD must point to refs/heads/t"
        );
    }
}

/// CSR-17 (V2 / AC4–AC5): `switch topic` across multiple matching remotes fails
/// with `LBR-CONFLICT-002` and `'topic' matched multiple (2) remote tracking branches`.
#[test]
fn dwim_ambiguous_remote() {
    let root = tempdir().expect("csr17 sw root tempdir");
    let o1_dir = root.path().join("o1");
    let o2_dir = root.path().join("o2");
    let r_dir = root.path().join("repo");
    fs::create_dir_all(&o1_dir).expect("mkdir o1");
    fs::create_dir_all(&o2_dir).expect("mkdir o2");
    fs::create_dir_all(&r_dir).expect("mkdir repo");

    csr_sw_init_git(&o1_dir);
    assert!(
        csr_sw_run_git(&o1_dir, &["checkout", "-q", "-b", "topic"])
            .status
            .success()
    );
    fs::write(o1_dir.join("o1.txt"), "1\n").expect("write o1.txt");
    assert!(csr_sw_run_git(&o1_dir, &["add", "o1.txt"]).status.success());
    assert!(
        csr_sw_run_git(&o1_dir, &["commit", "-q", "-m", "O1"])
            .status
            .success()
    );

    csr_sw_init_git(&o2_dir);
    assert!(
        csr_sw_run_git(&o2_dir, &["checkout", "-q", "-b", "topic"])
            .status
            .success()
    );
    fs::write(o2_dir.join("o2.txt"), "2\n").expect("write o2.txt");
    assert!(csr_sw_run_git(&o2_dir, &["add", "o2.txt"]).status.success());
    assert!(
        csr_sw_run_git(&o2_dir, &["commit", "-q", "-m", "O2"])
            .status
            .success()
    );

    init_repo_via_cli(&r_dir);
    configure_identity_via_cli(&r_dir);
    fs::write(r_dir.join("topic"), "T\n").expect("write topic");
    assert_cli_success(&run_libra_command(&["add", "topic"], &r_dir), "add topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Cr", "--no-verify"], &r_dir),
        "commit Cr",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", &o1_dir.to_string_lossy()],
            &r_dir,
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "upstream", &o2_dir.to_string_lossy()],
            &r_dir,
        ),
        "remote add upstream",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &r_dir),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "upstream"], &r_dir),
        "fetch upstream",
    );
    fs::write(r_dir.join("topic"), "M\n").expect("modify topic");

    let before = csr_sw_snapshot(&r_dir);
    let out = run_libra_command(&["switch", "topic"], &r_dir);
    assert!(!out.status.success(), "AC4 switch topic must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CONFLICT-002"),
        "AC4 expected LBR-CONFLICT-002, got:\n{stderr}"
    );
    assert!(
        stderr.contains("'topic' matched multiple (2) remote tracking branches"),
        "AC5 expected count wording, got:\n{stderr}"
    );
    assert_eq!(
        csr_sw_snapshot(&r_dir),
        before,
        "AC4 state must stay unchanged"
    );
}

/// CSR-18 (V2 / AC5–AC6): conflicting staged change refuses both
/// `checkout -b nb C0` and `switch -C nb2 C0` with `LBR-CONFLICT-002` and
/// preserves full repository state without creating `nb` / `nb2`.
#[test]
fn checkout_b_and_switch_c_conflict_preserves_state() {
    let make_conflict_repo = || {
        let repo = tempdir().expect("csr18 conflict tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "topic"], p),
            "checkout -b topic",
        );
        fs::write(p.join("a.txt"), "A\n").expect("write A");
        fs::write(p.join("b.txt"), "B0\n").expect("write B0");
        assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], p), "add C0");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], p),
            "commit C0",
        );
        let c0 = csr_sw_rev_parse(p, "HEAD");
        fs::write(p.join("b.txt"), "B1\n").expect("write B1");
        assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add C1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], p),
            "commit C1",
        );
        fs::write(p.join("b.txt"), "BS\n").expect("write BS");
        assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "stage BS");
        (repo, c0)
    };

    // AC5: `checkout -b nb C0`
    {
        let (repo, c0) = make_conflict_repo();
        let p = repo.path();
        let before = csr_sw_snapshot(p);
        let out = run_libra_command(&["checkout", "-b", "nb", &c0], p);
        assert!(!out.status.success(), "AC5 checkout -b nb C0 must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC5 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_sw_snapshot(p), before, "AC5 state must stay unchanged");
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/nb"], p)
                .status
                .success(),
            "AC5 refs/heads/nb must not be created"
        );
    }

    // AC6: `switch -C nb2 C0`
    {
        let (repo, c0) = make_conflict_repo();
        let p = repo.path();
        let before = csr_sw_snapshot(p);
        let out = run_libra_command(&["switch", "-C", "nb2", &c0], p);
        assert!(!out.status.success(), "AC6 switch -C nb2 C0 must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC6 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_sw_snapshot(p), before, "AC6 state must stay unchanged");
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/nb2"], p)
                .status
                .success(),
            "AC6 refs/heads/nb2 must not be created"
        );
    }
}

fn csr20_sw_setup_pair(with_untracked_in_destdir: bool) -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr20 sw libra tempdir");
    let git_repo = tempdir().expect("csr20 sw git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("base"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base"], lp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "rd"], lp),
        "orphan rd",
    );
    assert_cli_success(&run_libra_command(&["rm", "-rf", "."], lp), "rm -rf .");
    fs::create_dir_all(lp.join("one")).expect("mkdir one");
    fs::write(lp.join("one/file"), "stuff\n").expect("write one/file");
    fs::write(lp.join("keep.txt"), "K\n").expect("write keep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "one/file", "keep.txt"], lp),
        "add Common",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Common", "--no-verify"], lp),
        "commit Common",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "one/file", "destdir"], lp),
        "mv one/file destdir",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "rd", "--no-verify"], lp),
        "commit rd",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "source-conflict", "HEAD~1"], lp),
        "checkout -b source-conflict",
    );
    assert_cli_success(&run_libra_command(&["rm", "-rf", "one"], lp), "rm -rf one");
    fs::write(lp.join("one"), "").expect("write empty one");
    fs::create_dir_all(lp.join("destdir")).expect("mkdir destdir");
    fs::write(lp.join("destdir/foo"), "").expect("write destdir/foo");
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "add -A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "source-conflict", "--no-verify"], lp),
        "commit source-conflict",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "rdb", "rd"], lp),
        "branch rdb rd",
    );
    fs::write(lp.join("keep.txt"), "KL\n").expect("edit keep.txt");
    fs::write(lp.join("n.txt"), "N\n").expect("write n.txt");
    if with_untracked_in_destdir {
        fs::write(lp.join("destdir/u.txt"), "U\n").expect("write destdir/u.txt");
    }

    csr_sw_init_git(gp);
    fs::write(gp.join("base"), "base\n").expect("git write base");
    assert!(csr_sw_run_git(gp, &["add", "base"]).status.success());
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["checkout", "-q", "--orphan", "rd"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["rm", "-rf", "-q", "."])
            .status
            .success()
    );
    fs::create_dir_all(gp.join("one")).expect("git mkdir one");
    fs::write(gp.join("one/file"), "stuff\n").expect("git write one/file");
    fs::write(gp.join("keep.txt"), "K\n").expect("git write keep.txt");
    assert!(
        csr_sw_run_git(gp, &["add", "one/file", "keep.txt"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "Common"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["mv", "one/file", "destdir"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "rd"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["checkout", "-q", "-b", "source-conflict", "HEAD~1"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["rm", "-rf", "-q", "one"])
            .status
            .success()
    );
    fs::write(gp.join("one"), "").expect("git write empty one");
    fs::create_dir_all(gp.join("destdir")).expect("git mkdir destdir");
    fs::write(gp.join("destdir/foo"), "").expect("git write destdir/foo");
    assert!(csr_sw_run_git(gp, &["add", "-A"]).status.success());
    assert!(
        csr_sw_run_git(gp, &["commit", "-q", "-m", "source-conflict"])
            .status
            .success()
    );
    assert!(
        csr_sw_run_git(gp, &["branch", "rdb", "rd"])
            .status
            .success()
    );
    fs::write(gp.join("keep.txt"), "KL\n").expect("git edit keep.txt");
    fs::write(gp.join("n.txt"), "N\n").expect("git write n.txt");
    if with_untracked_in_destdir {
        fs::write(gp.join("destdir/u.txt"), "U\n").expect("git write destdir/u.txt");
    }

    (libra_repo, git_repo)
}

/// CSR-20 (V2 / AC2, AC4, AC6): ordinary `switch rdb` replaces non-empty
/// tracked `destdir/` with file `destdir`, keeps local edits & untracked files,
/// points HEAD to `refs/heads/rdb`, and refuses with `LBR-CONFLICT-002` if
/// `destdir/` contains an untracked file.
#[test]
fn replace_non_empty_tracked_dir_with_file() {
    // AC2 & AC6
    {
        let (libra_repo, git_repo) = csr20_sw_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        assert!(csr_sw_run_git(gp, &["switch", "rdb"]).status.success());
        let out = run_libra_command(&["switch", "rdb"], lp);
        assert_cli_success(&out, "AC2 libra switch rdb");

        assert_eq!(
            csr_sw_worktree_snapshot(lp),
            csr_sw_worktree_snapshot(gp),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr_sw_libra_index_snapshot(lp),
            csr_sw_git_index_snapshot(gp),
            "AC2 index must match Git"
        );
        assert_eq!(
            csr_sw_head_sym(lp).as_deref(),
            Some("refs/heads/rdb"),
            "AC6 HEAD must point to refs/heads/rdb"
        );
    }

    // AC4: untracked file inside `destdir/` rejected with LBR-CONFLICT-002
    {
        let (libra_repo, _gr) = csr20_sw_setup_pair(true);
        let lp = libra_repo.path();
        let before = csr_sw_snapshot(lp);
        let out = run_libra_command(&["switch", "rdb"], lp);
        assert!(
            !out.status.success(),
            "AC4 switch rdb with untracked must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC4 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_sw_snapshot(lp), before, "AC4 state unchanged");
        assert_eq!(
            fs::read_to_string(lp.join("destdir/u.txt")).expect("read destdir/u.txt"),
            "U\n",
            "AC4 destdir/u.txt preserved"
        );
    }
}

/// CSR-30 (V2 / AC3–AC4, AC6): `switch -f rdb` replaces non-empty `destdir/`
/// containing untracked `destdir/u.txt` with file `destdir`, matches Git
/// worktree & index, and switches HEAD to `refs/heads/rdb`.
#[test]
fn force_replace_non_empty_dir_with_file() {
    let (libra_repo, git_repo) = csr20_sw_setup_pair(true);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert!(
        csr_sw_run_git(gp, &["switch", "-f", "rdb"])
            .status
            .success()
    );
    let out = run_libra_command(&["switch", "-f", "rdb"], lp);
    assert_cli_success(&out, "AC3 libra switch -f rdb");

    assert!(
        lp.join("destdir").is_file(),
        "AC3 destdir must be a regular file"
    );
    assert_eq!(
        fs::read_to_string(lp.join("destdir")).expect("read destdir"),
        "stuff\n",
        "AC3 destdir content"
    );
    assert_eq!(
        csr_sw_worktree_snapshot(lp),
        csr_sw_worktree_snapshot(gp),
        "AC4 worktree must match Git"
    );
    assert_eq!(
        csr_sw_libra_index_snapshot(lp),
        csr_sw_git_index_snapshot(gp),
        "AC4 index must match Git"
    );
    assert_eq!(
        csr_sw_head_sym(lp).as_deref(),
        Some("refs/heads/rdb"),
        "AC6 HEAD must point to refs/heads/rdb"
    );
}

/// CSR-22 (V1 / AC1–AC4): `switch -C topic` succeeds on a freshly initialized
/// repo with unborn HEAD, preserves index and worktree, records the first
/// commit on `topic` with no `refs/heads/main`, and keeps committed `switch -C`
/// resetting an existing branch.
#[test]
fn switch_force_create_on_unborn_head() {
    // AC1–AC3: unborn HEAD repo
    {
        let libra_repo = tempdir().expect("csr22 unborn libra tempdir");
        let git_repo = tempdir().expect("csr22 unborn git tempdir");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("a.txt"), "A\n").expect("write a.txt");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "stage a.txt");
        fs::write(lp.join("b.txt"), "B\n").expect("write b.txt");

        csr_sw_init_git(gp);
        fs::write(gp.join("a.txt"), "A\n").expect("git write a.txt");
        assert!(csr_sw_run_git(gp, &["add", "a.txt"]).status.success());
        fs::write(gp.join("b.txt"), "B\n").expect("git write b.txt");
        assert!(
            csr_sw_run_git(gp, &["switch", "-C", "topic"])
                .status
                .success(),
            "git switch -C topic on unborn HEAD"
        );

        let wt_before = csr_sw_worktree_snapshot(lp);
        let idx_before = csr_sw_libra_index_snapshot(lp);

        // AC1: exit 0
        let out = run_libra_command(&["switch", "-C", "topic"], lp);
        assert_cli_success(&out, "AC1 libra switch -C topic on unborn HEAD");

        // AC2: HEAD points to unborn refs/heads/topic, no refs/heads/* rows, wt & idx unchanged
        assert_eq!(
            csr_sw_head_sym(lp).as_deref(),
            Some("refs/heads/topic"),
            "AC2 HEAD symbolic to refs/heads/topic"
        );
        let refs_out = run_libra_command(&["show-ref"], lp);
        let refs_text = String::from_utf8_lossy(&refs_out.stdout);
        assert!(
            !refs_text.contains("refs/heads/"),
            "AC2 no refs/heads/* rows before first commit, got:\n{refs_text}"
        );
        assert_eq!(
            csr_sw_worktree_snapshot(lp),
            wt_before,
            "AC2 worktree preserved"
        );
        assert_eq!(
            csr_sw_libra_index_snapshot(lp),
            idx_before,
            "AC2 index preserved"
        );

        // AC3: first commit lands on `topic` with no `refs/heads/main`
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "AC3 commit on topic",
        );
        assert_eq!(
            csr_sw_rev_parse(lp, "refs/heads/topic"),
            csr_sw_rev_parse(lp, "HEAD"),
            "AC3 refs/heads/topic == HEAD"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/main"], lp)
                .status
                .success(),
            "AC3 refs/heads/main must not exist"
        );
    }

    // AC4: committed repo `switch -C ex HEAD~1` resets `ex` to C1 (matches Git)
    {
        let libra_repo = tempdir().expect("csr22 committed libra tempdir");
        let git_repo = tempdir().expect("csr22 committed git tempdir");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("f.txt"), "1\n").expect("write 1");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add 1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        let l_c1 = csr_sw_rev_parse(lp, "HEAD");
        fs::write(lp.join("f.txt"), "2\n").expect("write 2");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add 2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
            "commit C2",
        );
        assert_cli_success(&run_libra_command(&["branch", "ex"], lp), "branch ex");

        csr_sw_init_git(gp);
        fs::write(gp.join("f.txt"), "1\n").expect("git write 1");
        assert!(csr_sw_run_git(gp, &["add", "f.txt"]).status.success());
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "C1"])
                .status
                .success()
        );
        let g_c1 = String::from_utf8_lossy(&csr_sw_run_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        fs::write(gp.join("f.txt"), "2\n").expect("git write 2");
        assert!(csr_sw_run_git(gp, &["add", "f.txt"]).status.success());
        assert!(
            csr_sw_run_git(gp, &["commit", "-q", "-m", "C2"])
                .status
                .success()
        );
        assert!(csr_sw_run_git(gp, &["branch", "ex"]).status.success());

        assert!(
            csr_sw_run_git(gp, &["switch", "-C", "ex", "HEAD~1"])
                .status
                .success()
        );
        assert_eq!(
            String::from_utf8_lossy(&csr_sw_run_git(gp, &["rev-parse", "refs/heads/ex"]).stdout)
                .trim(),
            g_c1
        );

        let out = run_libra_command(&["switch", "-C", "ex", "HEAD~1"], lp);
        assert_cli_success(&out, "AC4 libra switch -C ex HEAD~1");
        assert_eq!(
            csr_sw_rev_parse(lp, "refs/heads/ex"),
            l_c1,
            "AC4 refs/heads/ex must equal C1"
        );
    }
}

#[cfg(unix)]
#[test]
fn switch_orphan_discard_changes_rejects_tracked_fifo_without_hanging() {
    let repo = create_issue1045_repo();
    let p = repo.path();
    let index_before = fs::read(p.join(".libra/index")).expect("read index before");

    // Replace the tracked regular file `first.t` with a FIFO (no writer open).
    fs::remove_file(p.join("first.t")).expect("remove tracked first.t");
    let fifo_path = p.join("first.t");
    let c_fifo =
        std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("cstr fifo");
    // SAFETY: `c_fifo` is a valid NUL-terminated path for creating a FIFO.
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo must succeed");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "tracked FIFO must be rejected immediately with exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(p.join(".libra/index")).expect("read index after"),
        index_before,
        "FIFO refusal must leave .libra/index unchanged"
    );
    assert_eq!(
        csr_sw_rev_parse(p, "HEAD").len(),
        40,
        "HEAD must stay on the existing commit"
    );
}

#[cfg(unix)]
#[test]
fn switch_orphan_recovery_base_dir_has_owner_only_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_issue1045_repo();
    let p = repo.path();
    fs::write(p.join("first.t"), "private dirty worktree secret\n").expect("dirty first.t");

    let out = run_libra_command(&["switch", "--discard-changes", "--orphan", "fresh"], p);
    assert_cli_success(&out, "switch --discard-changes --orphan fresh");

    let recovery_base = p.join(".libra/switch-orphan-recovery");
    let mode = fs::symlink_metadata(&recovery_base)
        .expect("stat orphan recovery base dir")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o700,
        "orphan recovery base dir must have restrictive 0o700 permissions"
    );
    let remaining: Vec<_> = fs::read_dir(&recovery_base)
        .expect("list orphan recovery base dir")
        .collect();
    assert!(
        remaining.is_empty(),
        "completed orphan switch must clean up its run recovery dir"
    );
}

/// CSR2-11 (#721 / TC-0407): `switch <name>` multi-remote DWIM honors
/// `advice.checkoutAmbiguousRemoteBranchName`, emitting lowercase `^hint: `
/// mentioning `switch --track` by default and suppressing all hint lines when
/// disabled via `-c` or persistent config while keeping `--json` valid.
#[test]
fn dwim_ambiguous_remote_advice_config_tc0407() {
    let root = tempdir().expect("csr2-11 sw root tempdir");
    let o1_dir = root.path().join("repo_a");
    let o2_dir = root.path().join("repo_b");
    let r_dir = root.path().join("repo");
    for d in [&o1_dir, &o2_dir, &r_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }

    for (dir, content) in [(&o1_dir, "a\n"), (&o2_dir, "b\n")] {
        csr_sw_init_git(dir);
        fs::write(dir.join("base.txt"), "base\n").expect("write base");
        assert!(csr_sw_run_git(dir, &["add", "base.txt"]).status.success());
        assert!(
            csr_sw_run_git(dir, &["commit", "-q", "-m", "base"])
                .status
                .success()
        );
        assert!(
            csr_sw_run_git(dir, &["checkout", "-q", "-b", "foo"])
                .status
                .success()
        );
        fs::write(dir.join("foo.txt"), content).expect("write foo");
        assert!(csr_sw_run_git(dir, &["add", "foo.txt"]).status.success());
        assert!(
            csr_sw_run_git(dir, &["commit", "-q", "-m", "foo"])
                .status
                .success()
        );
        assert!(
            csr_sw_run_git(dir, &["checkout", "-q", "main"])
                .status
                .success()
        );
    }

    init_repo_via_cli(&r_dir);
    configure_identity_via_cli(&r_dir);
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "repo_a", &o1_dir.to_string_lossy()],
            &r_dir,
        ),
        "remote add repo_a",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "repo_b", &o2_dir.to_string_lossy()],
            &r_dir,
        ),
        "remote add repo_b",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "repo_a"], &r_dir),
        "fetch repo_a",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "repo_b"], &r_dir),
        "fetch repo_b",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "main", "repo_a/main"], &r_dir),
        "checkout -b main repo_a/main",
    );

    let before = csr_sw_snapshot(&r_dir);

    let out_default = run_libra_command(&["switch", "foo"], &r_dir);
    assert!(
        !out_default.status.success(),
        "default switch foo must fail"
    );
    let stderr_default = String::from_utf8_lossy(&out_default.stderr);
    assert!(stderr_default.contains("'foo' matched multiple (2) remote tracking branches"));
    assert!(
        stderr_default
            .lines()
            .any(|line| line.starts_with("hint: ") && line.contains("switch --track")),
        "default switch must emit lowercase hint referencing 'switch --track':\n{stderr_default}"
    );
    assert_eq!(csr_sw_snapshot(&r_dir), before);

    let out_disabled = run_libra_command(
        &[
            "-c",
            "advice.checkoutAmbiguousRemoteBranchName=false",
            "switch",
            "foo",
        ],
        &r_dir,
    );
    assert!(!out_disabled.status.success());
    let stderr_disabled = String::from_utf8_lossy(&out_disabled.stderr);
    assert!(stderr_disabled.contains("'foo' matched multiple (2) remote tracking branches"));
    assert!(
        !stderr_disabled
            .lines()
            .any(|line| line.starts_with("hint: ") || line.starts_with("Hint:")),
        "advice=false must suppress all hint lines:\n{stderr_disabled}"
    );
    assert_eq!(csr_sw_snapshot(&r_dir), before);

    let out_json = run_libra_command(&["--json", "switch", "foo"], &r_dir);
    assert!(!out_json.status.success());
    assert!(out_json.stdout.is_empty());
    let json_stderr = String::from_utf8_lossy(&out_json.stderr);
    let parsed: serde_json::Value = serde_json::from_str(json_stderr.trim())
        .unwrap_or_else(|e| panic!("expected valid JSON on stderr:\n{json_stderr}\nerr={e}"));
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error_code"], "LBR-CONFLICT-002");
}

/// CSR2-12 (#723 / AC1): same-commit `switch <other>` preserves staged and
/// unstaged changes identically to Git 2.56.0.
#[test]
fn switch_same_commit_preserves_staged_and_unstaged() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");

    fs::write(p.join("tracked.txt"), "unstaged-edit\n").expect("dirty tracked.txt");
    fs::write(p.join("staged.txt"), "staged-new\n").expect("write staged.txt");
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], p),
        "stage staged.txt",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "other"], p),
        "same-commit switch other must preserve staged & unstaged edits",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout).trim(),
        "other"
    );
    assert_eq!(
        fs::read_to_string(p.join("tracked.txt")).expect("read tracked.txt"),
        "unstaged-edit\n"
    );
    let st = String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
        .into_owned();
    assert!(st.contains("A  staged.txt"), "staged.txt lost:\n{st}");
    assert!(
        st.contains(" M tracked.txt"),
        "tracked.txt edit lost:\n{st}"
    );
}

/// CSR2-13 (#724 / TC-2819 / TC-0411 / TC-0416 / TC-0417): `switch -c` honors
/// `branch.autoSetupMerge=inherit|always|true|false` and `switch <branch>` DWIM
/// resolves custom `remote.<name>.fetch` refspecs.
#[test]
fn switch_track_inherit_auto_setup_merge_and_custom_refspec_tc2819() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Seed custom fetch refspecs and tracking refs.
    for (remote, refspec, tracking_ref) in [
        (
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
            "refs/remotes/origin/main",
        ),
        (
            "repo_b",
            "+refs/heads/*:refs/remotes/other_b/*",
            "refs/remotes/other_b/baz",
        ),
        (
            "repo_c",
            "+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*",
            "refs/remotes/extra_dir/repo_c/extra_dir/spam",
        ),
        ("repo_d", "+refs/heads/*:refs/repo_d/*", "refs/repo_d/eggs"),
    ] {
        assert_cli_success(
            &run_libra_command(&["remote", "add", remote, "/nonexistent"], root),
            "remote add",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "set", &format!("remote.{remote}.fetch"), refspec],
                root,
            ),
            "set fetch refspec",
        );
        assert_cli_success(
            &run_libra_command(&["update-ref", tracking_ref, &oid], root),
            "seed tracking ref",
        );
    }

    // 1. Custom fetch refspec DWIM via `switch baz`, `switch spam`, `switch eggs`.
    for (branch_name, expected_remote) in
        [("baz", "repo_b"), ("spam", "repo_c"), ("eggs", "repo_d")]
    {
        assert_cli_success(
            &run_libra_command(&["switch", branch_name], root),
            &format!("switch {branch_name}"),
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
                .trim(),
            branch_name
        );
        let remote_cfg = run_libra_command(
            &["config", "get", &format!("branch.{branch_name}.remote")],
            root,
        );
        assert_cli_success(&remote_cfg, "config get remote");
        assert_eq!(
            String::from_utf8_lossy(&remote_cfg.stdout).trim(),
            expected_remote
        );
        let merge_cfg = run_libra_command(
            &["config", "get", &format!("branch.{branch_name}.merge")],
            root,
        );
        assert_cli_success(&merge_cfg, "config get merge");
        assert_eq!(
            String::from_utf8_lossy(&merge_cfg.stdout).trim(),
            format!("refs/heads/{branch_name}")
        );
    }

    // 2. `branch.autoSetupMerge=inherit` with `switch -c` (TC-2819):
    //    inheriting from a local branch tracking `origin/main` copies `origin` + `refs/heads/main`.
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.remote", "origin"], root),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.main.merge", "refs/heads/main"],
            root,
        ),
        "set branch.main.merge",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.autoSetupMerge", "inherit"], root),
        "set branch.autoSetupMerge=inherit",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "inherited-topic", "main"], root),
        "switch -c inherited-topic main",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.inherited-topic.remote"], root).stdout
        )
        .trim(),
        "origin"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.inherited-topic.merge"], root).stdout
        )
        .trim(),
        "refs/heads/main"
    );

    // 3. `branch.autoSetupMerge=inherit` from a remote-tracking start point (`origin/main`)
    //    warns and leaves no upstream configured, matching Git.
    let from_remote = run_libra_command(&["switch", "-c", "from-remote", "origin/main"], root);
    assert_cli_success(&from_remote, "switch -c from-remote origin/main");
    let remote_unset = run_libra_command(&["config", "get", "branch.from-remote.remote"], root);
    assert!(
        !remote_unset.status.success(),
        "branch.from-remote.remote must remain unset when inheriting from remote ref"
    );

    // 4. `branch.autoSetupMerge=always` sets direct local tracking `.` + `refs/heads/main`.
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.autoSetupMerge", "always"], root),
        "set branch.autoSetupMerge=always",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "direct-topic", "main"], root),
        "switch -c direct-topic main",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.direct-topic.remote"], root).stdout
        )
        .trim(),
        "."
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.direct-topic.merge"], root).stdout
        )
        .trim(),
        "refs/heads/main"
    );

    // 5. Explicit CLI `--track=inherit`, `--track=direct`, and `--no-track` flags
    //    override `branch.autoSetupMerge` cleanly (`TC-2819`).
    assert_cli_success(
        &run_libra_command(
            &["switch", "-c", "cli-inherit", "--track=inherit", "main"],
            root,
        ),
        "switch -c cli-inherit --track=inherit main",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.cli-inherit.remote"], root).stdout
        )
        .trim(),
        "origin"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.cli-inherit.merge"], root).stdout
        )
        .trim(),
        "refs/heads/main"
    );

    assert_cli_success(
        &run_libra_command(
            &["switch", "-c", "cli-direct", "--track=direct", "main"],
            root,
        ),
        "switch -c cli-direct --track=direct main",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.cli-direct.remote"], root).stdout
        )
        .trim(),
        "."
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "cli-notrack", "--no-track", "main"], root),
        "switch -c cli-notrack --no-track main",
    );
    let no_track_remote = run_libra_command(&["config", "get", "branch.cli-notrack.remote"], root);
    assert!(
        !no_track_remote.status.success(),
        "--no-track must leave branch.cli-notrack.remote unset"
    );
}

/// CFP-04 AC1 (`TC-0334` / `t/t2027-checkout-track.sh#5`):
/// When two remotes both advertise `trunk`, `libra switch trunk` must fail
/// with Git's ambiguous remote-tracking branch diagnostic and emit
/// `hint: .*switch --track` (not `checkout --track`).
#[test]
fn cfp04_switch_ambiguous_remote_branch_hint_uses_switch() {
    let dir = tempdir().expect("tempdir");
    let seed = dir.path().join("seed");
    let src1 = dir.path().join("src1.git");
    let src2 = dir.path().join("src2.git");
    let work = dir.path().join("work");
    fs::create_dir_all(&seed).expect("mkdir seed");
    fs::create_dir_all(&src1).expect("mkdir src1");
    fs::create_dir_all(&src2).expect("mkdir src2");
    fs::create_dir_all(&work).expect("mkdir work");

    init_repo_via_cli(&seed);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Switch Test"], &seed),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "switch@example.com"], &seed),
        "user.email",
    );
    fs::write(seed.join("f.txt"), "one\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &seed), "add f.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], &seed),
        "commit one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "one"], &seed),
        "create branch one",
    );

    assert_cli_success(
        &run_libra_command(&["init", "--bare", src1.to_str().unwrap()], dir.path()),
        "init bare src1",
    );
    assert_cli_success(
        &run_libra_command(&["init", "--bare", src2.to_str().unwrap()], dir.path()),
        "init bare src2",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", src1.to_str().unwrap(), "one:refs/heads/trunk"],
            &seed,
        ),
        "push src1 trunk",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", src2.to_str().unwrap(), "one:refs/heads/trunk"],
            &seed,
        ),
        "push src2 trunk",
    );

    init_repo_via_cli(&work);
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "-f", "r1", src1.to_str().unwrap()],
            &work,
        ),
        "remote add -f r1",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "-f", "r2", src2.to_str().unwrap()],
            &work,
        ),
        "remote add -f r2",
    );

    let out = run_libra_command(&["switch", "trunk"], &work);
    assert!(!out.status.success(), "ambiguous switch trunk must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("matched multiple") && stderr.contains("switch --track"),
        "expected ambiguous switch --track hint, got:\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("hint:") && line.contains("switch --track")),
        "expected 'hint: .*switch --track' line, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("checkout --track"),
        "switch must not suggest 'checkout --track':\n{stderr}"
    );
}

#[test]
fn switch_force_create_preserves_destination_policy_1257() {
    for (key, description) in [("protect", "protected"), ("archive", "archived")] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "target"], p),
            "create switch target",
        );
        let old = run_libra_command(&["rev-parse", "target"], p);
        assert_cli_success(&old, "original target tip");
        std::fs::write(p.join("tracked.txt"), "new tip\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "tracked.txt"], p),
            "stage new tip",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "new tip", "--no-verify"], p),
            "advance main",
        );
        assert_cli_success(
            &run_libra_command(&["metadata", "set", key, "true", "--branch", "target"], p),
            "set policy",
        );
        let before = std::fs::read(p.join(".libra/index")).unwrap();
        let result = run_libra_command(&["switch", "-C", "target", "main"], p);
        assert!(!result.status.success(), "reset {description} target");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(description),
            "{result:?}"
        );
        assert_eq!(
            run_libra_command(&["rev-parse", "target"], p).stdout,
            old.stdout
        );
        assert_eq!(
            run_libra_command(&["branch", "--show-current"], p).stdout,
            b"main\n"
        );
        assert_eq!(std::fs::read(p.join(".libra/index")).unwrap(), before);
        assert_eq!(std::fs::read(p.join("tracked.txt")).unwrap(), b"new tip\n");
    }
}
