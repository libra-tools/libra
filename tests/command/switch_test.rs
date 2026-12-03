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
        stderr.contains("matched multiple remote-tracking branches"),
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
            track: false,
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
            track: false,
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
            track: false,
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
        track: true,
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
        track: false,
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
        track: false,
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
        let (temp, tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let repo = temp.path().join("repo");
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
        stderr.contains("matched multiple remote-tracking branches"),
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
