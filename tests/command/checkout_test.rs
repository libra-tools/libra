//! Tests checkout behavior for switching branches and creating new ones via restore logic.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use colored::Colorize;
use libra::{
    command::{
        add::{self, AddArgs},
        branch,
        checkout::{check_branch, get_current_branch, switch_branch},
        commit, init,
        restore::{self, RestoreArgs},
    },
    internal::{config::ConfigKv, head::Head},
    utils::{output::OutputConfig, test, util},
};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

async fn configure_identity_for_test() {
    ConfigKv::set("user.name", "Checkout Test User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "checkout-test@example.com", false)
        .await
        .unwrap();
}
async fn test_check_branch() {
    println!("\n\x1b[1mTest check_branch function.\x1b[0m");

    // For non-existent branches, it should return Err
    assert!(check_branch("non_existent_branch").await.is_err());
    // For the current branch, it should return Ok(None)
    assert_eq!(
        check_branch(&get_current_branch().await.unwrap_or("main".to_string()))
            .await
            .unwrap(),
        None
    );
    // For other existing branches, it should return Ok(Some(false))
    assert_eq!(check_branch("new_branch_01").await.unwrap(), Some(false));
}

async fn test_switch_branch() {
    println!("\n\x1b[1mTest switch_branch function.\x1b[0m");

    let show_all_branches = async || {
        // Use the list_branches function of the branch module to list all current local branches
        let _ = branch::list_branches(branch::BranchListMode::Local, &[], &[]).await;
        println!(
            "Current branch is '{}'.",
            get_current_branch()
                .await
                .unwrap_or("Get_current_branch_failed".to_string())
                .green()
        );
    };

    // Switch to the new branch and back
    show_all_branches().await;
    switch_branch("new_branch_01").await.unwrap();
    show_all_branches().await;
    switch_branch("new_branch_02").await.unwrap();
    show_all_branches().await;
    switch_branch("main").await.unwrap();
    show_all_branches().await;
}

#[tokio::test]
#[serial(cwd)]
/// Tests branch creation, switching and validation functionality in the checkout module.
/// Verifies proper branch management and HEAD reference updates when switching between branches.
async fn test_checkout_module_functions() {
    println!("\n\x1b[1mTest checkout module functions.\x1b[0m");

    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let init_args = init::InitArgs {
        bare: false,
        initial_branch: Some("main".to_string()),
        template: None,
        repo_directory: temp_path.path().to_str().unwrap().to_string(),
        quiet: false,
        shared: None,
        object_format: None,
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    };

    init::init(init_args)
        .await
        .expect("Error initializing repository");
    configure_identity_for_test().await;

    // Initialize the main branch by creating an empty commit
    let commit_args = commit::CommitArgs {
        message: Some("An empty initial commit".to_string()),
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
    commit::execute_safe(commit_args, &OutputConfig::default())
        .await
        .expect("initial commit should succeed");

    // Create tow new branch
    branch::create_branch(String::from("new_branch_01"), get_current_branch().await).await;
    branch::create_branch(String::from("new_branch_02"), get_current_branch().await).await;

    // Test the checkout module funsctions
    test_check_branch().await;
    test_switch_branch().await;
}

#[tokio::test]
#[serial(cwd)]
/// Same branch workflow but in a SHA-256 repository; verifies commit id length matches hash kind.
async fn test_checkout_module_functions_sha256() {
    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let init_args = init::InitArgs {
        bare: false,
        initial_branch: Some("main".to_string()),
        template: None,
        repo_directory: temp_path.path().to_str().unwrap().to_string(),
        quiet: false,
        shared: None,
        object_format: Some("sha256".to_string()),
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    };

    init::init(init_args)
        .await
        .expect("Error initializing repository");
    configure_identity_for_test().await;

    let commit_args = commit::CommitArgs {
        message: Some("An empty initial commit".to_string()),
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
    commit::execute_safe(commit_args, &OutputConfig::default())
        .await
        .expect("initial commit should succeed");

    // Ensure HEAD commit uses SHA-256 (64 hex chars)
    let head_commit = Head::current_commit().await.expect("HEAD missing");
    assert_eq!(head_commit.to_string().len(), 64);

    branch::create_branch(String::from("new_branch_01"), get_current_branch().await).await;
    branch::create_branch(String::from("new_branch_02"), get_current_branch().await).await;

    // Reuse existing helpers; they should work under SHA-256 as well.
    test_check_branch().await;
    test_switch_branch().await;
}

#[tokio::test]
#[serial(cwd)]
/// In a SHA-256 repo, attempting to restore with a SHA-1 length hash should not change the worktree.
async fn checkout_restore_rejects_sha1_hash_in_sha256_repo() {
    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    init::init(init::InitArgs {
        bare: false,
        initial_branch: Some("main".to_string()),
        template: None,
        repo_directory: temp_path.path().to_str().unwrap().to_string(),
        quiet: true,
        shared: None,
        object_format: Some("sha256".to_string()),
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    })
    .await
    .unwrap();
    configure_identity_for_test().await;

    // create and commit a file
    test::ensure_file("foo.txt", Some("v1"));
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["foo.txt".into()],
            all: false,
            update: false,
            refresh: false,
            force: false,
            verbose: false,
            dry_run: false,
            ignore_errors: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &OutputConfig::default(),
    )
    .await
    .expect("add should succeed");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("init".into()),
            file: None,
            allow_empty: false,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: true,
            no_verify: false,
            author: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("commit should succeed");

    // modify the file
    test::ensure_file("foo.txt", Some("v2"));

    // try to restore using a SHA-1 length hash in a SHA-256 repo; should no-op
    let _ = restore::execute_safe(
        RestoreArgs {
            overlay: false,
            no_overlay: false,
            ours: false,
            theirs: false,
            ignore_unmerged: false,
            merge: false,
            conflict: None,
            worktree: true,
            staged: true,
            source: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
            pathspec: vec![util::working_dir_string()],
            pathspec_from_file: None,
            pathspec_file_nul: false,
            no_progress: false,
        },
        &OutputConfig::default(),
    )
    .await;

    let content = std::fs::read_to_string(util::working_dir().join("foo.txt")).unwrap();
    assert_eq!(content, "v2", "invalid hash should not restore file");
}

/// Verifies that `checkout -b` returns a [`CliError`] when the worktree has
/// uncommitted staged changes that would be overwritten.
#[tokio::test]
#[serial(cwd)]
async fn test_checkout_new_branch_with_dirty_worktree_returns_error() {
    use clap::Parser;
    use libra::{
        command::{
            add::{self, AddArgs},
            checkout::{self, CheckoutArgs},
            commit,
        },
        internal::config::ConfigKv,
        utils::test::{self, ChangeDirGuard},
    };

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    ConfigKv::set("user.name", "Checkout Tester", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "checkout@test.com", false)
        .await
        .unwrap();

    // Create initial commit so HEAD exists
    test::ensure_file("base.txt", Some("base"));
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["base.txt".into()],
            all: false,
            update: false,
            refresh: false,
            verbose: false,
            force: false,
            dry_run: false,
            ignore_errors: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &OutputConfig::default(),
    )
    .await
    .expect("add should succeed");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("initial".into()),
            file: None,
            allow_empty: false,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("initial commit should succeed");

    // Stage a change without committing — working tree is "dirty"
    test::ensure_file("dirty.txt", Some("uncommitted"));
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["dirty.txt".into()],
            all: false,
            update: false,
            refresh: false,
            verbose: false,
            force: false,
            dry_run: false,
            ignore_errors: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &OutputConfig::default(),
    )
    .await
    .expect("add dirty file should succeed");

    let result = checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "-b", "new"]).unwrap(),
        &OutputConfig::default(),
    )
    .await;
    assert!(
        result.is_err(),
        "checkout should fail when worktree is dirty"
    );
    let err = result.unwrap_err();
    assert!(
        err.message().contains("local changes"),
        "error should mention local changes, got: {}",
        err.message()
    );
}

/// Checking out the current branch should be a no-op even when the worktree
/// is dirty (Git prints "Already on ...").
#[tokio::test]
#[serial(cwd)]
async fn test_checkout_current_branch_with_dirty_worktree_succeeds() {
    use clap::Parser;
    use libra::{
        command::{
            add::{self, AddArgs},
            checkout::{self, CheckoutArgs},
            commit,
        },
        internal::config::ConfigKv,
        utils::test::{self, ChangeDirGuard},
    };

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    ConfigKv::set("user.name", "Checkout Tester", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "checkout@test.com", false)
        .await
        .unwrap();

    test::ensure_file("base.txt", Some("base"));
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["base.txt".into()],
            all: false,
            update: false,
            refresh: false,
            verbose: false,
            force: false,
            dry_run: false,
            ignore_errors: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &OutputConfig::default(),
    )
    .await
    .expect("add should succeed");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("initial".into()),
            file: None,
            allow_empty: false,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("initial commit should succeed");

    // Dirty the worktree with unstaged content.
    test::ensure_file("base.txt", Some("base\nlocal change"));

    let current = get_current_branch()
        .await
        .expect("current branch should be present");
    let args = CheckoutArgs::try_parse_from(["checkout", current.as_str()]).unwrap();
    let result = checkout::execute_safe(args, &OutputConfig::default()).await;
    assert!(
        result.is_ok(),
        "checkout current branch should not fail on dirty worktree"
    );

    let after = get_current_branch()
        .await
        .expect("current branch should still be present");
    assert_eq!(after, current, "branch should remain unchanged");
    let content = std::fs::read_to_string("base.txt").unwrap();
    assert_eq!(content, "base\nlocal change");
}

/// Switching to another branch should keep checkout-specific dirty-worktree
/// wording even when the worktree has only unstaged changes.
#[tokio::test]
#[serial(cwd)]
async fn test_checkout_existing_branch_with_unstaged_dirty_worktree_returns_error() {
    use clap::Parser;
    use libra::{
        command::{
            add::{self, AddArgs},
            checkout::{self, CheckoutArgs},
            commit,
        },
        internal::config::ConfigKv,
        utils::test::{self, ChangeDirGuard},
    };

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    ConfigKv::set("user.name", "Checkout Tester", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "checkout@test.com", false)
        .await
        .unwrap();

    test::ensure_file("base.txt", Some("base"));
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["base.txt".into()],
            all: false,
            update: false,
            refresh: false,
            verbose: false,
            force: false,
            dry_run: false,
            ignore_errors: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        },
        &OutputConfig::default(),
    )
    .await
    .expect("add should succeed");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("initial".into()),
            file: None,
            allow_empty: false,
            conventional: false,
            no_edit: false,
            amend: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("initial commit should succeed");

    branch::create_branch(String::from("other"), get_current_branch().await).await;

    test::ensure_file("base.txt", Some("base\nlocal change"));

    let result = checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "other"]).unwrap(),
        &OutputConfig::default(),
    )
    .await;
    if let Ok(()) = result {
        panic!("checkout should fail when unstaged changes would be overwritten");
    }
    let err = result.unwrap_err();
    assert!(
        err.message()
            .contains("local changes would be overwritten by checkout"),
        "error should preserve checkout dirty-worktree wording, got: {}",
        err.message()
    );
}

#[test]
fn test_checkout_existing_branch_with_conflicting_untracked_file_returns_error() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_cli_error_stderr,
        run_libra_command,
    };

    let repo = create_committed_repo_via_cli();

    let create = run_libra_command(&["switch", "-c", "other"], repo.path());
    assert_cli_success(&create, "switch -c other");

    std::fs::write(repo.path().join("conflict.txt"), "tracked on other\n").unwrap();
    let add = run_libra_command(&["add", "conflict.txt"], repo.path());
    assert_cli_success(&add, "add conflict.txt on other");
    let commit = run_libra_command(
        &["commit", "-m", "other adds conflict", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit conflict.txt on other");

    let back = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&back, "switch main");

    std::fs::write(repo.path().join("conflict.txt"), "local untracked\n").unwrap();

    let output = run_libra_command(&["checkout", "other"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        report
            .message
            .contains("local changes would be overwritten by checkout"),
        "error should preserve checkout wording, got: {}",
        report.message
    );

    let content = std::fs::read_to_string(repo.path().join("conflict.txt")).unwrap();
    assert_eq!(content, "local untracked\n");
}

#[test]
fn test_checkout_force_discards_dirty_tracked_changes() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();

    // Track f.txt on main.
    std::fs::write(repo.path().join("f.txt"), "orig\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], repo.path()),
        "add f.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add f", "--no-verify"], repo.path()),
        "commit f",
    );

    // On `other`, change f.txt to a different committed content.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], repo.path()),
        "switch -c other",
    );
    std::fs::write(repo.path().join("f.txt"), "other-version\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], repo.path()),
        "add f.txt on other",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change f", "--no-verify"], repo.path()),
        "commit f on other",
    );

    // Back on main, leave an uncommitted local modification to the tracked file.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    std::fs::write(repo.path().join("f.txt"), "dirty local\n").unwrap();

    // Plain checkout refuses; -f discards the local change and switches.
    let blocked = run_libra_command(&["checkout", "other"], repo.path());
    assert_ne!(
        blocked.status.code(),
        Some(0),
        "plain checkout should refuse to overwrite dirty tracked file"
    );

    let forced = run_libra_command(&["checkout", "-f", "other"], repo.path());
    assert_cli_success(&forced, "checkout -f other");
    let content = std::fs::read_to_string(repo.path().join("f.txt")).unwrap();
    assert_eq!(
        content, "other-version\n",
        "-f should adopt the target branch's tracked content, discarding local edits"
    );
}

#[test]
fn test_checkout_force_still_refuses_untracked_overwrite() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], repo.path()),
        "switch -c other",
    );
    std::fs::write(repo.path().join("conflict.txt"), "tracked on other\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], repo.path()),
        "add conflict.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "other adds conflict", "--no-verify"],
            repo.path(),
        ),
        "commit conflict.txt",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );

    // An untracked file on main that the target branch tracks.
    std::fs::write(repo.path().join("conflict.txt"), "local untracked\n").unwrap();

    // -f discards tracked-file changes but must NOT clobber untracked files.
    let output = run_libra_command(&["checkout", "-f", "other"], repo.path());
    assert_ne!(
        output.status.code(),
        Some(0),
        "checkout -f must still refuse to overwrite an untracked file"
    );
    let content = std::fs::read_to_string(repo.path().join("conflict.txt")).unwrap();
    assert_eq!(
        content, "local untracked\n",
        "untracked file must be preserved under -f (no silent data loss)"
    );
}

#[test]
fn test_checkout_json_show_current_branch() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout"], repo.path());
    assert_cli_success(&output, "json checkout show current");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "show-current");
    assert_eq!(json["data"]["branch"], "main");
    assert_eq!(json["data"]["detached"], false);
    assert_eq!(json["data"]["switched"], false);
    assert!(json["data"]["commit"].as_str().unwrap_or_default().len() >= 7);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_json_switch_existing_branch() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();
    let branch = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch, "branch feature");

    let output = run_libra_command(&["--json", "checkout", "feature"], repo.path());
    assert_cli_success(&output, "json checkout feature");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "switch");
    assert_eq!(json["data"]["previous_branch"], "main");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["switched"], true);
    assert_eq!(json["data"]["created"], false);
    assert_eq!(json["data"]["pulled"], false);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_json_current_branch_reports_already_on() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "main"], repo.path());
    assert_cli_success(&output, "json checkout main");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "already-on");
    assert_eq!(json["data"]["branch"], "main");
    assert_eq!(json["data"]["already_on"], true);
    assert_eq!(json["data"]["switched"], false);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_json_create_branch() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "-b", "feature"], repo.path());
    assert_cli_success(&output, "json checkout -b feature");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "create");
    assert_eq!(json["data"]["previous_branch"], "main");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["switched"], true);
    assert_eq!(json["data"]["created"], true);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_separator_path_restores_worktree_from_index() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let branch = run_libra_command(&["branch", "tracked.txt"], repo.path());
    assert_cli_success(&branch, "branch tracked.txt");

    std::fs::write(repo.path().join("tracked.txt"), "worktree edit\n").unwrap();

    let output = run_libra_command(&["checkout", "--", "tracked.txt"], repo.path());
    assert_cli_success(&output, "checkout -- tracked.txt");

    let content = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    assert_eq!(content, "tracked\n");

    let branch = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&branch, "branch --show-current");
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "main");
}

#[test]
fn test_checkout_plain_name_stays_branch_mode_when_file_matches_branch() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let branch = run_libra_command(&["branch", "tracked.txt"], repo.path());
    assert_cli_success(&branch, "branch tracked.txt");

    let output = run_libra_command(&["checkout", "tracked.txt"], repo.path());
    assert_cli_success(&output, "checkout tracked.txt");

    let branch = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&branch, "branch --show-current");
    assert_eq!(
        String::from_utf8_lossy(&branch.stdout).trim(),
        "tracked.txt"
    );
}

#[test]
fn test_checkout_json_treeish_separator_path_restores_index_and_worktree() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "staged edit\n").unwrap();
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add staged edit");
    std::fs::write(repo.path().join("tracked.txt"), "worktree edit\n").unwrap();

    let output = run_libra_command(
        &["--json", "checkout", "HEAD", "--", "tracked.txt"],
        repo.path(),
    );
    assert_cli_success(&output, "json checkout HEAD -- tracked.txt");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "restore-paths");
    assert_eq!(json["data"]["switched"], false);
    assert_eq!(json["data"]["restore"]["source"], "HEAD");
    assert_eq!(json["data"]["restore"]["worktree"], true);
    assert_eq!(json["data"]["restore"]["staged"], true);
    assert_eq!(json["data"]["restore"]["restored_files"][0], "tracked.txt");
    assert!(output.stderr.is_empty());

    let content = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    assert_eq!(content, "tracked\n");

    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "checkout HEAD -- path should leave index and worktree clean, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn test_checkout_machine_separator_path_outputs_single_json_line() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "worktree edit\n").unwrap();

    let output = run_libra_command(&["--machine", "checkout", "--", "tracked.txt"], repo.path());
    assert_cli_success(&output, "machine checkout -- tracked.txt");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "restore-paths");
    assert_eq!(json["data"]["restore"]["source"], serde_json::Value::Null);
    assert_eq!(json["data"]["restore"]["worktree"], true);
    assert_eq!(json["data"]["restore"]["staged"], false);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_machine_outputs_single_json_line() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let branch = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch, "branch feature");

    let output = run_libra_command(&["--machine", "checkout", "feature"], repo.path());
    assert_cli_success(&output, "machine checkout feature");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(json["command"], "checkout");
    assert_eq!(json["data"]["action"], "switch");
    assert_eq!(json["data"]["branch"], "feature");
    assert!(output.stderr.is_empty());
}

#[test]
fn test_checkout_detached_head_by_commit() {
    let repo = create_committed_repo_via_cli();

    let head_output = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_output, "rev-parse HEAD");
    let head_hash = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_string();

    let output = run_libra_command(&["--json", "checkout", &head_hash], repo.path());
    assert_cli_success(&output, "checkout commit should detach HEAD");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["action"], "detach");
    assert_eq!(json["data"]["detached"], true);

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let current_head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(current_head, head_hash);
}

#[test]
fn test_checkout_force_new_branch_resets_existing() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["checkout", "-b", "feature"], repo.path());
    assert_cli_success(&output, "checkout -b feature should succeed");

    let output = run_libra_command(&["checkout", "main"], repo.path());
    assert_cli_success(&output, "checkout main should succeed");

    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    let output = run_libra_command(&["add", "second.txt"], repo.path());
    assert_cli_success(&output, "add second.txt");
    let output = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&output, "commit second");

    let head_output = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let head_hash = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_string();

    let output = run_libra_command(&["checkout", "-B", "feature"], repo.path());
    assert_cli_success(&output, "checkout -B feature should succeed");

    let feature_output = run_libra_command(&["rev-parse", "feature"], repo.path());
    let feature_hash = String::from_utf8_lossy(&feature_output.stdout)
        .trim()
        .to_string();
    assert_eq!(feature_hash, head_hash);
}

#[test]
fn test_checkout_json_missing_branch_reports_invalid_target() {
    use super::{create_committed_repo_via_cli, parse_cli_error_stderr, run_libra_command};

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "missing"], repo.path());

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn test_checkout_json_reserved_branch_reports_invalid_target() {
    use super::{create_committed_repo_via_cli, parse_cli_error_stderr, run_libra_command};

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "intent"], repo.path());

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(report.message.contains("checking out 'intent' branch"));
}

/// opencode.md OC-Phase 3 acceptance criterion 5 requires that
/// `checkout` refuse to route user work onto `traces`, the same
/// way it already refuses `intent`. The branch is reserved for the
/// external-agent capture subsystem (CEX-EntireIO) and any user-driven
/// checkout that lands on it would let `restore` / `reset` rewind
/// working state to AI-managed commits.
#[test]
fn test_checkout_traces_branch_reports_invalid_target() {
    use super::{create_committed_repo_via_cli, parse_cli_error_stderr, run_libra_command};

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "traces"], repo.path());

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report.message.contains("'traces'"),
        "error message must name the traces branch verbatim, got: {}",
        report.message,
    );
}

/// Counterpart that exercises the create-new-branch path: `checkout -b
/// traces` must fail, otherwise a user (or stray AI agent) could
/// clobber the reserved capture ref by creating a same-named local
/// branch and pushing it.
#[test]
fn test_checkout_create_traces_branch_is_blocked() {
    use super::{create_committed_repo_via_cli, parse_cli_error_stderr, run_libra_command};

    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "checkout", "-b", "traces"], repo.path());

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report.message.contains("'traces'"),
        "error message must name the traces branch verbatim, got: {}",
        report.message,
    );
}

#[test]
fn test_checkout_detach_at_branch_commit() {
    use super::{create_committed_repo_via_cli, parse_json_stdout, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `checkout --detach main` detaches HEAD at main's commit instead of
    // switching to the branch (HEAD is already on main here).
    let out = run_libra_command(&["--json", "checkout", "--detach", "main"], p);
    assert!(
        out.status.success(),
        "checkout --detach: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["action"], "detach", "action is detach: {json}");
    assert_eq!(json["data"]["detached"], true, "HEAD is detached: {json}");

    // HEAD is now detached, not on a branch.
    let cur = run_libra_command(&["branch", "--show-current"], p);
    let cur_out = String::from_utf8_lossy(&cur.stdout);
    assert!(
        cur_out.contains("detached"),
        "HEAD should be detached, got: {cur_out:?}"
    );
}

#[test]
fn checkout_track_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature",
    );

    // `-t`/`--track` is accepted; for a local branch it is a no-op (Libra always
    // configures tracking for remote-tracking checkouts via DWIM).
    let short = run_libra_command(&["checkout", "-t", "feature"], p);
    assert_cli_success(&short, "checkout -t feature");
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        String::from_utf8_lossy(&cur.stdout).contains("feature"),
        "checkout -t switched to feature"
    );

    let long = run_libra_command(&["checkout", "--track", "main"], p);
    assert_cli_success(&long, "checkout --track main");
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        String::from_utf8_lossy(&cur.stdout).contains("main"),
        "checkout --track switched to main"
    );
}

#[test]
fn test_checkout_ignore_other_worktrees_is_accepted_noop() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature",
    );

    // `--ignore-other-worktrees` is accepted and, in a SINGLE-worktree repo, a
    // no-op: there is no other worktree that could have `feature` checked out,
    // so the same-branch guard never fires and the checkout proceeds. (Part C
    // W0: in a MULTI-worktree repo the flag does NOT bypass the guard — Libra
    // never allows the same branch checked out twice; see the isolation tests.)
    let output = run_libra_command(&["checkout", "--ignore-other-worktrees", "feature"], p);
    assert_cli_success(&output, "checkout --ignore-other-worktrees feature");
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        String::from_utf8_lossy(&current.stdout).contains("feature"),
        "checkout switched to feature"
    );
}

#[test]
fn test_checkout_no_progress_is_accepted_noop() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature",
    );

    // `--no-progress` is accepted and a no-op: Libra's checkout never renders a
    // progress meter, so the checkout proceeds normally.
    let output = run_libra_command(&["checkout", "--no-progress", "feature"], p);
    assert_cli_success(&output, "checkout --no-progress feature");
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        String::from_utf8_lossy(&current.stdout).contains("feature"),
        "checkout switched to feature"
    );
}

#[test]
fn test_checkout_no_overlay_is_accepted_noop() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature",
    );

    // CSR-03: Git rejects `--no-overlay` when switching branches (it is only
    // valid for path-checkout mode).
    let output = run_libra_command(&["checkout", "--no-overlay", "feature"], p);
    assert!(
        !output.status.success(),
        "checkout --no-overlay <branch> must be rejected"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Error-Code: LBR-CLI-002"),
        "expected LBR-CLI-002, got stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert!(
        !String::from_utf8_lossy(&current.stdout).contains("feature"),
        "rejected checkout must not switch to feature"
    );
}

#[test]
fn test_checkout_literal_pathspecs_global() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join("*.txt"), "star\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "x.txt", "*.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    std::fs::write(p.join("x.txt"), "x2\n").unwrap();
    std::fs::write(p.join("*.txt"), "star2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "checkout", "--", "*.txt"], p),
        "checkout literal",
    );
    assert_eq!(std::fs::read_to_string(p.join("*.txt")).unwrap(), "star\n");
    assert_eq!(std::fs::read_to_string(p.join("x.txt")).unwrap(), "x2\n");
}

/// M-DETACH D1, D4 (checkout), D5, D6, D7: bare `checkout --detach` is not a
/// current-branch no-op; dirty files are kept; unborn HEAD is refused.
#[test]
fn test_checkout_bare_detach_is_not_a_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "dirty\n").expect("dirty");

    let d1 = run_libra_command(&["checkout", "--detach"], p);
    assert_cli_success(&d1, "D1 checkout --detach");
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert!(!symbolic.status.success(), "D1 symbolic-ref HEAD must fail");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).expect("read dirty"),
        "dirty\n",
        "D5 keeps uncommitted edits"
    );
    let d1_json = run_libra_command(&["--json", "checkout", "--detach"], p);
    assert_cli_success(&d1_json, "D6 checkout --json --detach");
    let parsed = parse_json_stdout(&d1_json);
    assert_eq!(parsed["data"]["detached"], true);
    let status = run_libra_command(&["status"], p);
    assert_cli_success(&status, "D7 status after D1");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("HEAD detached at"),
        "D7: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    let unborn = tempdir().expect("unborn");
    init_repo_via_cli(unborn.path());
    let before = run_libra_command(&["symbolic-ref", "HEAD"], unborn.path());
    assert_cli_success(&before, "unborn symbolic-ref");
    let before_out = String::from_utf8_lossy(&before.stdout).into_owned();
    let d4 = run_libra_command(&["checkout", "--detach"], unborn.path());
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

/// FM-01 (M-MAT T4): `checkout -- <path>` materializes a deleted 100755 entry
/// with its execute bit.
#[cfg(unix)]
#[test]
fn test_checkout_restores_entry_mode() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("failed to create repository root");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    let script = repo_path.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "stage script",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "executable", "--no-verify"], repo_path),
        "commit script",
    );
    std::fs::remove_file(&script).expect("remove script");

    assert_cli_success(
        &run_libra_command(&["checkout", "--", "run.sh"], repo_path),
        "checkout -- run.sh",
    );
    assert_eq!(
        std::fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "checkout must restore the execute bit"
    );
}

/// Issue #464 companion fix: a bare remote start point must resolve through the
/// cached remote HEAD (`refs/remotes/<remote>/HEAD`), and `checkout -b` from a
/// remote-tracking start point must configure upstream tracking like Git's
/// default `branch.autoSetupMerge`.
#[tokio::test]
#[serial(cwd, env)]
async fn checkout_b_resolves_bare_remote_start_point_and_sets_tracking() {
    let temp = tempdir().unwrap();
    let repo_dir = temp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    test::setup_clean_testing_env_in(&repo_dir);
    let _guard = test::ChangeDirGuard::new(&repo_dir);
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], &repo_dir),
        "init repo",
    );
    configure_identity_via_cli(&repo_dir);

    std::fs::write("tracked.txt", "tracked\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &repo_dir),
        "stage tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo_dir),
        "commit base",
    );

    let head = Head::current_commit()
        .await
        .expect("expected committed HEAD");
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_write,
    };

    // Cached remote HEAD (symbolic row) and the fully-qualified tracking branch,
    // exactly the shape clone writes.
    let store = open_git_store_read_write(&repo_dir.join(".libra"))
        .await
        .expect("open git store");
    store
        .update_ref_cas(
            &RefKey::RemoteHead {
                remote: "origin".to_string(),
            },
            None,
            Some(&RefTarget::Symbolic("main".to_string())),
            &[],
        )
        .await
        .expect("failed to insert cached remote HEAD");
    store
        .update_ref_cas(
            &RefKey::RemoteBranch {
                remote: "origin".to_string(),
                name: "refs/remotes/origin/main".to_string(),
            },
            None,
            Some(&RefTarget::Direct(head.to_string())),
            &[],
        )
        .await
        .expect("failed to insert tracking branch");
    ConfigKv::set("remote.origin.url", "https://example.com/repo.git", false)
        .await
        .unwrap();

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic", "origin"], &repo_dir),
        "checkout -b topic origin",
    );

    assert!(matches!(Head::current().await, Head::Branch(name) if name == "topic"));
    assert_eq!(
        ConfigKv::get("branch.topic.remote")
            .await
            .unwrap()
            .map(|entry| entry.value),
        Some("origin".to_string())
    );
    assert_eq!(
        ConfigKv::get("branch.topic.merge")
            .await
            .unwrap()
            .map(|entry| entry.value),
        Some("refs/heads/main".to_string())
    );
}

/// ADR-MX-04 §3: a genuinely ambiguous short object name is a revision error —
/// `checkout` must surface the shared ambiguity diagnostic instead of silently
/// falling back to pathspec interpretation — while a revision that truly does
/// not resolve still falls through to the pathspec-style diagnostic.
#[test]
fn test_checkout_ambiguous_revision_is_not_pathspec() {
    use super::{
        assert_cli_success, create_ambiguous_prefix_fixture, create_committed_repo_via_cli,
        parse_cli_error_stderr, run_libra_command,
    };

    let repo = create_committed_repo_via_cli();
    let fixture = create_ambiguous_prefix_fixture(repo.path());
    let prefix = fixture.prefix.clone();

    // Ambiguous prefix: shared ambiguity diagnostic, NOT a pathspec message.
    let output = run_libra_command(&["checkout", &prefix], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "checkout <ambiguous> must fail with the ambiguity diagnostic, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains(&format!("short object ID {prefix} is ambiguous")),
        "unexpected stderr: {human}"
    );
    assert!(human.contains("The candidates are:"), "stderr: {human}");
    assert!(
        !human.contains("did not match any files"),
        "ambiguous revision must not fall back to a pathspec message: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");

    // Truly unresolvable name: falls back to the pathspec-style diagnostic.
    let output = run_libra_command(&["checkout", "no-such-branch-or-path"], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let (human, _) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("pathspec 'no-such-branch-or-path' did not match any files known to libra"),
        "unexpected stderr: {human}"
    );

    // Control: a full commit id still detaches normally (the fallback does
    // not break plain OID checkouts).
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let output = run_libra_command(&["checkout", &head_oid], repo.path());
    assert_cli_success(&output, "checkout <full commit id>");
}

// ---------------------------------------------------------------------------
// issue #522: no-`--` pathspec disambiguation, `-B` on the current branch, and
// `--orphan` on a dirty worktree.
// ---------------------------------------------------------------------------

/// #522 scenario 3: `checkout <path>` and `checkout <rev> <path>` work without
/// the `--` separator, restoring from the index / the given revision. A token
/// that also names a branch keeps the branch meaning.
#[test]
fn test_checkout_pathspec_without_separator() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("f.txt"), "one\n").expect("write f.txt");
    fs::create_dir_all(root.join("d")).expect("mkdir d");
    fs::write(root.join("d/x.txt"), "x\n").expect("write d/x.txt");
    assert_cli_success(&run_libra_command(&["add", "."], root), "stage the tree");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );

    // Index restore: `checkout <path>`.
    fs::write(root.join("f.txt"), "two\n").expect("dirty f.txt");
    let out = run_libra_command(&["checkout", "f.txt"], root);
    assert_cli_success(&out, "checkout f.txt");
    assert_eq!(
        fs::read_to_string(root.join("f.txt")).expect("read f.txt"),
        "one\n",
        "checkout <path> restores from the index"
    );

    // Directory prefix.
    fs::write(root.join("d/x.txt"), "y\n").expect("dirty d/x.txt");
    let out = run_libra_command(&["checkout", "d"], root);
    assert_cli_success(&out, "checkout d");
    assert_eq!(
        fs::read_to_string(root.join("d/x.txt")).expect("read d/x.txt"),
        "x\n",
        "a directory token is a pathspec prefix"
    );

    // Revision + path: `checkout <rev> <path>`.
    fs::write(root.join("f.txt"), "three\n").expect("write three");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage three");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    fs::write(root.join("f.txt"), "four\n").expect("dirty four");
    let out = run_libra_command(&["checkout", "HEAD~1", "f.txt"], root);
    assert_cli_success(&out, "checkout HEAD~1 f.txt");
    assert_eq!(
        fs::read_to_string(root.join("f.txt")).expect("read f.txt"),
        "one\n",
        "the named revision supplies the restored content"
    );

    // The explicit `--` form keeps working. It restores from the INDEX, which
    // the previous `checkout HEAD~1 f.txt` set to that revision's blob, so the
    // restored content is the HEAD~1 version ("one"), not the current tip.
    fs::write(root.join("f.txt"), "five\n").expect("dirty five");
    let out = run_libra_command(&["checkout", "--", "f.txt"], root);
    assert_cli_success(&out, "checkout -- f.txt");
    assert_eq!(
        fs::read_to_string(root.join("f.txt")).expect("read f.txt"),
        "one\n",
        "the `--` form restores the index content"
    );

    // A token that names a branch still switches (branch meaning wins).
    // Commit the restored state first: a staged modification left behind makes
    // the switch refuse (Git refuses identically).
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "after restores", "--no-verify"], root),
        "commit the restored state",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "side"], root),
        "create side branch",
    );
    let out = run_libra_command(&["checkout", "side"], root);
    assert_cli_success(&out, "checkout side");
    let head = run_libra_command(&["symbolic-ref", "--short", "HEAD"], root);
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        "side",
        "a resolvable branch token must switch branches, not restore a path"
    );
}

/// #522 scenario 1 (dominant shape): `checkout -B <current-branch>` is legal
/// and re-points the branch, instead of refusing with
/// "creating/switching … is not allowed".
#[test]
fn test_checkout_force_new_branch_on_the_current_branch() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    let first = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    fs::write(root.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "stage b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    let second = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // `-B <current>` at HEAD is a no-op reset that Git accepts.
    let out = run_libra_command(&["checkout", "-B", "main"], root);
    assert_cli_success(&out, "checkout -B main on main");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        second,
        "-B at HEAD keeps the tip"
    );

    // `-B <current> <start>` moves the checked-out branch.
    let out = run_libra_command(&["checkout", "-B", "main", &first], root);
    assert_cli_success(&out, "checkout -B main <oid>");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        first,
        "-B <start> re-points the current branch"
    );
}

/// #522 scenario 2 (orphan shape): `checkout --orphan` carries a dirty
/// worktree over (Git never switches the tree there) and `-f` is accepted;
/// `switch --orphan` keeps its clean-tree requirement unless forced.
#[test]
fn test_checkout_orphan_on_dirty_worktree_matches_git() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    fs::write(root.join("a.txt"), "dirty\n").expect("dirty a.txt");

    // checkout --orphan: succeeds and preserves the dirty content.
    let out = run_libra_command(&["checkout", "--orphan", "orph1"], root);
    assert_cli_success(&out, "checkout --orphan on a dirty tree");
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
        "dirty\n",
        "checkout --orphan must carry the worktree over untouched"
    );

    // checkout -f --orphan: also succeeds.
    let out = run_libra_command(&["checkout", "-f", "--orphan", "orph2"], root);
    assert_cli_success(&out, "checkout -f --orphan on a dirty tree");

    // switch --orphan still refuses a dirty tree…
    let out = run_libra_command(&["switch", "--orphan", "orph3"], root);
    assert!(
        !out.status.success(),
        "switch --orphan must still refuse dirty changes: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    // …and -f discards them.
    let out = run_libra_command(&["switch", "-f", "--orphan", "orph4"], root);
    assert_cli_success(&out, "switch -f --orphan on a dirty tree");
}

#[test]
fn i1062_consumer_checkout_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_checkout_accepts_clean_representation_and_preserves_real_edits(false);
}

#[test]
fn i861_consumer_checkout_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_checkout_accepts_clean_representation_and_preserves_real_edits(true);
}

fn eol_consumer_checkout_accepts_clean_representation_and_preserves_real_edits(auto: bool) {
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
        let output = i1062_run(&repo, &["checkout", "upstream"]);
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

#[test]
fn checkout_b_triple_dot_merge_base() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "a"], p), "branch a");
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "checkout a");
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-gpg-sign"], p),
        "commit A",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(&run_libra_command(&["branch", "b"], p), "branch b");
    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "checkout b");
    std::fs::write(p.join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-gpg-sign"], p),
        "commit B",
    );
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "back a");
    let out = run_libra_command(&["checkout", "-b", "topic", "a...b"], p);
    assert_cli_success(&out, "checkout -b topic a...b");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "topic"], p).stdout).trim(),
        base
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/topic"
    );
    assert!(
        run_libra_command(&["status", "--porcelain"], p)
            .stdout
            .is_empty()
    );

    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "b for omitted");
    let out = run_libra_command(&["checkout", "-b", "topic2", "a..."], p);
    assert_cli_success(&out, "checkout -b topic2 a...");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "topic2"], p).stdout).trim(),
        base
    );

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "x"], p), "branch x");
    assert_cli_success(&run_libra_command(&["branch", "y"], p), "branch y");
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    std::fs::write(
        p.join("x.txt"),
        "x
",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "x.txt"], p), "add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "X", "--no-gpg-sign"], p),
        "commit X",
    );
    let x = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "checkout y");
    std::fs::write(
        p.join("y.txt"),
        "y
",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "y.txt"], p), "add y");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Y", "--no-gpg-sign"], p),
        "commit Y",
    );
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "back x");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "A", "y"], p),
        "merge A",
    );
    let a = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "back y");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "B", &x], p),
        "merge B",
    );
    let b = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let head = run_libra_command(&["symbolic-ref", "HEAD"], p);
    let failed = run_libra_command(&["checkout", "-b", "bad", &format!("{a}...{b}")], p);
    assert_ne!(failed.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("LBR-CLI-003"));
    assert_eq!(
        run_libra_command(&["symbolic-ref", "HEAD"], p).stdout,
        head.stdout
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/bad"], p)
            .status
            .success()
    );
}

// issues/541 URM-07: remote-HEAD/startpoint query errors must leave no residue.
#[cfg(feature = "storage-sqlite")]
fn urm07_sqlite_repo() -> (tempfile::TempDir, String) {
    use std::fs;
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], p, &env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &env),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "a@b.c"], p, &env),
        "email",
    );
    fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c"], p, &env),
        "commit",
    );
    let oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(
            &["remote", "add", "origin", "https://example.com/r.git"],
            p,
            &env,
        ),
        "remote add",
    );
    (repo, oid)
}

#[cfg(feature = "storage-sqlite")]
fn urm07_sql(p: &std::path::Path, sql: &str) {
    use sea_orm::{ConnectionTrait, Database, Statement};
    let url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            sql.to_string(),
        ))
        .await
        .expect("sql");
        db.close().await.ok();
    });
}

#[cfg(feature = "storage-sqlite")]
fn urm07_assert_no_residue(p: &std::path::Path, branch: &str) {
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let new_ref = format!("refs/heads/{branch}");
    let out = run_libra_command_with_env(&["rev-parse", "--verify", &new_ref], p, &env);
    assert!(!out.status.success(), "branch {branch} must not exist");
    let db = std::fs::read(p.join(".libra").join("libra.db")).unwrap();
    assert!(
        !db.windows(new_ref.len())
            .any(|window| window == new_ref.as_bytes()),
        "reflog {new_ref} must not exist"
    );
}
#[cfg(feature = "storage-sqlite")]
#[test]
fn urm07_remote_head_query_error_stops_checkout() {
    let (repo, _oid) = urm07_sqlite_repo();
    let p = repo.path();
    urm07_sql(
        p,
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (NULL, 'Head', 'bad-oid', 'origin')",
    );
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let out = run_libra_command_with_env(&["checkout", "-b", "new", "origin"], p, &env);
    assert!(
        !out.status.success(),
        "corrupt remote HEAD must stop checkout"
    );
    urm07_assert_no_residue(p, "new");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn urm07_remote_head_query_error_creates_no_branch() {
    let (repo, _oid) = urm07_sqlite_repo();
    let p = repo.path();
    urm07_sql(
        p,
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (NULL, 'Head', 'bad-oid', 'origin')",
    );
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert!(
        !run_libra_command_with_env(&["checkout", "-b", "new", "origin"], p, &env)
            .status
            .success()
    );
    let refs = run_libra_command_with_env(
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
        p,
        &env,
    );
    assert!(
        !String::from_utf8_lossy(&refs.stdout).contains("refs/heads/new"),
        "no new branch"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn urm07_remote_head_query_error_no_reflog() {
    let (repo, _oid) = urm07_sqlite_repo();
    let p = repo.path();
    urm07_sql(
        p,
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (NULL, 'Head', 'bad-oid', 'origin')",
    );
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert!(
        !run_libra_command_with_env(&["checkout", "-b", "new", "origin"], p, &env)
            .status
            .success()
    );
    urm07_assert_no_residue(p, "new");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn urm07_remote_branch_ref_query_error_no_residue() {
    let (repo, _oid) = urm07_sqlite_repo();
    let p = repo.path();
    urm07_sql(p, "DROP TABLE reference");
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let out = run_libra_command_with_env(
        &["checkout", "-b", "new", "refs/remotes/origin/main"],
        p,
        &env,
    );
    assert!(!out.status.success());
    urm07_assert_no_residue(p, "new");
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn urm07_remote_branch_short_query_error_no_residue() {
    let (repo, _oid) = urm07_sqlite_repo();
    let p = repo.path();
    urm07_sql(p, "DROP TABLE reference");
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let out = run_libra_command_with_env(&["checkout", "-b", "new", "origin/main"], p, &env);
    assert!(!out.status.success());
    urm07_assert_no_residue(p, "new");
}

// =========================================================================
// CSR-02 (`libra checkout -p/--patch` core interactive checkout & conflicts)
// =========================================================================

fn csr02_numbered_lines(overrides: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = (1..=20).map(|i| format!("{i}\n")).collect();
    for &(line_no, text) in overrides {
        lines[line_no - 1] = format!("{text}\n");
    }
    lines.concat()
}

fn csr02_stage_blob_oid(repo: &std::path::Path, path: &str) -> String {
    let out = run_libra_command(&["ls-files", "--stage", "--", path], repo);
    assert_cli_success(&out, "ls-files --stage");
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .next()
        .expect("expected stage entry")
        .split_whitespace()
        .nth(1)
        .expect("expected blob oid")
        .to_string()
}

fn csr02_blob_oid_of_content(repo: &std::path::Path, content: &str) -> String {
    let out = run_libra_command_with_stdin(&["hash-object", "--stdin"], repo, content);
    assert_cli_success(&out, "hash-object --stdin");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn checkout_patch_mode() {
    // AC1: `libra checkout -p -- a.txt` restores selected hunk from index to worktree only.
    {
        let repo = tempdir().expect("tempdir ac1");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        let c0_content = csr02_numbered_lines(&[]);
        fs::write(root.join("a.txt"), &c0_content).expect("write a.txt");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], root),
            "commit C0",
        );
        let idx_before = csr02_stage_blob_oid(root, "a.txt");

        let wt_dirty = csr02_numbered_lines(&[(3, "X3"), (17, "X17")]);
        fs::write(root.join("a.txt"), &wt_dirty).expect("dirty a.txt");

        let out = run_libra_command_with_stdin(&["checkout", "-p", "--", "a.txt"], root, "y\nn\n");
        assert_cli_success(&out, "checkout -p -- a.txt");
        let expected_wt = csr02_numbered_lines(&[(17, "X17")]);
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
            expected_wt
        );
        assert_eq!(
            csr02_stage_blob_oid(root, "a.txt"),
            idx_before,
            "AC1 must not modify index"
        );
    }

    // AC2: `libra checkout -p HEAD -- a.txt` updates both index and worktree per answered hunks.
    {
        let repo = tempdir().expect("tempdir ac2");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        let c0_content = csr02_numbered_lines(&[]);
        fs::write(root.join("a.txt"), &c0_content).expect("write C0");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add C0");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], root),
            "commit C0",
        );

        // Stage X3 in index, then also modify line 17 to X17 in worktree only.
        let idx_content = csr02_numbered_lines(&[(3, "X3")]);
        fs::write(root.join("a.txt"), &idx_content).expect("write staged X3");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage X3");
        let wt_content = csr02_numbered_lines(&[(3, "X3"), (17, "X17")]);
        fs::write(root.join("a.txt"), &wt_content).expect("write wt X17");

        let out = run_libra_command_with_stdin(
            &["checkout", "-p", "HEAD", "--", "a.txt"],
            root,
            "y\nn\n",
        );
        assert_cli_success(&out, "checkout -p HEAD -- a.txt");
        let expected_wt = csr02_numbered_lines(&[(17, "X17")]);
        let expected_idx_oid = csr02_blob_oid_of_content(root, &c0_content);
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read wt after AC2"),
            expected_wt
        );
        assert_eq!(
            csr02_stage_blob_oid(root, "a.txt"),
            expected_idx_oid,
            "AC2 index must revert hunk 1 to HEAD (3, 17) without staging X17"
        );
    }

    // AC3: `libra checkout -p C0 -- a.txt` (non-HEAD commit) updates both index and worktree.
    {
        let repo = tempdir().expect("tempdir ac3");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        let c0_content = csr02_numbered_lines(&[]);
        fs::write(root.join("a.txt"), &c0_content).expect("write C0");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add C0");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], root),
            "commit C0",
        );
        let c0_oid =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
                .trim()
                .to_string();

        let c1_content = csr02_numbered_lines(&[(3, "H3"), (17, "H17")]);
        fs::write(root.join("a.txt"), &c1_content).expect("write C1");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add C1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], root),
            "commit C1",
        );

        let out = run_libra_command_with_stdin(
            &["checkout", "-p", &c0_oid, "--", "a.txt"],
            root,
            "y\nn\n",
        );
        assert_cli_success(&out, "checkout -p C0 -- a.txt");
        let expected = csr02_numbered_lines(&[(17, "H17")]);
        let expected_oid = csr02_blob_oid_of_content(root, &expected);
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read wt after AC3"),
            expected
        );
        assert_eq!(
            csr02_stage_blob_oid(root, "a.txt"),
            expected_oid,
            "AC3 index must match selected hunk from C0"
        );
    }
}

#[test]
fn checkout_patch_rejects_branch_creation() {
    let repo = tempdir().expect("tempdir ac4-6");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let content = csr02_numbered_lines(&[]);
    fs::write(root.join("a.txt"), &content).expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C0", "--no-verify"], root),
        "commit C0",
    );
    let dirty = csr02_numbered_lines(&[(3, "X3")]);
    fs::write(root.join("a.txt"), &dirty).expect("dirty a.txt");

    let head_before = String::from_utf8_lossy(
        &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout,
    )
    .trim()
    .to_string();
    let idx_before = csr02_stage_blob_oid(root, "a.txt");

    for (label, args) in [
        ("AC4 -b", vec!["checkout", "-p", "-b", "x", "--", "a.txt"]),
        ("AC5 -B", vec!["checkout", "-p", "-B", "x", "--", "a.txt"]),
        (
            "AC6 --orphan",
            vec!["checkout", "-p", "--orphan", "x", "--", "a.txt"],
        ),
    ] {
        let out = run_libra_command_with_stdin(&args, root, "y\n");
        assert!(
            !out.status.success(),
            "{label} must fail; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label} must emit LBR-CLI-002; stderr={stderr}"
        );
        // Verify repository state unchanged: no branch `x`, HEAD unchanged, worktree & index unchanged.
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/x"], root);
        assert!(
            !ref_check.status.success(),
            "{label} must not create refs/heads/x"
        );
        let head_after = String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(head_after, head_before, "{label} must preserve HEAD");
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
            dirty,
            "{label} must preserve worktree"
        );
        assert_eq!(
            csr02_stage_blob_oid(root, "a.txt"),
            idx_before,
            "{label} must preserve index"
        );
    }
}

fn csr27_ten_lines(override_line_3: Option<&str>) -> String {
    (1..=10)
        .map(|i| {
            if i == 3 {
                override_line_3
                    .map(str::to_string)
                    .unwrap_or_else(|| i.to_string())
            } else {
                i.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn csr27_setup_fixture(root: &Path) -> (String, String, String) {
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let base = csr27_ten_lines(None);
    fs::write(root.join("a.txt"), &base).expect("write a.txt");
    fs::write(root.join("b.txt"), &base).expect("write b.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], root),
        "add a.txt b.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit init",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "create branch other",
    );
    let dirty_a = csr27_ten_lines(Some("XA"));
    let dirty_b = csr27_ten_lines(Some("XB"));
    (base, dirty_a, dirty_b)
}

#[test]
fn checkout_patch_auto_advance_behavior() {
    let repo = tempdir().expect("tempdir csr27");
    let root = repo.path();
    let (base, dirty_a, dirty_b) = csr27_setup_fixture(root);
    let idx_a_before = csr02_stage_blob_oid(root, "a.txt");
    let idx_b_before = csr02_stage_blob_oid(root, "b.txt");
    let stdin = "y\n>\ny\nq\n";

    // AC2 + AC6: `--no-auto-advance` stays on hunk after `y`, accepts `>` file navigation,
    // and applies both selected hunks when the session ends without touching the index.
    fs::write(root.join("a.txt"), &dirty_a).expect("dirty a.txt");
    fs::write(root.join("b.txt"), &dirty_b).expect("dirty b.txt");
    let no_adv = run_libra_command_with_stdin(
        &[
            "checkout",
            "-p",
            "--no-auto-advance",
            "--",
            "a.txt",
            "b.txt",
        ],
        root,
        stdin,
    );
    assert_cli_success(&no_adv, "checkout -p --no-auto-advance");
    let no_adv_stdout = String::from_utf8_lossy(&no_adv.stdout).into_owned();
    assert!(
        no_adv_stdout.contains("(1/1) Discard this hunk from worktree [y,n,q,a,d,e,>,<,p,P,?]? ")
            && no_adv_stdout.contains(
                "(1/1) Discard this hunk from worktree (was: y) [y,n,q,a,d,e,>,<,p,P,?]? "
            )
            && !no_adv_stdout.contains("Unknown command '>'"),
        "unexpected --no-auto-advance transcript: {no_adv_stdout:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt after --no-auto-advance"),
        base
    );
    assert_eq!(
        fs::read_to_string(root.join("b.txt")).expect("read b.txt after --no-auto-advance"),
        base
    );
    assert_eq!(csr02_stage_blob_oid(root, "a.txt"), idx_a_before);
    assert_eq!(csr02_stage_blob_oid(root, "b.txt"), idx_b_before);

    // AC3 + AC7: `--auto-advance` advances immediately after `y` and rejects `>` as unknown.
    fs::write(root.join("a.txt"), &dirty_a).expect("re-dirty a.txt");
    fs::write(root.join("b.txt"), &dirty_b).expect("re-dirty b.txt");
    let adv = run_libra_command_with_stdin(
        &["checkout", "-p", "--auto-advance", "--", "a.txt", "b.txt"],
        root,
        stdin,
    );
    assert_cli_success(&adv, "checkout -p --auto-advance");
    let adv_stdout = String::from_utf8_lossy(&adv.stdout).into_owned();
    assert!(
        adv_stdout.contains("(1/1) Discard this hunk from worktree [y,n,q,a,d,e,p,P,?]? ")
            && adv_stdout.contains("Unknown command '>' (use '?' for help)")
            && !adv_stdout.contains("(was: y)"),
        "unexpected --auto-advance transcript: {adv_stdout:?}"
    );
    assert_ne!(
        no_adv_stdout, adv_stdout,
        "--no-auto-advance and --auto-advance transcripts must differ"
    );
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt after --auto-advance"),
        base
    );
    assert_eq!(
        fs::read_to_string(root.join("b.txt")).expect("read b.txt after --auto-advance"),
        base
    );
    assert_eq!(csr02_stage_blob_oid(root, "a.txt"), idx_a_before);
    assert_eq!(csr02_stage_blob_oid(root, "b.txt"), idx_b_before);

    // AC8: `--no-auto-advance --auto-advance` is last-one-wins (matches `--auto-advance`).
    fs::write(root.join("a.txt"), &dirty_a).expect("re-dirty a.txt ac8");
    fs::write(root.join("b.txt"), &dirty_b).expect("re-dirty b.txt ac8");
    let last_wins = run_libra_command_with_stdin(
        &[
            "checkout",
            "-p",
            "--no-auto-advance",
            "--auto-advance",
            "--",
            "a.txt",
            "b.txt",
        ],
        root,
        stdin,
    );
    assert_cli_success(&last_wins, "checkout -p --no-auto-advance --auto-advance");
    let last_wins_stdout = String::from_utf8_lossy(&last_wins.stdout).into_owned();
    assert_eq!(
        last_wins_stdout, adv_stdout,
        "last-one-wins must produce identical transcript to --auto-advance"
    );
    assert_ne!(last_wins_stdout, no_adv_stdout);
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt after ac8"),
        base
    );
    assert_eq!(
        fs::read_to_string(root.join("b.txt")).expect("read b.txt after ac8"),
        base
    );
}

#[test]
fn checkout_auto_advance_requires_patch() {
    let repo = tempdir().expect("tempdir csr27 ac4-5");
    let root = repo.path();
    let (base, _, _) = csr27_setup_fixture(root);

    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_before, "refs/heads/main");

    // AC4: `--no-auto-advance` without `-p` fails with `LBR-CLI-002` and leaves state unchanged.
    let refused = run_libra_command(&["checkout", "--no-auto-advance", "other"], root);
    assert!(
        !refused.status.success(),
        "checkout --no-auto-advance without -p must fail"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "expected LBR-CLI-002, got stderr: {stderr}"
    );
    let head_after_refusal =
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        head_after_refusal, "refs/heads/main",
        "refused checkout must not switch HEAD"
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), base);

    // AC5: `--auto-advance` without `-p` is accepted (matches Git) and switches to `other`.
    let allowed = run_libra_command(&["checkout", "--auto-advance", "other"], root);
    assert_cli_success(&allowed, "checkout --auto-advance other");
    let head_after_switch =
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after_switch, "refs/heads/other");
}

// =========================================================================
// CSR-27a (`libra checkout -p` with `-U<n>`/`--unified` and `--inter-hunk-context`)
// =========================================================================

fn csr27a_lines(overrides: &[(usize, &str)]) -> String {
    let mut lines: Vec<String> = (1..=30).map(|i| format!("{i}\n")).collect();
    for &(line_no, text) in overrides {
        lines[line_no - 1] = format!("{text}\n");
    }
    lines.concat()
}

fn csr27a_run_git(
    root: &std::path::Path,
    args: &[&str],
    stdin_data: Option<&str>,
) -> std::process::Output {
    use std::io::Write as _;
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if stdin_data.is_some() {
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git");
        if let Some(input) = stdin_data {
            child
                .stdin
                .as_mut()
                .expect("git stdin")
                .write_all(input.as_bytes())
                .expect("write git stdin");
        }
        child.wait_with_output().expect("wait git")
    } else {
        cmd.output().expect("git")
    }
}

fn csr27a_setup_pair() -> (tempfile::TempDir, tempfile::TempDir, String, String) {
    let base = csr27a_lines(&[]);
    let dirty = csr27a_lines(&[(5, "X5"), (15, "X15")]);

    let libra_repo = tempdir().expect("libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), &base).expect("write libra base");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit",
    );
    fs::write(lp.join("a.txt"), &dirty).expect("write libra dirty");

    let git_repo = tempdir().expect("git tempdir");
    let gp = git_repo.path();
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let out = csr27a_run_git(gp, args, None);
        assert!(out.status.success(), "git {args:?} failed");
    }
    fs::write(gp.join("a.txt"), &base).expect("write git base");
    assert!(csr27a_run_git(gp, &["add", "a.txt"], None).status.success());
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "base"], None)
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), &dirty).expect("write git dirty");

    (libra_repo, git_repo, base, dirty)
}

fn csr27a_extract_hunk_headers(stdout: &[u8]) -> Vec<String> {
    let re = regex::Regex::new(r"@@ -[0-9]+(,[0-9]+)? \+[0-9]+(,[0-9]+)? @@")
        .expect("valid hunk header regex");
    let text = String::from_utf8_lossy(stdout);
    re.find_iter(&text)
        .map(|m| m.as_str().to_string())
        .collect()
}

/// CSR-27a (V1 / AC1–AC4): `checkout -p` honors `-U<n>`/`--unified` and
/// `--inter-hunk-context=<n>` with hunk header sequences matching Git verbatim.
#[test]
fn checkout_patch_hunk_context() {
    let (libra_repo, git_repo, _base, _dirty) = csr27a_setup_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1: `-U2` produces 2 hunks with 2 context lines each.
    let g_ac1 = csr27a_run_git(
        gp,
        &["checkout", "-p", "-U2", "--", "a.txt"],
        Some("n\nn\n"),
    );
    assert!(g_ac1.status.success(), "git AC1 failed");
    let l_ac1 =
        run_libra_command_with_stdin(&["checkout", "-p", "-U2", "--", "a.txt"], lp, "n\nn\n");
    assert_cli_success(&l_ac1, "AC1 libra checkout -p -U2");
    let expected_ac1 = vec![
        "@@ -3,5 +3,5 @@".to_string(),
        "@@ -13,5 +13,5 @@".to_string(),
    ];
    assert_eq!(csr27a_extract_hunk_headers(&g_ac1.stdout), expected_ac1);
    assert_eq!(
        csr27a_extract_hunk_headers(&l_ac1.stdout),
        csr27a_extract_hunk_headers(&g_ac1.stdout),
        "AC1 hunk headers must match Git"
    );

    // AC2: `-U2 --inter-hunk-context=5` merges both edits into 1 hunk.
    let g_ac2 = csr27a_run_git(
        gp,
        &[
            "checkout",
            "-p",
            "-U2",
            "--inter-hunk-context=5",
            "--",
            "a.txt",
        ],
        Some("n\n"),
    );
    assert!(g_ac2.status.success(), "git AC2 failed");
    let l_ac2 = run_libra_command_with_stdin(
        &[
            "checkout",
            "-p",
            "-U2",
            "--inter-hunk-context=5",
            "--",
            "a.txt",
        ],
        lp,
        "n\n",
    );
    assert_cli_success(&l_ac2, "AC2 libra checkout -p -U2 --inter-hunk-context=5");
    assert_eq!(
        csr27a_extract_hunk_headers(&g_ac2.stdout),
        vec!["@@ -3,15 +3,15 @@".to_string()]
    );
    assert_eq!(
        csr27a_extract_hunk_headers(&l_ac2.stdout),
        csr27a_extract_hunk_headers(&g_ac2.stdout),
        "AC2 hunk headers must match Git"
    );

    // AC3: `-U2 --inter-hunk-context=4` keeps 2 separate hunks (control vs AC2).
    let g_ac3 = csr27a_run_git(
        gp,
        &[
            "checkout",
            "-p",
            "-U2",
            "--inter-hunk-context=4",
            "--",
            "a.txt",
        ],
        Some("n\nn\n"),
    );
    assert!(g_ac3.status.success(), "git AC3 failed");
    let l_ac3 = run_libra_command_with_stdin(
        &[
            "checkout",
            "-p",
            "-U2",
            "--inter-hunk-context=4",
            "--",
            "a.txt",
        ],
        lp,
        "n\nn\n",
    );
    assert_cli_success(&l_ac3, "AC3 libra checkout -p -U2 --inter-hunk-context=4");
    assert_ne!(
        csr27a_extract_hunk_headers(&g_ac2.stdout),
        csr27a_extract_hunk_headers(&g_ac3.stdout),
        "AC2/AC3 control: threshold 5 vs 4 must differ"
    );
    assert_eq!(
        csr27a_extract_hunk_headers(&l_ac3.stdout),
        csr27a_extract_hunk_headers(&g_ac3.stdout),
        "AC3 hunk headers must match Git"
    );

    // AC4: `-U0` produces 2 zero-context hunks (`@@ -5 +5 @@`, `@@ -15 +15 @@`).
    let g_ac4 = csr27a_run_git(
        gp,
        &["checkout", "-p", "-U0", "--", "a.txt"],
        Some("n\nn\n"),
    );
    assert!(g_ac4.status.success(), "git AC4 failed");
    let l_ac4 =
        run_libra_command_with_stdin(&["checkout", "-p", "-U0", "--", "a.txt"], lp, "n\nn\n");
    assert_cli_success(&l_ac4, "AC4 libra checkout -p -U0");
    assert_eq!(
        csr27a_extract_hunk_headers(&g_ac4.stdout),
        vec!["@@ -5 +5 @@".to_string(), "@@ -15 +15 @@".to_string()]
    );
    assert_eq!(
        csr27a_extract_hunk_headers(&l_ac4.stdout),
        csr27a_extract_hunk_headers(&g_ac4.stdout),
        "AC4 hunk headers must match Git"
    );
}

/// CSR-27a (V2 / AC5, AC8): answering `y` on the first hunk and `n` on the
/// second restores line 5 and preserves line 15 under both `-U2` and `-U0`.
#[test]
fn checkout_patch_selected_hunk_preserves_other() {
    let expected = csr27a_lines(&[(15, "X15")]);

    // AC5: `-U2` selective apply.
    {
        let (libra_repo, git_repo, _base, _dirty) = csr27a_setup_pair();
        let g = csr27a_run_git(
            git_repo.path(),
            &["checkout", "-p", "-U2", "--", "a.txt"],
            Some("y\nn\n"),
        );
        assert!(g.status.success(), "git AC5 failed");
        let l = run_libra_command_with_stdin(
            &["checkout", "-p", "-U2", "--", "a.txt"],
            libra_repo.path(),
            "y\nn\n",
        );
        assert_cli_success(&l, "AC5 libra checkout -p -U2 y/n");
        let g_bytes = fs::read_to_string(git_repo.path().join("a.txt")).expect("read git a.txt");
        let l_bytes =
            fs::read_to_string(libra_repo.path().join("a.txt")).expect("read libra a.txt");
        assert_eq!(g_bytes, expected, "AC5 git expectation");
        assert_eq!(l_bytes, g_bytes, "AC5 libra result must match Git");
    }

    // AC8: `-U0` selective apply (zero-context hunk restores line 5 and keeps line 15).
    {
        let (libra_repo, _git_repo, _base, _dirty) = csr27a_setup_pair();
        let l = run_libra_command_with_stdin(
            &["checkout", "-p", "-U0", "--", "a.txt"],
            libra_repo.path(),
            "y\nn\n",
        );
        assert_cli_success(&l, "AC8 libra checkout -p -U0 y/n");
        let l_bytes =
            fs::read_to_string(libra_repo.path().join("a.txt")).expect("read libra a.txt");
        assert_eq!(
            l_bytes, expected,
            "AC8 libra -U0 selective apply must restore line 5 and keep line 15"
        );
    }
}

/// CSR-27a (V3 / AC6–AC7): `-U<n>` and `--inter-hunk-context=<n>` without `-p`
/// fail with `LBR-CLI-002` and leave repository state unchanged.
#[test]
fn checkout_patch_context_requires_patch() {
    let (libra_repo, _git_repo, _base, dirty) = csr27a_setup_pair();
    let root = libra_repo.path();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    let idx_before = csr02_stage_blob_oid(root, "a.txt");

    // AC6: `-U2` without `-p`.
    let out_u = run_libra_command(&["checkout", "-U2", "--", "a.txt"], root);
    assert!(
        !out_u.status.success(),
        "AC6 checkout -U2 without -p must fail"
    );
    let stderr_u = String::from_utf8_lossy(&out_u.stderr);
    assert!(
        stderr_u.contains("Error-Code: LBR-CLI-002"),
        "AC6 expected LBR-CLI-002, got stderr: {stderr_u}"
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), dirty);
    assert_eq!(csr02_stage_blob_oid(root, "a.txt"), idx_before);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before
    );

    // AC7: `--inter-hunk-context=5` without `-p`.
    let out_ihc = run_libra_command(&["checkout", "--inter-hunk-context=5", "--", "a.txt"], root);
    assert!(
        !out_ihc.status.success(),
        "AC7 checkout --inter-hunk-context=5 without -p must fail"
    );
    let stderr_ihc = String::from_utf8_lossy(&out_ihc.stderr);
    assert!(
        stderr_ihc.contains("Error-Code: LBR-CLI-002"),
        "AC7 expected LBR-CLI-002, got stderr: {stderr_ihc}"
    );
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), dirty);
    assert_eq!(csr02_stage_blob_oid(root, "a.txt"), idx_before);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before
    );
}

// ---------------------------------------------------------------------------
// Issue #676 (I676-01): unborn orphan -> existing attached branch checkout
// ---------------------------------------------------------------------------

fn i676_setup_equivalent_orphan_fixture(root: &std::path::Path) -> String {
    assert_cli_success(&run_libra_command(&["init"], root), "i676 init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], root),
        "i676 user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "a@example.com"], root),
        "i676 user.email",
    );
    fs::write(root.join("f"), "x\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "i676 add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], root),
        "i676 commit initial",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v676", "main"], root),
        "i676 tag v676",
    );
    let rev = run_libra_command(&["rev-parse", "main"], root);
    assert_cli_success(&rev, "i676 rev-parse main");
    let main_oid = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan"], root),
        "i676 checkout --orphan orphan",
    );
    main_oid
}

fn i676_setup_untracked_overwrite_orphan_fixture(root: &std::path::Path) {
    assert_cli_success(&run_libra_command(&["init"], root), "i676 uo init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], root),
        "i676 uo user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "a@example.com"], root),
        "i676 uo user.email",
    );
    fs::write(root.join("f"), "x\n").expect("write f");
    fs::write(root.join("conflict.txt"), "tracked\n").expect("write conflict.txt");
    assert_cli_success(
        &run_libra_command(&["add", "f", "conflict.txt"], root),
        "i676 uo add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], root),
        "i676 uo commit",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan"], root),
        "i676 uo checkout --orphan orphan",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "conflict.txt"], root),
        "i676 uo rm --cached conflict.txt",
    );
}

#[test]
fn i676_ac01_checkout_main_exits_zero() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn i676_ac02_show_current_is_main() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    let out = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "main");
}

#[test]
fn i676_ac03_index_has_no_staged_diff() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    let diff = run_libra_command(&["diff", "--cached"], repo.path());
    assert!(
        diff.status.success() && String::from_utf8_lossy(&diff.stdout).trim().is_empty(),
        "expected empty staged diff, got stdout: {}, stderr: {}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
}

#[test]
fn i676_ac04_worktree_file_f_is_x() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("f")).expect("read f"),
        "x\n"
    );
}

#[test]
fn i676_ac05_branch_t_exits_zero() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    let out = run_libra_command(&["branch", "t"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn i676_ac06_verbose_delete_exits_zero() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "t"], repo.path()),
        "branch t",
    );
    let out = run_libra_command(&["branch", "-v", "-d", "t"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn i676_ac07_deleted_ref_verify_nonzero() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], repo.path()),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "t"], repo.path()),
        "branch t",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-v", "-d", "t"], repo.path()),
        "branch -v -d t",
    );
    let out = run_libra_command(&["rev-parse", "--verify", "refs/heads/t"], repo.path());
    assert!(
        !out.status.success(),
        "expected deleted ref verify to exit non-zero"
    );
}

#[test]
fn i676_ac09_nonmatching_index_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("extra.txt"), "extra\n").expect("write extra.txt");
    assert_cli_success(
        &run_libra_command(&["add", "extra.txt"], repo.path()),
        "add extra.txt",
    );
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac10_nonmatching_index_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("extra.txt"), "extra\n").expect("write extra.txt");
    assert_cli_success(
        &run_libra_command(&["add", "extra.txt"], repo.path()),
        "add extra.txt",
    );
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac11_nonmatching_index_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("extra.txt"), "extra\n").expect("write extra.txt");
    assert_cli_success(
        &run_libra_command(&["add", "extra.txt"], repo.path()),
        "add extra.txt",
    );
    let _ = run_libra_command(&["checkout", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac12_detach_equivalent_unborn_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "--detach", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac13_detach_equivalent_unborn_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let _ = run_libra_command(&["checkout", "--detach", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac14_detach_equivalent_unborn_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "--detach", "main"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac15_matching_index_dirty_worktree_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "dirty\n").expect("modify f");
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac16_matching_index_dirty_worktree_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "dirty\n").expect("modify f");
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac17_matching_index_dirty_worktree_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "dirty\n").expect("modify f");
    let _ = run_libra_command(&["checkout", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac18_switch_equivalent_unborn_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["switch", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac19_switch_equivalent_unborn_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["switch", "main"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac20_switch_equivalent_unborn_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let _ = run_libra_command(&["switch", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac21_raw_oid_equivalent_unborn_exits_128() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", &main_oid], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac22_raw_oid_equivalent_unborn_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", &main_oid], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac23_raw_oid_equivalent_unborn_keeps_head() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let _ = run_libra_command(&["checkout", &main_oid], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac24_tag_equivalent_unborn_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "v676"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac25_tag_equivalent_unborn_code_lbr_repo_003() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "v676"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn i676_ac26_tag_equivalent_unborn_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let _ = run_libra_command(&["checkout", "v676"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac27_untracked_overwrite_unborn_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_untracked_overwrite_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac28_untracked_overwrite_unborn_code_lbr_conflict_002() {
    let repo = tempdir().expect("tempdir");
    i676_setup_untracked_overwrite_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"));
}

#[test]
fn i676_ac29_untracked_overwrite_unborn_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_untracked_overwrite_orphan_fixture(repo.path());
    let _ = run_libra_command(&["checkout", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac30_untracked_overwrite_unborn_keeps_file() {
    let repo = tempdir().expect("tempdir");
    i676_setup_untracked_overwrite_orphan_fixture(repo.path());
    let _ = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(
        fs::read_to_string(repo.path().join("conflict.txt")).expect("read conflict.txt"),
        "tracked\n"
    );
}

// ---------------------------------------------------------------------------
// Issue #671 (I671-01 & I671-02): Same-name unborn orphan checkout rebuild
// ---------------------------------------------------------------------------

fn setup_i671_unborn_orphan_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orph"], p),
        "switch --orphan orph",
    );
    fs::write(p.join("f"), b"a").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
    repo
}

#[test]
fn same_name_unborn_with_force_exits_zero() {
    let repo = setup_i671_unborn_orphan_fixture();
    let out = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn same_name_unborn_with_force_clears_index() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).trim().is_empty(),
        "expected empty ls-files, got {:?}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn same_name_unborn_with_force_keeps_branch() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orph");
}

#[test]
fn same_name_unborn_with_force_head_unborn_exit() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(
        matches!(rp.status.code(), Some(128 | 129)),
        "expected unborn HEAD rev-parse failure (128 or Libra 129), got {:?}",
        rp.status.code()
    );
}

#[test]
fn same_name_unborn_with_force_head_unborn_diagnostic() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let stderr = String::from_utf8_lossy(&rp.stderr).to_ascii_lowercase();
    assert!(
        stderr.contains("unborn")
            || stderr.contains("no commit")
            || stderr.contains("does not point to a commit"),
        "expected unborn/no-commit diagnostic in stderr, got: {stderr}"
    );
}

#[test]
fn same_name_unborn_with_force_keeps_worktree_bytes() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    assert_eq!(fs::read(repo.path().join("f")).expect("read f"), b"a");
}

#[test]
fn same_name_unborn_with_force_file_untracked() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let st = run_libra_command(&["status", "--short"], repo.path());
    let stdout = String::from_utf8_lossy(&st.stdout);
    assert!(
        stdout.lines().any(|line| line.trim() == "?? f"),
        "expected '?? f' in status --short, got: {stdout:?}"
    );
}

#[test]
fn checkout_pre_replace_failure_index_unchanged() {
    let repo = setup_i671_unborn_orphan_fixture();
    let index_path = repo.path().join(".libra/index");
    let before = fs::read(&index_path).expect("read index before");
    let _ = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "pre-replace"),
        ],
    );
    let after = fs::read(&index_path).expect("read index after");
    assert_eq!(after, before);
}

#[test]
fn checkout_pre_replace_failure_head_unchanged() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "pre-replace"),
        ],
    );
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(matches!(rp.status.code(), Some(128 | 129)));
}

#[test]
fn checkout_post_replace_failure_command_errors() {
    let repo = setup_i671_unborn_orphan_fixture();
    let out = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "post-replace"),
        ],
    );
    assert_ne!(out.status.code(), Some(0));
}

#[test]
fn checkout_post_replace_failure_head_unchanged() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "post-replace"),
        ],
    );
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(matches!(rp.status.code(), Some(128 | 129)));
}

#[test]
fn checkout_post_replace_rerun_index_empty() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "post-replace"),
        ],
    );
    let rerun = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    assert_cli_success(&rerun, "rerun checkout -f --orphan orph");
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).trim().is_empty(),
        "expected empty ls-files after rerun, got {:?}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn checkout_post_replace_rerun_head_unborn() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command_with_env(
        &["checkout", "-f", "--orphan", "orph"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_ATOMIC_WRITE_FAIL", "post-replace"),
        ],
    );
    let rerun = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    assert_cli_success(&rerun, "rerun checkout -f --orphan orph");
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(matches!(rp.status.code(), Some(128 | 129)));
}

#[cfg(unix)]
#[test]
fn checkout_symlink_index_does_not_follow() {
    let repo = setup_i671_unborn_orphan_fixture();
    let target = repo.path().join("external_index_target");
    fs::write(&target, b"sentinel-bytes").expect("write target");
    let index_path = repo.path().join(".libra/index");
    let _ = fs::remove_file(&index_path);
    std::os::unix::fs::symlink(&target, &index_path).expect("symlink index");

    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    assert_eq!(fs::read(&target).expect("read target"), b"sentinel-bytes");
}

#[cfg(unix)]
#[test]
fn checkout_symlink_index_not_replaced() {
    let repo = setup_i671_unborn_orphan_fixture();
    let target = repo.path().join("external_index_target");
    fs::write(&target, b"sentinel-bytes").expect("write target");
    let index_path = repo.path().join(".libra/index");
    let _ = fs::remove_file(&index_path);
    std::os::unix::fs::symlink(&target, &index_path).expect("symlink index");

    let _ = run_libra_command(&["checkout", "-f", "--orphan", "orph"], repo.path());
    let meta = fs::symlink_metadata(&index_path).expect("symlink metadata");
    assert!(meta.file_type().is_symlink());
    assert_eq!(fs::read_link(&index_path).expect("read link"), target);
}

fn setup_i671_committed_topic_fixture() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], repo.path()),
        "switch -c topic",
    );
    repo
}

#[test]
fn committed_same_branch_still_rejected_exit() {
    let repo = setup_i671_committed_topic_fixture();
    let out = run_libra_command(&["checkout", "--orphan", "topic"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn committed_same_branch_still_rejected_code() {
    let repo = setup_i671_committed_topic_fixture();
    let out = run_libra_command(&["checkout", "--orphan", "topic"], repo.path());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn committed_same_branch_refs_unchanged() {
    let repo = setup_i671_committed_topic_fixture();
    let before = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/topic"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    let _ = run_libra_command(&["checkout", "--orphan", "topic"], repo.path());
    let after = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/topic"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(after, before);
}

#[test]
fn new_name_orphan_keeps_index() {
    let repo = create_committed_repo_via_cli();
    let before = String::from_utf8_lossy(&run_libra_command(&["ls-files"], repo.path()).stdout)
        .trim()
        .to_string();
    assert!(!before.is_empty(), "fixture should have tracked files");
    let out = run_libra_command(&["checkout", "--orphan", "brand-new-orphan"], repo.path());
    assert_cli_success(&out, "checkout --orphan brand-new-orphan");
    let after = String::from_utf8_lossy(&run_libra_command(&["ls-files"], repo.path()).stdout)
        .trim()
        .to_string();
    assert_eq!(after, before);
}

#[test]
fn same_name_unborn_without_force_exits_zero() {
    let repo = setup_i671_unborn_orphan_fixture();
    let out = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn same_name_unborn_without_force_clears_index() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).trim().is_empty(),
        "expected empty ls-files, got {:?}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn same_name_unborn_without_force_keeps_file() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    assert!(repo.path().join("f").exists());
}

#[test]
fn same_name_unborn_without_force_keeps_bytes() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    assert_eq!(fs::read(repo.path().join("f")).expect("read f"), b"a");
}

#[test]
fn same_name_unborn_without_force_keeps_branch() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orph");
}

#[test]
fn same_name_unborn_without_force_head_unborn() {
    let repo = setup_i671_unborn_orphan_fixture();
    let _ = run_libra_command(&["checkout", "--orphan", "orph"], repo.path());
    let rp = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(matches!(rp.status.code(), Some(128 | 129)));
}

// =========================================================================
// CSR-03: `checkout` default overlay semantics & `-p --overlay` / branch rejections
// =========================================================================

fn csr03_setup_pair() -> (tempfile::TempDir, tempfile::TempDir, String, String) {
    let libra_repo = tempdir().expect("csr03 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("d")).expect("create libra d/");
    fs::write(lp.join("d/a.txt"), "1\n").expect("write libra C1 d/a.txt");
    assert_cli_success(&run_libra_command(&["add", "d/a.txt"], lp), "libra add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    fs::write(lp.join("d/a.txt"), "2\n").expect("write libra C2 d/a.txt");
    fs::write(lp.join("d/new.txt"), "N\n").expect("write libra C2 d/new.txt");
    assert_cli_success(
        &run_libra_command(&["add", "d/a.txt", "d/new.txt"], lp),
        "libra add C2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );

    let git_repo = tempdir().expect("csr03 git tempdir");
    let gp = git_repo.path();
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        assert!(
            csr27a_run_git(gp, args, None).status.success(),
            "git {args:?}"
        );
    }
    fs::create_dir_all(gp.join("d")).expect("create git d/");
    fs::write(gp.join("d/a.txt"), "1\n").expect("write git C1 d/a.txt");
    assert!(
        csr27a_run_git(gp, &["add", "d/a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    let g_c1 = String::from_utf8_lossy(&csr27a_run_git(gp, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    fs::write(gp.join("d/a.txt"), "2\n").expect("write git C2 d/a.txt");
    fs::write(gp.join("d/new.txt"), "N\n").expect("write git C2 d/new.txt");
    assert!(
        csr27a_run_git(gp, &["add", "d/a.txt", "d/new.txt"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "C2"], None)
            .status
            .success()
    );

    (libra_repo, git_repo, l_c1, g_c1)
}

fn csr03_worktree_snapshot(root: &Path) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let d_dir = root.join("d");
    if d_dir.exists() {
        for entry in fs::read_dir(&d_dir).expect("read d/") {
            let entry = entry.expect("dir entry");
            let name = format!("d/{}", entry.file_name().to_string_lossy());
            let content = fs::read_to_string(entry.path()).expect("read file");
            entries.push((name, content));
        }
    }
    entries.sort();
    entries
}

fn csr03_libra_index_snapshot(root: &Path) -> Vec<String> {
    let out = run_libra_command(&["ls-files", "--stage"], root);
    assert_cli_success(&out, "libra ls-files --stage");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

fn csr03_git_index_snapshot(root: &Path) -> Vec<String> {
    let out = csr27a_run_git(root, &["ls-files", "--stage"], None);
    assert!(out.status.success(), "git ls-files --stage");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// CSR-03 (V1 / AC1–AC4): `checkout <C1> -- d` defaults to overlay mode,
/// `--no-overlay` removes tracked paths absent from `<C1>`, and
/// `--overlay`/`--no-overlay` toggle with last-one-wins semantics.
#[test]
fn checkout_overlay_default_and_toggle() {
    // Capture Git golden states for AC1 (default overlay) and AC2 (--no-overlay).
    let (ac1_git_wt, ac1_git_idx) = {
        let (_lr, git_repo, _lc1, g_c1) = csr03_setup_pair();
        let gp = git_repo.path();
        assert!(
            csr27a_run_git(gp, &["checkout", &g_c1, "--", "d"], None)
                .status
                .success(),
            "git AC1"
        );
        (csr03_worktree_snapshot(gp), csr03_git_index_snapshot(gp))
    };
    let (ac2_git_wt, ac2_git_idx) = {
        let (_lr, git_repo, _lc1, g_c1) = csr03_setup_pair();
        let gp = git_repo.path();
        assert!(
            csr27a_run_git(gp, &["checkout", "--no-overlay", &g_c1, "--", "d"], None)
                .status
                .success(),
            "git AC2"
        );
        (csr03_worktree_snapshot(gp), csr03_git_index_snapshot(gp))
    };
    assert_ne!(
        ac1_git_wt, ac2_git_wt,
        "fixture control: Git overlay vs --no-overlay must differ in worktree"
    );
    assert_ne!(
        ac1_git_idx, ac2_git_idx,
        "fixture control: Git overlay vs --no-overlay must differ in index"
    );

    // AC1: default `libra checkout <C1> -- d` preserves `d/new.txt` (overlay).
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr03_setup_pair();
        let lp = libra_repo.path();
        let out = run_libra_command(&["checkout", &l_c1, "--", "d"], lp);
        assert_cli_success(&out, "AC1 libra checkout <C1> -- d");
        assert_eq!(csr03_worktree_snapshot(lp), ac1_git_wt, "AC1 worktree");
        assert_eq!(csr03_libra_index_snapshot(lp), ac1_git_idx, "AC1 index");
    }

    // AC2: `libra checkout --no-overlay <C1> -- d` removes `d/new.txt` from wt & index.
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr03_setup_pair();
        let lp = libra_repo.path();
        let out = run_libra_command(&["checkout", "--no-overlay", &l_c1, "--", "d"], lp);
        assert_cli_success(&out, "AC2 libra checkout --no-overlay <C1> -- d");
        assert_eq!(csr03_worktree_snapshot(lp), ac2_git_wt, "AC2 worktree");
        assert_eq!(csr03_libra_index_snapshot(lp), ac2_git_idx, "AC2 index");
    }

    // AC3: `--no-overlay --overlay` (last-wins -> overlay, matches AC1).
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr03_setup_pair();
        let lp = libra_repo.path();
        let out = run_libra_command(
            &["checkout", "--no-overlay", "--overlay", &l_c1, "--", "d"],
            lp,
        );
        assert_cli_success(&out, "AC3 libra checkout --no-overlay --overlay");
        assert_eq!(csr03_worktree_snapshot(lp), ac1_git_wt, "AC3 worktree");
        assert_eq!(csr03_libra_index_snapshot(lp), ac1_git_idx, "AC3 index");
    }

    // AC4: `--overlay --no-overlay` (last-wins -> no-overlay, matches AC2).
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr03_setup_pair();
        let lp = libra_repo.path();
        let out = run_libra_command(
            &["checkout", "--overlay", "--no-overlay", &l_c1, "--", "d"],
            lp,
        );
        assert_cli_success(&out, "AC4 libra checkout --overlay --no-overlay");
        assert_eq!(csr03_worktree_snapshot(lp), ac2_git_wt, "AC4 worktree");
        assert_eq!(csr03_libra_index_snapshot(lp), ac2_git_idx, "AC4 index");
    }
}

/// CSR-03 (V2 / AC5–AC8): `-p --overlay` emits `LBR-CLI-002` with Git's
/// diagnostic, and `--overlay`/`--no-overlay` with `-b foo` are rejected with
/// `LBR-CLI-002` leaving repository state untouched.
#[test]
fn checkout_overlay_rejections() {
    let (libra_repo, _gr, _l_c1, _g_c1) = csr03_setup_pair();
    let lp = libra_repo.path();

    let wt_before = csr03_worktree_snapshot(lp);
    let idx_before = csr03_libra_index_snapshot(lp);
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout)
            .trim()
            .to_string();

    // AC5 & AC6: `-p --overlay -- d` rejected with `LBR-CLI-002` and Git message.
    {
        let out = run_libra_command(&["checkout", "-p", "--overlay", "--", "d"], lp);
        assert!(!out.status.success(), "AC5 -p --overlay must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC5 expected LBR-CLI-002, got stderr: {stderr}"
        );
        assert!(
            stderr.contains("options '-p' and '--overlay' cannot be used together"),
            "AC6 expected Git diagnostic, got stderr: {stderr}"
        );
        assert_eq!(csr03_worktree_snapshot(lp), wt_before, "AC5 wt unchanged");
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC5 idx unchanged"
        );
    }

    // AC7: `--overlay -b foo` rejected with `LBR-CLI-002`, no `refs/heads/foo`.
    {
        let out = run_libra_command(&["checkout", "--overlay", "-b", "foo"], lp);
        assert!(!out.status.success(), "AC7 --overlay -b foo must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC7 expected LBR-CLI-002, got stderr: {stderr}"
        );
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/foo"], lp);
        assert!(!ref_check.status.success(), "AC7 must not create foo");
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout)
                .trim(),
            head_before,
            "AC7 HEAD unchanged"
        );
        assert_eq!(csr03_worktree_snapshot(lp), wt_before, "AC7 wt unchanged");
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC7 idx unchanged"
        );
    }

    // AC8: `--no-overlay -b foo` rejected with `LBR-CLI-002`, no `refs/heads/foo`.
    {
        let out = run_libra_command(&["checkout", "--no-overlay", "-b", "foo"], lp);
        assert!(!out.status.success(), "AC8 --no-overlay -b foo must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC8 expected LBR-CLI-002, got stderr: {stderr}"
        );
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/foo"], lp);
        assert!(!ref_check.status.success(), "AC8 must not create foo");
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout)
                .trim(),
            head_before,
            "AC8 HEAD unchanged"
        );
        assert_eq!(csr03_worktree_snapshot(lp), wt_before, "AC8 wt unchanged");
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC8 idx unchanged"
        );
    }
}

// =========================================================================
// CSR-04 (`checkout --ours` / `--theirs` / `-2` / `-3`, #703)
// =========================================================================

fn csr04_root_worktree_snapshot(root: &Path) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for name in ["f.txt", "d.txt"] {
        let path = root.join(name);
        if path.exists() {
            entries.push((
                name.to_string(),
                fs::read_to_string(&path).expect("read worktree file"),
            ));
        }
    }
    entries.sort();
    entries
}

/// Fixture F04: base commit B (`f.txt`="base\n", `d.txt`="d\n"), branch `ours`
/// (`f.txt`="ours\n", `d.txt`="d2\n"), branch `theirs` (`f.txt`="theirs\n",
/// `d.txt` deleted), merged on `ours` to produce content conflict on `f.txt`
/// (stages 1/2/3) and modify/delete conflict on `d.txt` (stages 1/2, no stage 3).
fn csr04_setup_conflict_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr04 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("f.txt"), "base\n").expect("write libra base f.txt");
    fs::write(lp.join("d.txt"), "d\n").expect("write libra base d.txt");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "d.txt"], lp),
        "libra add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit base",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "ours"], lp),
        "libra create ours",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "theirs"], lp),
        "libra create theirs",
    );
    fs::write(lp.join("f.txt"), "theirs\n").expect("write libra theirs f.txt");
    fs::remove_file(lp.join("d.txt")).expect("remove libra theirs d.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add theirs");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], lp),
        "libra commit theirs",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "ours"], lp),
        "libra checkout ours",
    );
    fs::write(lp.join("f.txt"), "ours\n").expect("write libra ours f.txt");
    fs::write(lp.join("d.txt"), "d2\n").expect("write libra ours d.txt");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "d.txt"], lp),
        "libra add ours",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], lp),
        "libra commit ours",
    );
    let merge_out = run_libra_command(&["merge", "theirs"], lp);
    assert!(
        !merge_out.status.success(),
        "libra merge theirs must conflict"
    );

    // Precondition assertion: f.txt has stages 1/2/3, d.txt has stages 1/2 and no stage 3.
    let stage_lines = csr03_libra_index_snapshot(lp);
    for stage in [1, 2, 3] {
        assert!(
            stage_lines
                .iter()
                .any(|line| line.contains(&format!(" {stage}\tf.txt"))),
            "precondition failed: f.txt missing stage {stage}: {stage_lines:?}"
        );
    }
    for stage in [1, 2] {
        assert!(
            stage_lines
                .iter()
                .any(|line| line.contains(&format!(" {stage}\td.txt"))),
            "precondition failed: d.txt missing stage {stage}: {stage_lines:?}"
        );
    }
    assert!(
        !stage_lines.iter().any(|line| line.contains(" 3\td.txt")),
        "precondition failed: d.txt must not have stage 3: {stage_lines:?}"
    );

    let git_repo = tempdir().expect("csr04 git tempdir");
    let gp = git_repo.path();
    for args in [
        &["init", "-q", "-b", "ours", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        assert!(
            csr27a_run_git(gp, args, None).status.success(),
            "git {args:?}"
        );
    }
    fs::write(gp.join("f.txt"), "base\n").expect("write git base f.txt");
    fs::write(gp.join("d.txt"), "d\n").expect("write git base d.txt");
    assert!(
        csr27a_run_git(gp, &["add", "f.txt", "d.txt"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "base"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["checkout", "-q", "-b", "theirs"], None)
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), "theirs\n").expect("write git theirs f.txt");
    fs::remove_file(gp.join("d.txt")).expect("remove git theirs d.txt");
    assert!(csr27a_run_git(gp, &["add", "-A"], None).status.success());
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "theirs"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["checkout", "-q", "ours"], None)
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), "ours\n").expect("write git ours f.txt");
    fs::write(gp.join("d.txt"), "d2\n").expect("write git ours d.txt");
    assert!(
        csr27a_run_git(gp, &["add", "f.txt", "d.txt"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "ours"], None)
            .status
            .success()
    );
    let git_merge = csr27a_run_git(gp, &["merge", "theirs"], None);
    assert!(
        !git_merge.status.success(),
        "git merge theirs must conflict"
    );

    (libra_repo, git_repo)
}

/// CSR-04 (V1 / AC1–AC5): `--ours`, `--theirs`, `-2`, `-3` write stage 2/3 to
/// the working tree matching Git verbatim, and `--theirs --no-overlay -- d.txt`
/// deletes a modify/delete path without stage 3 while leaving index stages intact.
#[test]
fn checkout_ours_theirs_write_stage() {
    // AC1: `--ours -- f.txt`
    let git_ac1_bytes = {
        let (libra_repo, git_repo) = csr04_setup_conflict_pair();
        let g_out = csr27a_run_git(
            git_repo.path(),
            &["checkout", "--ours", "--", "f.txt"],
            None,
        );
        assert!(g_out.status.success(), "git AC1 failed");
        let expected = fs::read_to_string(git_repo.path().join("f.txt")).expect("git f.txt");

        let l_out = run_libra_command(&["checkout", "--ours", "--", "f.txt"], libra_repo.path());
        assert_cli_success(&l_out, "AC1 libra checkout --ours -- f.txt");
        let actual = fs::read_to_string(libra_repo.path().join("f.txt")).expect("libra f.txt");
        assert_eq!(actual, expected, "AC1 f.txt mismatch vs Git");
        assert_eq!(actual, "ours\n");
        expected
    };

    // AC2: `--theirs -- f.txt` (distinct from AC1 Git expectation)
    {
        let (libra_repo, git_repo) = csr04_setup_conflict_pair();
        let g_out = csr27a_run_git(
            git_repo.path(),
            &["checkout", "--theirs", "--", "f.txt"],
            None,
        );
        assert!(g_out.status.success(), "git AC2 failed");
        let expected = fs::read_to_string(git_repo.path().join("f.txt")).expect("git f.txt");
        assert_ne!(
            expected, git_ac1_bytes,
            "AC2 control: --theirs must differ from --ours"
        );

        let l_out = run_libra_command(&["checkout", "--theirs", "--", "f.txt"], libra_repo.path());
        assert_cli_success(&l_out, "AC2 libra checkout --theirs -- f.txt");
        let actual = fs::read_to_string(libra_repo.path().join("f.txt")).expect("libra f.txt");
        assert_eq!(actual, expected, "AC2 f.txt mismatch vs Git");
        assert_eq!(actual, "theirs\n");
    }

    // AC3: `-2 -- f.txt`
    {
        let (libra_repo, git_repo) = csr04_setup_conflict_pair();
        let g_out = csr27a_run_git(git_repo.path(), &["checkout", "-2", "--", "f.txt"], None);
        assert!(g_out.status.success(), "git AC3 failed");
        let expected = fs::read_to_string(git_repo.path().join("f.txt")).expect("git f.txt");

        let l_out = run_libra_command(&["checkout", "-2", "--", "f.txt"], libra_repo.path());
        assert_cli_success(&l_out, "AC3 libra checkout -2 -- f.txt");
        let actual = fs::read_to_string(libra_repo.path().join("f.txt")).expect("libra f.txt");
        assert_eq!(actual, expected, "AC3 f.txt mismatch vs Git");
    }

    // AC4: `-3 -- f.txt`
    {
        let (libra_repo, git_repo) = csr04_setup_conflict_pair();
        let g_out = csr27a_run_git(git_repo.path(), &["checkout", "-3", "--", "f.txt"], None);
        assert!(g_out.status.success(), "git AC4 failed");
        let expected = fs::read_to_string(git_repo.path().join("f.txt")).expect("git f.txt");

        let l_out = run_libra_command(&["checkout", "-3", "--", "f.txt"], libra_repo.path());
        assert_cli_success(&l_out, "AC4 libra checkout -3 -- f.txt");
        let actual = fs::read_to_string(libra_repo.path().join("f.txt")).expect("libra f.txt");
        assert_eq!(actual, expected, "AC4 f.txt mismatch vs Git");
    }

    // AC5: `--theirs --no-overlay -- d.txt` deletes d.txt from worktree and matches Git S.wt & S.idx.
    {
        let (libra_repo, git_repo) = csr04_setup_conflict_pair();
        let g_out = csr27a_run_git(
            git_repo.path(),
            &["checkout", "--theirs", "--no-overlay", "--", "d.txt"],
            None,
        );
        let l_out = run_libra_command(
            &["checkout", "--theirs", "--no-overlay", "--", "d.txt"],
            libra_repo.path(),
        );
        assert_eq!(
            l_out.status.code(),
            g_out.status.code(),
            "AC5 exit code mismatch vs Git; stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        assert!(
            !libra_repo.path().join("d.txt").exists(),
            "AC5 d.txt must be deleted from worktree"
        );
        assert_eq!(
            csr04_root_worktree_snapshot(libra_repo.path()),
            csr04_root_worktree_snapshot(git_repo.path()),
            "AC5 S.wt mismatch vs Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(libra_repo.path()),
            csr03_git_index_snapshot(git_repo.path()),
            "AC5 S.idx mismatch vs Git"
        );
    }
}

/// CSR-04 (V2 / AC6–AC7): `--ours HEAD -- f.txt` and `--theirs -b x` are
/// rejected with `LBR-CLI-002` and leave repository state unchanged.
#[test]
fn checkout_ours_theirs_rejections() {
    let (libra_repo, _git_repo) = csr04_setup_conflict_pair();
    let lp = libra_repo.path();

    let wt_before = csr04_root_worktree_snapshot(lp);
    let idx_before = csr03_libra_index_snapshot(lp);
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout)
            .trim()
            .to_string();

    // AC6: `--ours HEAD -- f.txt` -> LBR-CLI-002, state unchanged.
    {
        let out = run_libra_command(&["checkout", "--ours", "HEAD", "--", "f.txt"], lp);
        assert!(!out.status.success(), "AC6 --ours HEAD -- f.txt must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC6 expected LBR-CLI-002, got stderr: {stderr}"
        );
        assert_eq!(
            csr04_root_worktree_snapshot(lp),
            wt_before,
            "AC6 wt unchanged"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC6 idx unchanged"
        );
    }

    // AC7: `--theirs -b x` -> LBR-CLI-002, no `refs/heads/x`, state unchanged.
    {
        let out = run_libra_command(&["checkout", "--theirs", "-b", "x"], lp);
        assert!(!out.status.success(), "AC7 --theirs -b x must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC7 expected LBR-CLI-002, got stderr: {stderr}"
        );
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/x"], lp);
        assert!(!ref_check.status.success(), "AC7 must not create branch x");
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], lp).stdout)
                .trim(),
            head_before,
            "AC7 HEAD unchanged"
        );
        assert_eq!(
            csr04_root_worktree_snapshot(lp),
            wt_before,
            "AC7 wt unchanged"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC7 idx unchanged"
        );
    }
}

// =========================================================================
// CSR-05 (#704): `checkout --no-overlay <tag>` resolves lightweight & annotated tags
// =========================================================================

fn csr05_setup_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr05 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("sub")).expect("create libra sub/");
    fs::write(lp.join("file1"), "1\n").expect("write libra file1");
    fs::write(lp.join("sub/file3"), "3a\n").expect("write libra C1 sub/file3");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "sub/file3"], lp),
        "libra add C1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    assert_cli_success(&run_libra_command(&["tag", "lt"], lp), "libra tag lt");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "at", "-m", "at"], lp),
        "libra tag -a at",
    );
    fs::write(lp.join("sub/file3"), "3b\n").expect("write libra C2 sub/file3");
    fs::write(lp.join("sub/extra-file3"), "e\n").expect("write libra C2 sub/extra-file3");
    assert_cli_success(
        &run_libra_command(&["add", "sub/file3", "sub/extra-file3"], lp),
        "libra add C2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );

    let git_repo = tempdir().expect("csr05 git tempdir");
    let gp = git_repo.path();
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        assert!(
            csr27a_run_git(gp, args, None).status.success(),
            "git {args:?}"
        );
    }
    fs::create_dir_all(gp.join("sub")).expect("create git sub/");
    fs::write(gp.join("file1"), "1\n").expect("write git file1");
    fs::write(gp.join("sub/file3"), "3a\n").expect("write git C1 sub/file3");
    assert!(
        csr27a_run_git(gp, &["add", "file1", "sub/file3"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    assert!(csr27a_run_git(gp, &["tag", "lt"], None).status.success());
    assert!(
        csr27a_run_git(gp, &["tag", "-a", "at", "-m", "at"], None)
            .status
            .success()
    );
    fs::write(gp.join("sub/file3"), "3b\n").expect("write git C2 sub/file3");
    fs::write(gp.join("sub/extra-file3"), "e\n").expect("write git C2 sub/extra-file3");
    assert!(
        csr27a_run_git(gp, &["add", "sub/file3", "sub/extra-file3"], None)
            .status
            .success()
    );
    assert!(
        csr27a_run_git(gp, &["commit", "-q", "-m", "C2"], None)
            .status
            .success()
    );

    (libra_repo, git_repo)
}

fn csr05_worktree_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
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
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .expect("strip prefix")
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((rel, fs::read(&path).expect("read file")));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// CSR-05 (V1 / AC1–AC4; #704): `checkout --no-overlay <tag>` resolves both
/// lightweight (`lt`) and annotated (`at`) tags to their target commit tree,
/// restores matching glob paths (`*file3`), removes tracked paths missing from
/// the source tree from both worktree and index, and works identically with or
/// without `--`.
#[test]
fn no_overlay_tag_source() {
    // AC1: lightweight tag `lt -- '*file3'` restores `sub/file3` to `3a\n`.
    {
        let (libra_repo, git_repo) = csr05_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let l_out = run_libra_command(&["checkout", "--no-overlay", "lt", "--", "*file3"], lp);
        assert_cli_success(&l_out, "CSR-05 AC1 lightweight tag");
        let g_out = csr27a_run_git(
            gp,
            &["checkout", "--no-overlay", "lt", "--", "*file3"],
            None,
        );
        assert!(g_out.status.success(), "git AC1");

        assert_eq!(
            fs::read(lp.join("sub/file3")).expect("libra sub/file3"),
            b"3a\n"
        );
        assert_eq!(
            fs::read(lp.join("sub/file3")).expect("libra sub/file3"),
            fs::read(gp.join("sub/file3")).expect("git sub/file3"),
            "AC1 sub/file3 must match Git"
        );
        assert_eq!(
            csr05_worktree_snapshot(lp),
            csr05_worktree_snapshot(gp),
            "AC1 worktree snapshot must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC1 index snapshot must match Git"
        );
    }

    // AC2 & AC3: annotated tag `at -- '*file3'` restores `sub/file3` and deletes
    // tracked `sub/extra-file3` from both worktree and index.
    {
        let (libra_repo, git_repo) = csr05_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        // Fixture control (AC2): annotated tag object OID != C1 commit OID.
        let c1_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "lt"], lp).stdout)
            .trim()
            .to_string();
        let at_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "at"], lp).stdout)
            .trim()
            .to_string();
        assert_ne!(
            at_oid, c1_oid,
            "annotated tag 'at' OID must differ from C1 commit OID"
        );

        let l_out = run_libra_command(&["checkout", "--no-overlay", "at", "--", "*file3"], lp);
        assert_cli_success(&l_out, "CSR-05 AC2/AC3 annotated tag");
        let g_out = csr27a_run_git(
            gp,
            &["checkout", "--no-overlay", "at", "--", "*file3"],
            None,
        );
        assert!(g_out.status.success(), "git AC2/AC3");

        assert_eq!(
            fs::read(lp.join("sub/file3")).expect("libra sub/file3"),
            b"3a\n"
        );
        assert!(
            !lp.join("sub/extra-file3").exists(),
            "AC3 must delete sub/extra-file3 from worktree"
        );
        assert_eq!(
            csr05_worktree_snapshot(lp),
            csr05_worktree_snapshot(gp),
            "AC3 worktree snapshot must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC3 index snapshot must match Git"
        );
    }

    // AC4: without `--`, `libra checkout --no-overlay at '*file3'` matches AC3.
    {
        let (libra_repo, git_repo) = csr05_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let l_out = run_libra_command(&["checkout", "--no-overlay", "at", "*file3"], lp);
        assert_cli_success(&l_out, "CSR-05 AC4 without --");
        let g_out = csr27a_run_git(gp, &["checkout", "--no-overlay", "at", "*file3"], None);
        assert!(g_out.status.success(), "git AC4");

        assert!(
            !lp.join("sub/extra-file3").exists(),
            "AC4 must delete sub/extra-file3 from worktree"
        );
        assert_eq!(
            csr05_worktree_snapshot(lp),
            csr05_worktree_snapshot(gp),
            "AC4 worktree snapshot must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC4 index snapshot must match Git"
        );
    }
}

/// CSR-05 (V2 / AC5; #704): `checkout --no-overlay nosuch -- '*file3'` is
/// rejected with `LBR-CLI-003` and leaves worktree, index, and refs unchanged.
#[test]
fn no_overlay_invalid_tag_rejected() {
    let (libra_repo, _git_repo) = csr05_setup_pair();
    let lp = libra_repo.path();

    let wt_before = csr05_worktree_snapshot(lp);
    let idx_before = csr03_libra_index_snapshot(lp);
    let refs_before =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], lp).stdout).into_owned();

    let out = run_libra_command(&["checkout", "--no-overlay", "nosuch", "--", "*file3"], lp);
    assert!(!out.status.success(), "AC5 invalid tag must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CLI-003"),
        "AC5 expected Error-Code: LBR-CLI-003, got stderr:\n{stderr}"
    );
    assert_eq!(
        csr05_worktree_snapshot(lp),
        wt_before,
        "AC5 worktree unchanged"
    );
    assert_eq!(
        csr03_libra_index_snapshot(lp),
        idx_before,
        "AC5 index unchanged"
    );
    let refs_after =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], lp).stdout).into_owned();
    assert_eq!(refs_after, refs_before, "AC5 refs unchanged");
}
