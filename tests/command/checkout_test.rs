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

    // Second commit modifying `base.txt` so checking out the earlier commit
    // (`HEAD~1`) conflicts with local uncommitted changes to `base.txt`.
    test::ensure_file("base.txt", Some("base-v2"));
    add::execute_safe(
        AddArgs::try_parse_from(["add", "base.txt"]).unwrap(),
        &OutputConfig::default(),
    )
    .await
    .expect("add base v2 should succeed");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("second".into()),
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
    .expect("second commit should succeed");

    // Stage an uncommitted change to `base.txt` (which differs between HEAD and HEAD~1).
    test::ensure_file("base.txt", Some("local-dirty"));
    add::execute_safe(
        AddArgs::try_parse_from(["add", "base.txt"]).unwrap(),
        &OutputConfig::default(),
    )
    .await
    .expect("add dirty file should succeed");

    // Same-commit `checkout -b same` preserves dirty changes (Git parity / CSR2-12).
    checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "-b", "same"]).unwrap(),
        &OutputConfig::default(),
    )
    .await
    .expect("same-commit checkout -b should preserve local changes");

    // Switching to an older commit (`HEAD~1`) that modifies `base.txt` must fail.
    let result = checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "-b", "new", "HEAD~1"]).unwrap(),
        &OutputConfig::default(),
    )
    .await;
    assert!(
        result.is_err(),
        "checkout -b to conflicting commit should fail when worktree is dirty"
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

    checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "-b", "other"]).unwrap(),
        &OutputConfig::default(),
    )
    .await
    .expect("create other branch");
    test::ensure_file("base.txt", Some("other base"));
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
    .expect("stage other base.txt");
    commit::execute_safe(
        commit::CommitArgs {
            message: Some("other change".into()),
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
    .expect("commit on other");
    checkout::execute_safe(
        CheckoutArgs::try_parse_from(["checkout", "main"]).unwrap(),
        &OutputConfig::default(),
    )
    .await
    .expect("switch back to main");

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
        err.message().contains("would be overwritten by checkout"),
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
fn test_checkout_head_rejects_staged_new_path_without_mutation() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("candidate.txt"), "staged content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "candidate.txt"], p),
        "add staged-new candidate",
    );

    let snapshot = || {
        let status = run_libra_command(&["status", "--porcelain", "-z"], p);
        assert_cli_success(&status, "snapshot status");
        let index = run_libra_command(&["ls-files", "--stage"], p);
        assert_cli_success(&index, "snapshot index");
        (
            status.stdout,
            index.stdout,
            std::fs::read(p.join("candidate.txt")).unwrap(),
        )
    };
    let before = snapshot();

    let output = run_libra_command(&["checkout", "HEAD", "--", "candidate.txt"], p);
    assert!(!output.status.success(), "unmatched HEAD path must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pathspec 'candidate.txt' did not match any files"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(snapshot(), before, "failed checkout must not mutate state");

    std::fs::write(p.join("candidate.txt"), "worktree edit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "candidate.txt"], p),
        "checkout staged-new path from index",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("candidate.txt")).unwrap(),
        "staged content\n"
    );

    assert_cli_success(
        &run_libra_command(
            &["checkout", "--no-overlay", "HEAD", "--", "candidate.txt"],
            p,
        ),
        "no-overlay removes source-missing staged-new path",
    );
    assert!(!p.join("candidate.txt").exists());
    let index = run_libra_command(&["ls-files", "--stage"], p);
    assert_cli_success(&index, "index after no-overlay");
    assert!(!String::from_utf8_lossy(&index.stdout).contains("candidate.txt"));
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

    // HEAD is now detached, not on a branch (`branch --show-current` stays
    // silent on detached HEAD, matching Git, and `symbolic-ref HEAD` fails).
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&cur, "branch --show-current on detached HEAD");
    let cur_out = String::from_utf8_lossy(&cur.stdout);
    assert!(
        cur_out.trim().is_empty(),
        "branch --show-current should be empty when HEAD is detached, got: {cur_out:?}"
    );
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert!(
        !sym.status.success(),
        "symbolic-ref HEAD must fail when HEAD is detached"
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
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    std::fs::write(p.join("x.txt"), "x2\n").unwrap();
    std::fs::write(p.join(literal_name), "star2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "checkout", "--", literal_name], p),
        "checkout literal",
    );
    assert_eq!(
        std::fs::read_to_string(p.join(literal_name)).unwrap(),
        "star\n"
    );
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

    // `-B <current> <start>` moves the checked-out branch AND restores index + worktree.
    let out = run_libra_command(&["checkout", "-B", "main", &first], root);
    assert_cli_success(&out, "checkout -B main <oid>");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        first,
        "-B <start> re-points the current branch"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        first,
        "-B <start> moves HEAD commit with the current branch"
    );
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
        "a\n"
    );
    assert!(
        !root.join("b.txt").exists(),
        "-B <start> must remove files added after the target commit"
    );
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status, "status --porcelain after -B <current> <start>");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "index and worktree must match target commit cleanly, got: {}",
        String::from_utf8_lossy(&status.stdout)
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
        let (temp, _orig_tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let repo = temp.path().join("repo");
        // Advance `upstream` so `probe.ps1` differs between `main` and `upstream`:
        // under Git 2-way merge (`CSR-18`/`CSR-20`), a clean CRLF representation
        // still switches cleanly while a real edit to `probe.ps1` is refused.
        i1062_ok(&repo, &["checkout", "upstream"]);
        std::fs::write(repo.join("probe.ps1"), b"one\ntwo\nupstream\n").unwrap();
        i1062_ok(&repo, &["add", "probe.ps1"]);
        i1062_ok(&repo, &["commit", "--no-verify", "-m", "upstream probe"]);
        let tip = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        i1062_ok(&repo, &["checkout", "main"]);
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            std::fs::write(repo.join(name), b"one\r\ntwo\r\n").unwrap();
        }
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

// CSR2-03 (#676): unified Git 2-way merge from unborn HEAD.
// Non-conflicting staged-only paths (absent from target tree) carry over
// staged; genuine target-tree conflicts still exit 128 (`LBR-CONFLICT-002`)
// and keep HEAD on the unborn orphan branch.
#[test]
fn i676_ac09_nonmatching_index_exits_128() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    // Conflicting staged content on tracked target path `f` must fail closed.
    fs::write(repo.path().join("f"), "conflicting\n").expect("write conflicting f");
    assert_cli_success(
        &run_libra_command(&["add", "f"], repo.path()),
        "stage conflicting f",
    );
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i676_ac10_nonmatching_index_code_lbr_conflict_002() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "conflicting\n").expect("write conflicting f");
    assert_cli_success(
        &run_libra_command(&["add", "f"], repo.path()),
        "stage conflicting f",
    );
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn i676_ac11_nonmatching_index_keeps_head() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "conflicting\n").expect("write conflicting f");
    assert_cli_success(
        &run_libra_command(&["add", "f"], repo.path()),
        "stage conflicting f",
    );
    let _ = run_libra_command(&["checkout", "main"], repo.path());
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "orphan");
}

#[test]
fn i676_ac12_detach_equivalent_unborn_succeeds() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "--detach", "main"], repo.path());
    assert_cli_success(&out, "checkout --detach main from equivalent unborn");
    assert_eq!(csr_libra_rev_parse(repo.path(), "HEAD"), main_oid);
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert!(String::from_utf8_lossy(&cur.stdout).trim().is_empty());
}

#[test]
fn i676_ac13_unborn_staged_only_extra_path_preserved() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("extra.txt"), "extra\n").expect("write extra.txt");
    assert_cli_success(
        &run_libra_command(&["add", "extra.txt"], repo.path()),
        "add extra.txt",
    );
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_cli_success(&out, "checkout main preserving extra.txt");
    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("A  extra.txt"),
        "expected staged extra.txt preserved, got:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn i676_ac14_detach_unborn_preserves_staged_world_tc0321() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("world"), "world\n").expect("write world");
    assert_cli_success(
        &run_libra_command(&["add", "world"], repo.path()),
        "add world",
    );
    let out = run_libra_command(&["checkout", "--detach", "main"], repo.path());
    assert_cli_success(&out, "checkout --detach main with staged world");
    assert_eq!(csr_libra_rev_parse(repo.path(), "HEAD"), main_oid);
    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("A  world"),
        "expected staged world preserved, got:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn i676_ac15_matching_index_dirty_worktree_preserves_edit() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    fs::write(repo.path().join("f"), "dirty\n").expect("modify f");
    let out = run_libra_command(&["checkout", "main"], repo.path());
    assert_cli_success(&out, "checkout main preserving dirty worktree edit");
    assert_eq!(
        fs::read_to_string(repo.path().join("f")).expect("read f"),
        "dirty\n"
    );
    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains(" M f"),
        "expected unstaged edit preserved, got:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn i676_ac18_switch_equivalent_unborn_succeeds() {
    let repo = tempdir().expect("tempdir");
    i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&out, "switch main from equivalent unborn");
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), "main");
}

#[test]
fn i676_ac21_raw_oid_equivalent_unborn_succeeds() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", &main_oid], repo.path());
    assert_cli_success(&out, "checkout raw oid from equivalent unborn");
    assert_eq!(csr_libra_rev_parse(repo.path(), "HEAD"), main_oid);
}

#[test]
fn i676_ac24_tag_equivalent_unborn_succeeds() {
    let repo = tempdir().expect("tempdir");
    let main_oid = i676_setup_equivalent_orphan_fixture(repo.path());
    let out = run_libra_command(&["checkout", "v676"], repo.path());
    assert_cli_success(&out, "checkout tag from equivalent unborn");
    assert_eq!(csr_libra_rev_parse(repo.path(), "HEAD"), main_oid);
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

// =========================================================================
// Shared Phase-2 CSR helpers (dual-backend SQLite + Redb compatible)
// =========================================================================

#[derive(Debug, PartialEq, Eq)]
struct CsrRepoSnapshot {
    wt: Vec<(String, String, Vec<u8>)>,
    idx: Vec<(String, u8, u32, String, bool, bool, bool)>,
    refs: String,
    head_sym: String,
    head_oid: String,
    reflog: String,
    config: String,
}

fn csr_run_git_bytes(
    root: &Path,
    args: &[&str],
    stdin_data: Option<&[u8]>,
) -> std::process::Output {
    use std::io::Write as _;
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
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
        .env("GIT_COMMITTER_DATE", "1700000000 +0000");
    if let Some(input) = stdin_data {
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git");
        child
            .stdin
            .as_mut()
            .expect("git stdin")
            .write_all(input)
            .expect("write git stdin");
        child.wait_with_output().expect("wait git")
    } else {
        cmd.output().expect("git")
    }
}

fn csr_init_git_repo(root: &Path) {
    for args in [
        &["init", "-q", "-b", "main", "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        let out = csr_run_git_bytes(root, args, None);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Worktree snapshot using `symlink_metadata` (does not follow symlinks),
/// excluding repository metadata (`.libra`, `.git`, `.libra-test-home`).
fn csr_worktree_snapshot(root: &Path) -> Vec<(String, String, Vec<u8>)> {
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

/// Full `.libra/index` snapshot including stage, mode, hash, and flags.
fn csr_libra_index_entries(root: &Path) -> Vec<(String, u8, u32, String, bool, bool, bool)> {
    let idx = git_internal::internal::index::Index::load(root.join(".libra/index"))
        .expect("load .libra/index");
    let mut rows = Vec::new();
    for stage in 0u8..=3u8 {
        for entry in idx.tracked_entries(stage) {
            rows.push((
                entry.name.clone(),
                stage,
                entry.mode,
                entry.hash.to_string(),
                entry.flags.assume_valid,
                entry.flags.skip_worktree,
                entry.flags.intent_to_add,
            ));
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    rows
}

fn csr_libra_snapshot(root: &Path) -> CsrRepoSnapshot {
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
    let reflog =
        String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], root).stdout)
            .into_owned();
    let config = String::from_utf8_lossy(&run_libra_command(&["config", "--list"], root).stdout)
        .into_owned();
    CsrRepoSnapshot {
        wt: csr_worktree_snapshot(root),
        idx: csr_libra_index_entries(root),
        refs,
        head_sym,
        head_oid,
        reflog,
        config,
    }
}

fn csr_libra_config_get(root: &Path, key: &str) -> Option<String> {
    let out = run_libra_command(&["config", "--get", key], root);
    if out.status.success() {
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!val.is_empty()).then_some(val)
    } else {
        None
    }
}

fn csr_git_config_get(root: &Path, key: &str) -> Option<String> {
    let out = csr_run_git_bytes(root, &["config", "--get", key], None);
    if out.status.success() {
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!val.is_empty()).then_some(val)
    } else {
        None
    }
}

fn csr_extract_status_tracking_paragraph(stdout: &str) -> String {
    let mut lines = Vec::new();
    let mut started = false;
    for line in stdout.lines() {
        if !started {
            if line.starts_with("Your branch") {
                started = true;
                lines.push(line);
            }
        } else if line.trim().is_empty() {
            break;
        } else {
            lines.push(line);
        }
    }
    lines.join("\n")
}

// =========================================================================
// CSR-06 (#705): `checkout --no-progress .` path disambiguation & progress flags
// =========================================================================

fn csr06_setup_pair(delete_sub_b: bool) -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr06 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("sub")).expect("create libra sub/");
    fs::write(lp.join("a.txt"), "A\n").expect("write libra a.txt");
    fs::write(lp.join("sub/b.txt"), "B\n").expect("write libra sub/b.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "sub/b.txt"], lp),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit",
    );
    fs::remove_file(lp.join("a.txt")).expect("remove libra a.txt");
    if delete_sub_b {
        fs::remove_file(lp.join("sub/b.txt")).expect("remove libra sub/b.txt");
    }
    fs::write(lp.join("u.txt"), "U\n").expect("write libra u.txt");

    let git_repo = tempdir().expect("csr06 git tempdir");
    let gp = git_repo.path();
    csr_init_git_repo(gp);
    fs::create_dir_all(gp.join("sub")).expect("create git sub/");
    fs::write(gp.join("a.txt"), "A\n").expect("write git a.txt");
    fs::write(gp.join("sub/b.txt"), "B\n").expect("write git sub/b.txt");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt", "sub/b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "init"], None)
            .status
            .success()
    );
    fs::remove_file(gp.join("a.txt")).expect("remove git a.txt");
    if delete_sub_b {
        fs::remove_file(gp.join("sub/b.txt")).expect("remove git sub/b.txt");
    }
    fs::write(gp.join("u.txt"), "U\n").expect("write git u.txt");

    (libra_repo, git_repo)
}

/// CSR-06 (V1 / AC1–AC5; #705): `.` disambiguates as a pathspec (from both
/// repo root and subdirectories) without entering branch switching, and
/// `--no-progress`, `--quiet --progress`, and `--progress` are accepted.
#[test]
fn restore_deleted_with_untracked_present() {
    // AC1 & AC2: `libra checkout --no-progress .` restores `a.txt`, preserves
    // `u.txt` & `sub/b.txt`, matches Git `S.wt`/`S.idx`, and leaves refs/reflog/idx untouched.
    {
        let (libra_repo, git_repo) = csr06_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let before = csr_libra_snapshot(lp);
        let l_out = run_libra_command(&["checkout", "--no-progress", "."], lp);
        assert_cli_success(&l_out, "CSR-06 AC1 libra checkout --no-progress .");
        let g_out = csr_run_git_bytes(gp, &["checkout", "--no-progress", "."], None);
        assert!(g_out.status.success(), "git AC1 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC1 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC1 index entries/flags unchanged");
        assert_eq!(after.refs, before.refs, "AC2 refs must not change");
        assert_eq!(after.head_sym, before.head_sym, "AC2 HEAD must not change");
        assert_eq!(after.reflog, before.reflog, "AC2 reflog must not change");
        assert_eq!(after.config, before.config, "AC2 config must not change");
    }

    // AC3: `libra checkout --quiet --progress .` matches Git.
    {
        let (libra_repo, git_repo) = csr06_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let before = csr_libra_snapshot(lp);
        let l_out = run_libra_command(&["checkout", "--quiet", "--progress", "."], lp);
        assert_cli_success(&l_out, "CSR-06 AC3 libra checkout --quiet --progress .");
        let g_out = csr_run_git_bytes(gp, &["checkout", "--quiet", "--progress", "."], None);
        assert!(g_out.status.success(), "git AC3 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC3 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC3 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC3 index unchanged");
    }

    // AC4: `libra checkout --progress .` matches Git.
    {
        let (libra_repo, git_repo) = csr06_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let before = csr_libra_snapshot(lp);
        let l_out = run_libra_command(&["checkout", "--progress", "."], lp);
        assert_cli_success(&l_out, "CSR-06 AC4 libra checkout --progress .");
        let g_out = csr_run_git_bytes(gp, &["checkout", "--progress", "."], None);
        assert!(g_out.status.success(), "git AC4 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC4 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC4 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC4 index unchanged");
    }

    // AC5: running `libra checkout --no-progress .` from `sub/` restores only
    // `sub/b.txt` and leaves root `a.txt` deleted.
    {
        let (libra_repo, git_repo) = csr06_setup_pair(true);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let l_out = run_libra_command(&["checkout", "--no-progress", "."], &lp.join("sub"));
        assert_cli_success(&l_out, "CSR-06 AC5 libra checkout --no-progress . in sub/");
        let g_out = csr_run_git_bytes(&gp.join("sub"), &["checkout", "--no-progress", "."], None);
        assert!(g_out.status.success(), "git AC5 failed");

        assert!(
            lp.join("sub/b.txt").exists(),
            "AC5 sub/b.txt must be restored"
        );
        assert!(!lp.join("a.txt").exists(), "AC5 a.txt must stay deleted");
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC5 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC5 index must match Git"
        );
    }
}

// =========================================================================
// CSR-07 (#706): reject `checkout --detach` combined with `-b`/`-B`/`--orphan`
// =========================================================================

fn csr07_setup_pair() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let libra_repo = tempdir().expect("csr07 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), "1").expect("write libra a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    let c1_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], lp),
        "libra branch topic at C1",
    );
    fs::write(lp.join("b.txt"), "2").expect("write libra b.txt");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], lp), "libra add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );

    let git_repo = tempdir().expect("csr07 git tempdir");
    let gp = git_repo.path();
    csr_init_git_repo(gp);
    fs::write(gp.join("a.txt"), "1").expect("write git a.txt");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["branch", "topic"], None)
            .status
            .success()
    );
    fs::write(gp.join("b.txt"), "2").expect("write git b.txt");
    assert!(
        csr_run_git_bytes(gp, &["add", "b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C2"], None)
            .status
            .success()
    );

    (libra_repo, git_repo, c1_oid)
}

/// CSR-07 (V1 / AC1–AC4; #706): `--detach` with `-b`/`-B`/`--orphan` fails
/// with `LBR-CLI-002` leaving repository state untouched; standalone
/// `--detach topic` detaches HEAD at C1 and matches Git worktree & index.
#[test]
fn detach_incompatible_with_branch_create() {
    // AC1: `--detach -b foo`
    // AC2: `--detach -B foo`
    // AC3: `--detach --orphan foo`
    for (label, args) in [
        (
            "AC1 --detach -b foo",
            &["checkout", "--detach", "-b", "foo"][..],
        ),
        (
            "AC2 --detach -B foo",
            &["checkout", "--detach", "-B", "foo"][..],
        ),
        (
            "AC3 --detach --orphan foo",
            &["checkout", "--detach", "--orphan", "foo"][..],
        ),
    ] {
        let (libra_repo, _git_repo, _c1) = csr07_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);

        let out = run_libra_command(args, lp);
        assert!(!out.status.success(), "{label} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label} expected Error-Code: LBR-CLI-002, got stderr:\n{stderr}"
        );
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/foo"], lp);
        assert!(
            !ref_check.status.success(),
            "{label} must not create refs/heads/foo"
        );
        let after = csr_libra_snapshot(lp);
        assert_eq!(
            after, before,
            "{label} repository snapshot S must be unchanged"
        );
    }

    // AC4: standalone `libra checkout --detach topic` detaches at C1 and drops `b.txt`.
    {
        let (libra_repo, git_repo, c1_oid) = csr07_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let l_out = run_libra_command(&["checkout", "--detach", "topic"], lp);
        assert_cli_success(&l_out, "CSR-07 AC4 libra checkout --detach topic");
        let g_out = csr_run_git_bytes(gp, &["checkout", "--detach", "topic"], None);
        assert!(g_out.status.success(), "git AC4 failed");

        let sym = run_libra_command(&["symbolic-ref", "HEAD"], lp);
        assert!(!sym.status.success(), "AC4 HEAD must be detached");
        let head_oid =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
                .trim()
                .to_string();
        assert_eq!(head_oid, c1_oid, "AC4 HEAD must equal C1");
        assert!(!lp.join("b.txt").exists(), "AC4 b.txt must be removed");
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC4 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC4 index must match Git"
        );
    }
}

// =========================================================================
// I1268-01 (#1268): fail-closed checkout argument validation and diagnostics
// =========================================================================

fn i1268_setup_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("i1268 tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    for (path, contents) in [
        ("file1", "file 1\n"),
        ("one.t", "one\n"),
        ("one.two", "two\n"),
    ] {
        fs::write(root.join(path), contents).expect("write i1268 fixture");
    }
    assert_cli_success(
        &run_libra_command(&["add", "file1", "one.t", "one.two"], root),
        "i1268 add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "i1268 commit",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch1"], root),
        "i1268 branch1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], root), "i1268 tag v1");
    repo
}

fn i1268_assert_rejection_without_mutation(
    root: &Path,
    args: &[&str],
    expected_message: &str,
    expected_code: &str,
    absent_branch: Option<&str>,
) {
    let before = csr_libra_snapshot(root);
    let out = run_libra_command(args, root);
    assert_eq!(
        out.status.code(),
        Some(128),
        "{args:?} must exit 128; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "{args:?} must keep stdout empty; stdout={}",
        String::from_utf8_lossy(&out.stdout)
    );

    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        human,
        format!("fatal: {expected_message}\nError-Code: {expected_code}"),
        "{args:?} human diagnostic mismatch"
    );
    assert_eq!(report.message, expected_message, "{args:?} JSON message");
    assert_eq!(report.error_code, expected_code, "{args:?} stable code");
    assert_eq!(report.category, "cli", "{args:?} error category");
    assert_eq!(report.exit_code, 128, "{args:?} JSON exit code");
    assert_eq!(report.severity, "fatal", "{args:?} JSON severity");
    assert!(
        report.hints.is_empty(),
        "{args:?} must not add a Libra-only hint: {:?}",
        report.hints
    );

    if let Some(branch) = absent_branch {
        let reference = format!("refs/heads/{branch}");
        let ref_check = run_libra_command(&["show-ref", "--verify", &reference], root);
        assert!(
            !ref_check.status.success(),
            "{args:?} must not create {reference}"
        );
    }
    assert_eq!(
        csr_libra_snapshot(root),
        before,
        "{args:?} must preserve worktree, index, refs, HEAD, reflog, and config"
    );
}

#[test]
fn i1268_detach_rejects_paths_without_mutation() {
    for args in [
        &["checkout", "--detach", "v1", "one.two"][..],
        &["checkout", "--detach", "v1", "--", "one.two"][..],
    ] {
        let repo = i1268_setup_repo();
        i1268_assert_rejection_without_mutation(
            repo.path(),
            args,
            "git checkout: --detach does not take a path argument 'one.two'",
            "LBR-CLI-002",
            None,
        );
    }
}

#[test]
fn i1268_orphan_rejects_tracking_without_mutation() {
    for args in [
        &["checkout", "--orphan", "new", "-t", "main"][..],
        &["checkout", "--orphan", "new", "--track", "main"][..],
    ] {
        let repo = i1268_setup_repo();
        i1268_assert_rejection_without_mutation(
            repo.path(),
            args,
            "'--orphan' cannot be used with '-t'",
            "LBR-CLI-002",
            Some("new"),
        );
    }
}

#[test]
fn i1268_branch_path_conflicts_match_git_without_mutation() {
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["checkout", "--track", "-b", "branch2", "main", "one.t"],
            "'--track' cannot be used with updating paths",
            "branch2",
        ),
        (
            &["checkout", "-t", "-b", "branch2", "main", "--", "one.t"],
            "'--track' cannot be used with updating paths",
            "branch2",
        ),
        (
            &["checkout", "-b", "branch5", "branch1", "file1"],
            "Cannot update paths and switch to branch 'branch5' at the same time.",
            "branch5",
        ),
        (
            &["checkout", "-B", "branch5", "branch1", "file1"],
            "Cannot update paths and switch to branch 'branch5' at the same time.",
            "branch5",
        ),
        (
            &["checkout", "--orphan", "new", "main", "one.t"],
            "Cannot update paths and switch to branch 'new' at the same time.",
            "new",
        ),
    ];
    for &(args, message, branch) in cases {
        let repo = i1268_setup_repo();
        i1268_assert_rejection_without_mutation(
            repo.path(),
            args,
            message,
            "LBR-CLI-002",
            Some(branch),
        );
    }
}

#[test]
fn i1268_branch_create_rejects_non_commit_start_without_mutation() {
    for args in [
        &["checkout", "-b", "branch4", "file1"][..],
        &["checkout", "-B", "branch4", "file1"][..],
        &["checkout", "--track", "-b", "branch4", "file1"][..],
    ] {
        let repo = i1268_setup_repo();
        i1268_assert_rejection_without_mutation(
            repo.path(),
            args,
            "'file1' is not a commit and a branch 'branch4' cannot be created from it",
            "LBR-CLI-003",
            Some("branch4"),
        );
    }
}

// =========================================================================
// CSR-08 & CSR-28 (#707): checkout tracking status output, status alignment,
// and suppression/JSON/missing-upstream degradation
// =========================================================================

struct Csr08Fixture {
    _root: tempfile::TempDir,
    origin_dir: std::path::PathBuf,
    libra_dir: std::path::PathBuf,
    git_dir: std::path::PathBuf,
}

fn csr08_setup_fixture(ahead: bool, behind: bool) -> Csr08Fixture {
    let root = tempdir().expect("csr08 root tempdir");
    let origin_dir = root.path().join("origin");
    let libra_dir = root.path().join("libra_repo");
    let git_dir = root.path().join("git_repo");
    fs::create_dir_all(&origin_dir).expect("mkdir origin");
    fs::create_dir_all(&libra_dir).expect("mkdir libra_repo");
    fs::create_dir_all(&git_dir).expect("mkdir git_repo");

    // Remote repo O: main at C0 (`a.txt`="a\n").
    csr_init_git_repo(&origin_dir);
    fs::write(origin_dir.join("a.txt"), "a\n").expect("write origin a.txt");
    assert!(
        csr_run_git_bytes(&origin_dir, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&origin_dir, &["commit", "-q", "-m", "C0"], None)
            .status
            .success()
    );
    let origin_str = origin_dir.to_string_lossy().into_owned();

    // Libra repo R: init, commit Cr (`r.txt`="r\n") on main, add remote & fetch.
    init_repo_via_cli(&libra_dir);
    configure_identity_via_cli(&libra_dir);
    fs::write(libra_dir.join("r.txt"), "r\n").expect("write libra r.txt");
    assert_cli_success(
        &run_libra_command(&["add", "r.txt"], &libra_dir),
        "libra add r.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Cr", "--no-verify"], &libra_dir),
        "libra commit Cr",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &origin_str], &libra_dir),
        "libra remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &libra_dir),
        "libra fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic", "origin/main"], &libra_dir),
        "libra branch topic origin/main",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.topic.remote", "origin"],
            &libra_dir,
        ),
        "libra set topic remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.topic.merge", "refs/heads/main"],
            &libra_dir,
        ),
        "libra set topic merge",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "base0", "origin/main"], &libra_dir),
        "libra branch base0",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "lt", "origin/main"], &libra_dir),
        "libra branch lt",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.lt.remote", "."], &libra_dir),
        "libra set lt remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.lt.merge", "refs/heads/base0"],
            &libra_dir,
        ),
        "libra set lt merge",
    );

    // Git mirror repo G with identical steps.
    csr_init_git_repo(&git_dir);
    fs::write(git_dir.join("r.txt"), "r\n").expect("write git r.txt");
    assert!(
        csr_run_git_bytes(&git_dir, &["add", "r.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["commit", "-q", "-m", "Cr"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["remote", "add", "origin", &origin_str], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["fetch", "-q", "origin"], None)
            .status
            .success()
    );
    for args in [
        &["branch", "topic", "origin/main"][..],
        &["config", "branch.topic.remote", "origin"][..],
        &["config", "branch.topic.merge", "refs/heads/main"][..],
        &["branch", "base0", "origin/main"][..],
        &["branch", "lt", "origin/main"][..],
        &["config", "branch.lt.remote", "."][..],
        &["config", "branch.lt.merge", "refs/heads/base0"][..],
    ] {
        assert!(
            csr_run_git_bytes(&git_dir, args, None).status.success(),
            "git setup {args:?}"
        );
    }

    if ahead {
        assert_cli_success(
            &run_libra_command(&["switch", "topic"], &libra_dir),
            "libra switch topic",
        );
        fs::write(libra_dir.join("t.txt"), "t\n").expect("write libra t.txt");
        assert_cli_success(
            &run_libra_command(&["add", "t.txt"], &libra_dir),
            "libra add t.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "t1", "--no-verify"], &libra_dir),
            "libra commit t1",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "main"], &libra_dir),
            "libra switch main",
        );

        assert!(
            csr_run_git_bytes(&git_dir, &["checkout", "-q", "topic"], None)
                .status
                .success()
        );
        fs::write(git_dir.join("t.txt"), "t\n").expect("write git t.txt");
        assert!(
            csr_run_git_bytes(&git_dir, &["add", "t.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&git_dir, &["commit", "-q", "-m", "t1"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&git_dir, &["checkout", "-q", "main"], None)
                .status
                .success()
        );
    }

    if behind {
        fs::write(origin_dir.join("o.txt"), "o\n").expect("write origin o.txt");
        assert!(
            csr_run_git_bytes(&origin_dir, &["add", "o.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&origin_dir, &["commit", "-q", "-m", "o1"], None)
                .status
                .success()
        );
        assert_cli_success(
            &run_libra_command(&["fetch", "origin"], &libra_dir),
            "libra fetch origin after o1",
        );
        assert!(
            csr_run_git_bytes(&git_dir, &["fetch", "-q", "origin"], None)
                .status
                .success()
        );
    }

    Csr08Fixture {
        _root: root,
        origin_dir,
        libra_dir,
        git_dir,
    }
}

/// CSR-08 (V1 / AC1–AC8; #707 part 1/2): `checkout <branch>` prints Git-aligned
/// ahead/behind/up-to-date/diverged tracking status (including local `.`
/// upstream) on stdout, sends `Switched to branch '...'` to stderr only, and
/// aligns `libra status` behind/diverged tracking paragraphs with Git.
#[test]
fn checkout_prints_tracking_status() {
    // AC1 & AC6: up-to-date remote upstream + `Switched to branch` on stderr only.
    let ac1_git_stdout = {
        let fx = csr08_setup_fixture(false, false);
        let l_out = run_libra_command(&["checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-08 AC1 libra checkout topic");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC1 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout).into_owned();
        let l_stderr = String::from_utf8_lossy(&l_out.stderr).into_owned();
        let g_stdout = String::from_utf8_lossy(&g_out.stdout).replace("git ", "libra ");

        assert_eq!(l_stdout, g_stdout, "AC1 stdout must match Git");
        assert!(
            l_stderr.contains("Switched to branch 'topic'"),
            "AC6 stderr must contain Switched to branch 'topic', got: {l_stderr:?}"
        );
        assert!(
            !l_stdout.contains("Switched to branch"),
            "AC6 stdout must not contain Switched to branch, got: {l_stdout:?}"
        );
        // Switch result gate
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/topic"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC1 index must match Git"
        );
        g_stdout
    };

    // AC2: up-to-date local upstream (`remote = .`).
    {
        let fx = csr08_setup_fixture(false, false);
        let l_out = run_libra_command(&["checkout", "lt"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-08 AC2 libra checkout lt");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "lt"], None);
        assert!(g_out.status.success(), "git AC2 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout).into_owned();
        let g_stdout = String::from_utf8_lossy(&g_out.stdout).replace("git ", "libra ");
        assert_ne!(
            g_stdout, ac1_git_stdout,
            "AC2 control: local upstream name must differ from remote upstream"
        );
        assert_eq!(l_stdout, g_stdout, "AC2 stdout must match Git");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/lt"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC2 index must match Git"
        );
    }

    // AC3: ahead by 1 commit.
    {
        let fx = csr08_setup_fixture(true, false);
        let l_out = run_libra_command(&["checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-08 AC3 libra checkout topic (ahead)");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC3 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout).into_owned();
        let g_stdout = String::from_utf8_lossy(&g_out.stdout).replace("git ", "libra ");
        assert_eq!(l_stdout, g_stdout, "AC3 ahead stdout must match Git");
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC3 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC3 index must match Git"
        );
    }

    // AC4 & AC7: behind by 1 commit (`checkout` + `status` tracking paragraph).
    {
        let fx = csr08_setup_fixture(false, true);
        let l_out = run_libra_command(&["checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-08 AC4 libra checkout topic (behind)");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC4 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout).into_owned();
        let g_stdout = String::from_utf8_lossy(&g_out.stdout).replace("git ", "libra ");
        assert_eq!(l_stdout, g_stdout, "AC4 behind stdout must match Git");
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC4 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC4 index must match Git"
        );

        let l_st = run_libra_command(&["status"], &fx.libra_dir);
        assert_cli_success(&l_st, "CSR-08 AC7 libra status (behind)");
        let g_st = csr_run_git_bytes(&fx.git_dir, &["status"], None);
        assert!(g_st.status.success(), "git AC7 status failed");
        let l_para = csr_extract_status_tracking_paragraph(&String::from_utf8_lossy(&l_st.stdout));
        let g_para = csr_extract_status_tracking_paragraph(
            &String::from_utf8_lossy(&g_st.stdout).replace("git ", "libra "),
        );
        assert!(
            !l_para.is_empty(),
            "AC7 tracking paragraph must be non-empty"
        );
        assert_eq!(l_para, g_para, "AC7 status behind paragraph must match Git");
    }

    // AC5 & AC8: diverged (`checkout` + `status` tracking paragraph).
    {
        let fx = csr08_setup_fixture(true, true);
        let _ = &fx.origin_dir;
        let l_out = run_libra_command(&["checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-08 AC5 libra checkout topic (diverged)");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC5 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout).into_owned();
        let g_stdout = String::from_utf8_lossy(&g_out.stdout).replace("git ", "libra ");
        assert_eq!(l_stdout, g_stdout, "AC5 diverged stdout must match Git");
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC5 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC5 index must match Git"
        );

        let l_st = run_libra_command(&["status"], &fx.libra_dir);
        assert_cli_success(&l_st, "CSR-08 AC8 libra status (diverged)");
        let g_st = csr_run_git_bytes(&fx.git_dir, &["status"], None);
        assert!(g_st.status.success(), "git AC8 status failed");
        let l_para = csr_extract_status_tracking_paragraph(&String::from_utf8_lossy(&l_st.stdout));
        let g_para = csr_extract_status_tracking_paragraph(
            &String::from_utf8_lossy(&g_st.stdout).replace("git ", "libra "),
        );
        assert!(
            !l_para.is_empty(),
            "AC8 tracking paragraph must be non-empty"
        );
        assert_eq!(
            l_para, g_para,
            "AC8 status diverged paragraph must match Git"
        );
    }
}

/// CSR-28 (V1 / AC1–AC7; #707 part 2/2): `--detach` and `--quiet` suppress
/// tracking status output, `--json` emits a single valid JSON object, missing
/// upstream ref (`refs/heads/gone`) still completes checkout, and all switch
/// states match Git.
#[test]
fn checkout_tracking_status_suppression_and_json() {
    // Control: without `--detach`, Git outputs a `Your branch` line on behind fixture.
    {
        let fx = csr08_setup_fixture(false, true);
        let g_ctrl = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_ctrl.status.success(), "git control checkout topic");
        let g_ctrl_stdout = String::from_utf8_lossy(&g_ctrl.stdout);
        assert!(
            g_ctrl_stdout.lines().any(|l| l.starts_with("Your branch")),
            "AC1 control: plain git checkout topic must emit 'Your branch', got: {g_ctrl_stdout:?}"
        );
    }

    // AC1 & AC5: `libra checkout --detach topic`
    {
        let fx = csr08_setup_fixture(false, true);
        let topic_oid = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/topic"], &fx.libra_dir).stdout,
        )
        .trim()
        .to_string();

        let l_out = run_libra_command(&["checkout", "--detach", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-28 AC1 libra checkout --detach topic");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "--detach", "topic"], None);
        assert!(g_out.status.success(), "git AC1 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout);
        assert!(
            !l_stdout.lines().any(|l| l.starts_with("Your branch")),
            "AC1 --detach must not emit 'Your branch' line, got: {l_stdout:?}"
        );
        let sym = run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir);
        assert!(!sym.status.success(), "AC5 HEAD must be detached");
        let head_oid = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "HEAD"], &fx.libra_dir).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            head_oid, topic_oid,
            "AC5 detached HEAD must equal topic commit"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC5 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC5 index must match Git"
        );
    }

    // AC2 & AC6: `libra checkout --quiet topic`
    {
        let fx = csr08_setup_fixture(false, true);
        let l_out = run_libra_command(&["checkout", "--quiet", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-28 AC2 libra checkout --quiet topic");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "--quiet", "topic"], None);
        assert!(g_out.status.success(), "git AC2 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout);
        assert!(
            l_stdout.is_empty(),
            "AC2 --quiet stdout must be empty, got: {l_stdout:?}"
        );
        assert!(
            !l_stdout.lines().any(|l| l.starts_with("Your branch")),
            "AC2 --quiet must not emit 'Your branch'"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/topic",
            "AC6 HEAD must point to refs/heads/topic"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC6 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC6 index must match Git"
        );
    }

    // AC3 & AC7: `libra --json checkout topic`
    {
        let fx = csr08_setup_fixture(false, true);
        let l_out = run_libra_command(&["--json", "checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-28 AC3 libra --json checkout topic");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC3 failed");

        let l_stdout = String::from_utf8_lossy(&l_out.stdout);
        let parsed: serde_json::Value = serde_json::from_str(l_stdout.trim())
            .expect("AC3 stdout must be a single valid JSON object");
        assert!(parsed.is_object(), "AC3 parsed JSON must be an object");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/topic",
            "AC7 HEAD must point to refs/heads/topic"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC7 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC7 index must match Git"
        );
    }

    // AC4: upstream ref missing (`branch.topic.merge = refs/heads/gone`)
    {
        let fx = csr08_setup_fixture(false, true);
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "branch.topic.merge", "refs/heads/gone"],
                &fx.libra_dir,
            ),
            "libra set gone merge",
        );
        assert!(
            csr_run_git_bytes(
                &fx.git_dir,
                &["config", "branch.topic.merge", "refs/heads/gone"],
                None,
            )
            .status
            .success()
        );

        let l_out = run_libra_command(&["checkout", "topic"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-28 AC4 checkout with gone upstream");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "topic"], None);
        assert!(g_out.status.success(), "git AC4 failed");

        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/topic",
            "AC4 HEAD must point to refs/heads/topic"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC4 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC4 index must match Git"
        );
    }
}

// =========================================================================
// CSR-09, CSR-33, CSR-24 (#708): `--pathspec-from-file`, stdin `-`, and
// `--pathspec-file-nul`
// =========================================================================

fn csr09_setup_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr09 libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), "A\n").expect("write libra a.txt");
    fs::write(lp.join("b.txt"), "B\n").expect("write libra b.txt");
    fs::write(lp.join("c.txt"), "C\n").expect("write libra c.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt", "c.txt"], lp),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit",
    );
    fs::remove_file(lp.join("a.txt")).expect("remove libra a.txt");
    fs::remove_file(lp.join("b.txt")).expect("remove libra b.txt");
    fs::write(lp.join("c.txt"), "C2\n").expect("modify libra c.txt");

    let git_repo = tempdir().expect("csr09 git tempdir");
    let gp = git_repo.path();
    csr_init_git_repo(gp);
    fs::write(gp.join("a.txt"), "A\n").expect("write git a.txt");
    fs::write(gp.join("b.txt"), "B\n").expect("write git b.txt");
    fs::write(gp.join("c.txt"), "C\n").expect("write git c.txt");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt", "b.txt", "c.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "init"], None)
            .status
            .success()
    );
    fs::remove_file(gp.join("a.txt")).expect("remove git a.txt");
    fs::remove_file(gp.join("b.txt")).expect("remove git b.txt");
    fs::write(gp.join("c.txt"), "C2\n").expect("modify git c.txt");

    (libra_repo, git_repo)
}

/// CSR-09 (V1 / AC1; #708 part 1/3): `checkout --pathspec-from-file=<p>`
/// reads newline-delimited pathspecs, restores `a.txt` and `b.txt`, and
/// preserves edits to `c.txt`.
#[test]
fn pathspec_from_file_reads_lines() {
    let (libra_repo, git_repo) = csr09_setup_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let external = tempdir().expect("external pathspec dir");
    let list_file = external.path().join("paths.txt");
    fs::write(&list_file, "a.txt\nb.txt\n").expect("write pathspec file");
    let flag = format!("--pathspec-from-file={}", list_file.display());

    let before = csr_libra_snapshot(lp);
    let l_out = run_libra_command(&["checkout", &flag], lp);
    assert_cli_success(&l_out, "CSR-09 AC1 libra checkout --pathspec-from-file");
    let g_out = csr_run_git_bytes(gp, &["checkout", &flag], None);
    assert!(g_out.status.success(), "git AC1 failed");

    let after = csr_libra_snapshot(lp);
    assert_eq!(fs::read(lp.join("a.txt")).expect("a.txt"), b"A\n");
    assert_eq!(fs::read(lp.join("b.txt")).expect("b.txt"), b"B\n");
    assert_eq!(fs::read(lp.join("c.txt")).expect("c.txt"), b"C2\n");
    assert_eq!(
        csr_worktree_snapshot(lp),
        csr_worktree_snapshot(gp),
        "AC1 worktree must match Git"
    );
    assert_eq!(
        csr03_libra_index_snapshot(lp),
        csr03_git_index_snapshot(gp),
        "AC1 index must match Git"
    );
    assert_eq!(after.idx, before.idx, "AC1 index entries/flags unchanged");
}

/// CSR-09 (V2 / AC2–AC8; #708 part 1/3): `--pathspec-from-file` rejects
/// `--detach`, `-p`, positional pathspecs, and `-b`/`-B`/`--orphan` with
/// `LBR-CLI-002` and required Git diagnostics, leaving repository state untouched.
#[test]
fn pathspec_from_file_incompatible_options_rejected() {
    let external = tempdir().expect("external pathspec dir");
    let list_file = external.path().join("paths.txt");
    fs::write(&list_file, "a.txt\nb.txt\n").expect("write pathspec file");
    let flag = format!("--pathspec-from-file={}", list_file.display());

    // AC2 & AC3: with `--detach`
    {
        let (libra_repo, _) = csr09_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "--detach", &flag], lp);
        assert!(!out.status.success(), "AC2 must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC2 expected LBR-CLI-002, got:\n{stderr}"
        );
        assert!(
            stderr
                .contains("options '--pathspec-from-file' and '--detach' cannot be used together"),
            "AC3 expected Git diagnostic, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC2 S unchanged");
    }

    // AC4 & AC5: with `-p`
    {
        let (libra_repo, _) = csr09_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "-p", &flag], lp);
        assert!(!out.status.success(), "AC4 must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC4 expected LBR-CLI-002, got:\n{stderr}"
        );
        assert!(
            stderr.contains("options '--pathspec-from-file' and '--patch' cannot be used together"),
            "AC5 expected Git diagnostic, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC4 S unchanged");
    }

    // AC6 & AC7: with positional pathspec (`-- c.txt`)
    {
        let (libra_repo, _) = csr09_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", &flag, "--", "c.txt"], lp);
        assert!(!out.status.success(), "AC6 must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC6 expected LBR-CLI-002, got:\n{stderr}"
        );
        assert!(
            stderr
                .contains("'--pathspec-from-file' and pathspec arguments cannot be used together"),
            "AC7 expected Git diagnostic, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC6 S unchanged");
    }

    // AC8: with `-b x` (and guard `-B x`, `--orphan x` as well)
    for branch_flag in ["-b", "-B", "--orphan"] {
        let (libra_repo, _) = csr09_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", branch_flag, "x", &flag], lp);
        assert!(!out.status.success(), "AC8 ({branch_flag}) must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC8 ({branch_flag}) expected LBR-CLI-002, got:\n{stderr}"
        );
        let ref_check = run_libra_command(&["show-ref", "--verify", "refs/heads/x"], lp);
        assert!(
            !ref_check.status.success(),
            "AC8 ({branch_flag}) must not create refs/heads/x"
        );
        assert_eq!(
            csr_libra_snapshot(lp),
            before,
            "AC8 ({branch_flag}) S unchanged"
        );
    }
}

/// CSR-33 (V1 / AC1–AC2; #708 part 2/3): `checkout --pathspec-from-file=-`
/// reads newline-delimited pathspecs from stdin, and empty stdin exits 0
/// without mutating the repository.
#[test]
fn pathspec_from_stdin() {
    // AC1: stdin `a.txt\nb.txt\n`
    {
        let (libra_repo, git_repo) = csr09_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let before = csr_libra_snapshot(lp);

        let l_out = run_libra_command_with_stdin(
            &["checkout", "--pathspec-from-file=-"],
            lp,
            "a.txt\nb.txt\n",
        );
        assert_cli_success(&l_out, "CSR-33 AC1 libra checkout --pathspec-from-file=-");
        let g_out = csr_run_git_bytes(
            gp,
            &["checkout", "--pathspec-from-file=-"],
            Some(b"a.txt\nb.txt\n"),
        );
        assert!(g_out.status.success(), "git AC1 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC1 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC1 index unchanged");
    }

    // AC2: empty stdin exits 0 and leaves full repository snapshot S unchanged.
    {
        let (libra_repo, git_repo) = csr09_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let before = csr_libra_snapshot(lp);

        let l_out = run_libra_command_with_stdin(&["checkout", "--pathspec-from-file=-"], lp, "");
        let g_out = csr_run_git_bytes(gp, &["checkout", "--pathspec-from-file=-"], Some(b""));
        assert_eq!(
            l_out.status.code(),
            g_out.status.code(),
            "AC2 exit code must match Git (0); stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        assert_eq!(l_out.status.code(), Some(0), "AC2 must exit 0");
        assert_eq!(
            csr_libra_snapshot(lp),
            before,
            "AC2 empty stdin must not modify repository"
        );
    }
}

/// CSR-24 (V1 / AC1–AC4; #708 part 3/3): `--pathspec-file-nul` splits both
/// file and stdin inputs on NUL bytes, and standalone `--pathspec-file-nul`
/// fails with `LBR-CLI-002` and Git's exact diagnostic.
#[test]
fn pathspec_file_nul() {
    // AC1: file with `a.txt\0b.txt\0`
    {
        let (libra_repo, git_repo) = csr09_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let external = tempdir().expect("external nul pathspec dir");
        let nul_file = external.path().join("paths.nul");
        fs::write(&nul_file, b"a.txt\0b.txt\0").expect("write nul pathspec file");
        let flag = format!("--pathspec-from-file={}", nul_file.display());

        let before = csr_libra_snapshot(lp);
        let l_out = run_libra_command(&["checkout", &flag, "--pathspec-file-nul"], lp);
        assert_cli_success(&l_out, "CSR-24 AC1 file NUL");
        let g_out = csr_run_git_bytes(gp, &["checkout", &flag, "--pathspec-file-nul"], None);
        assert!(g_out.status.success(), "git AC1 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC1 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC1 index unchanged");
    }

    // AC2: stdin `-` with `a.txt\0b.txt\0`
    {
        let (libra_repo, git_repo) = csr09_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let before = csr_libra_snapshot(lp);

        let l_out = run_libra_command_with_stdin(
            &["checkout", "--pathspec-from-file=-", "--pathspec-file-nul"],
            lp,
            "a.txt\0b.txt\0",
        );
        assert_cli_success(&l_out, "CSR-24 AC2 stdin NUL");
        let g_out = csr_run_git_bytes(
            gp,
            &["checkout", "--pathspec-from-file=-", "--pathspec-file-nul"],
            Some(b"a.txt\0b.txt\0"),
        );
        assert!(g_out.status.success(), "git AC2 failed");

        let after = csr_libra_snapshot(lp);
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC2 index must match Git"
        );
        assert_eq!(after.idx, before.idx, "AC2 index unchanged");
    }

    // AC3 & AC4: standalone `--pathspec-file-nul`
    {
        let (libra_repo, _) = csr09_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);

        let out = run_libra_command(&["checkout", "--pathspec-file-nul"], lp);
        assert!(
            !out.status.success(),
            "AC3 standalone --pathspec-file-nul must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC3 expected LBR-CLI-002, got:\n{stderr}"
        );
        assert!(
            stderr.contains("the option '--pathspec-file-nul' requires '--pathspec-from-file'"),
            "AC4 expected Git diagnostic, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC3 S unchanged");
    }
}

// =========================================================================
// CSR-10 & CSR-10a (#709): `--track=inherit|direct`, `--no-track`,
// `branch.autoSetupMerge`, and bare `--track` compatibility
// =========================================================================

struct Csr10Fixture {
    _root: tempfile::TempDir,
    libra_dir: std::path::PathBuf,
    git_dir: std::path::PathBuf,
    libra_c0: String,
}

fn csr10_setup_fixture() -> Csr10Fixture {
    csr10_setup_fixture_with_branch("main")
}

fn csr10_setup_fixture_with_branch(initial_branch: &str) -> Csr10Fixture {
    let root = tempdir().expect("csr10 root tempdir");
    let origin_dir = root.path().join("origin");
    let libra_dir = root.path().join("libra_repo");
    let git_dir = root.path().join("git_repo");
    fs::create_dir_all(&origin_dir).expect("mkdir origin");
    fs::create_dir_all(&libra_dir).expect("mkdir libra_repo");
    fs::create_dir_all(&git_dir).expect("mkdir git_repo");

    // Remote O: main at C0 (`a.txt`="a\n").
    csr_init_git_repo(&origin_dir);
    fs::write(origin_dir.join("a.txt"), "a\n").expect("write origin a.txt");
    assert!(
        csr_run_git_bytes(&origin_dir, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&origin_dir, &["commit", "-q", "-m", "C0"], None)
            .status
            .success()
    );
    let origin_str = origin_dir.to_string_lossy().into_owned();

    // Libra repo R
    let init_branch_arg = format!("--initial-branch={initial_branch}");
    assert_cli_success(
        &run_libra_command(&["init", "-q", &init_branch_arg], &libra_dir),
        "libra init",
    );
    configure_identity_via_cli(&libra_dir);
    fs::write(libra_dir.join("r.txt"), "r\n").expect("write libra r.txt");
    assert_cli_success(
        &run_libra_command(&["add", "r.txt"], &libra_dir),
        "libra add r.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Cr", "--no-verify"], &libra_dir),
        "libra commit Cr",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &origin_str], &libra_dir),
        "libra remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &libra_dir),
        "libra fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "base", "origin/main"], &libra_dir),
        "libra branch base",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.base.remote", "origin"],
            &libra_dir,
        ),
        "libra set base remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "branch.base.merge", "refs/heads/main"],
            &libra_dir,
        ),
        "libra set base merge",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "lb", "base"], &libra_dir),
        "libra branch lb base",
    );
    // Fixture precondition: `lb` has no upstream configured.
    assert!(
        csr_libra_config_get(&libra_dir, "branch.lb.remote").is_none()
            && csr_libra_config_get(&libra_dir, "branch.lb.merge").is_none(),
        "precondition failed: lb must not have branch.lb.* configured"
    );
    let libra_c0 = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/base"], &libra_dir).stdout,
    )
    .trim()
    .to_string();

    // Git mirror G
    for args in [
        &["init", "-q", "-b", initial_branch, "."][..],
        &["config", "user.name", "Test"][..],
        &["config", "user.email", "test@example.com"][..],
    ] {
        assert!(
            csr_run_git_bytes(&git_dir, args, None).status.success(),
            "git init {args:?}"
        );
    }
    fs::write(git_dir.join("r.txt"), "r\n").expect("write git r.txt");
    assert!(
        csr_run_git_bytes(&git_dir, &["add", "r.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["commit", "-q", "-m", "Cr"], None)
            .status
            .success()
    );
    for args in [
        &["remote", "add", "origin", &origin_str][..],
        &["fetch", "-q", "origin"][..],
        &["branch", "base", "origin/main"][..],
        &["config", "branch.base.remote", "origin"][..],
        &["config", "branch.base.merge", "refs/heads/main"][..],
        &["branch", "lb", "base"][..],
    ] {
        assert!(
            csr_run_git_bytes(&git_dir, args, None).status.success(),
            "git csr10 setup {args:?}"
        );
    }

    Csr10Fixture {
        _root: root,
        libra_dir,
        git_dir,
        libra_c0,
    }
}

/// CSR-10 (V1 / AC1–AC8; #709): `checkout -b` supports `--track=inherit`,
/// `--track=direct`, `--no-track`, and `branch.autoSetupMerge`
/// (`true`/`always`/`inherit`/`false`), rejecting invalid `--track=bad` with
/// `LBR-CLI-002`.
#[test]
fn track_inherit_and_auto_setup_merge() {
    let run_case = |label: &str,
                    config_val: Option<&str>,
                    new_branch: &str,
                    checkout_args: &[&str]|
     -> (Option<String>, Option<String>) {
        let fx = csr10_setup_fixture();
        if let Some(val) = config_val {
            assert_cli_success(
                &run_libra_command(
                    &["config", "set", "branch.autoSetupMerge", val],
                    &fx.libra_dir,
                ),
                &format!("{label} libra set autoSetupMerge={val}"),
            );
            assert!(
                csr_run_git_bytes(&fx.git_dir, &["config", "branch.autoSetupMerge", val], None)
                    .status
                    .success(),
                "{label} git set autoSetupMerge={val}"
            );
        }

        let l_out = run_libra_command(checkout_args, &fx.libra_dir);
        assert_cli_success(&l_out, &format!("{label} libra {checkout_args:?}"));
        let g_out = csr_run_git_bytes(&fx.git_dir, checkout_args, None);
        assert!(
            g_out.status.success(),
            "{label} git {checkout_args:?} failed: {}",
            String::from_utf8_lossy(&g_out.stderr)
        );

        let remote_key = format!("branch.{new_branch}.remote");
        let merge_key = format!("branch.{new_branch}.merge");
        let l_cfg = (
            csr_libra_config_get(&fx.libra_dir, &remote_key),
            csr_libra_config_get(&fx.libra_dir, &merge_key),
        );
        let g_cfg = (
            csr_git_config_get(&fx.git_dir, &remote_key),
            csr_git_config_get(&fx.git_dir, &merge_key),
        );
        assert_eq!(l_cfg, g_cfg, "{label} upstream config mismatch vs Git");

        // Switch result gate: HEAD points to refs/heads/<new_branch> at C0, wt & idx match Git.
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            format!("refs/heads/{new_branch}"),
            "{label} HEAD must point to new branch"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["rev-parse", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            fx.libra_c0,
            "{label} new branch commit must equal C0"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "{label} worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "{label} index must match Git"
        );
        g_cfg
    };

    // AC1: `--track=inherit base` copies `base`'s upstream (`origin`, `refs/heads/main`).
    let ac1_git = run_case(
        "AC1",
        None,
        "n1",
        &["checkout", "-b", "n1", "--track=inherit", "base"],
    );
    assert_eq!(
        ac1_git,
        (
            Some("origin".to_string()),
            Some("refs/heads/main".to_string())
        )
    );

    // AC2: `--track=direct base` sets local upstream (`.`, `refs/heads/base`).
    let ac2_git = run_case(
        "AC2",
        None,
        "n2",
        &["checkout", "-b", "n2", "--track=direct", "base"],
    );
    assert_ne!(
        ac1_git, ac2_git,
        "AC1/AC2 control: inherit and direct must produce distinct Git expectations"
    );
    assert_eq!(
        ac2_git,
        (Some(".".to_string()), Some("refs/heads/base".to_string()))
    );

    // AC3: `branch.autoSetupMerge=true` + `origin/main` -> tracks `origin/main`.
    let ac3_git = run_case(
        "AC3",
        Some("true"),
        "n3",
        &["checkout", "-b", "n3", "origin/main"],
    );
    assert_eq!(
        ac3_git,
        (
            Some("origin".to_string()),
            Some("refs/heads/main".to_string())
        )
    );

    // AC4: `branch.autoSetupMerge=always` + `lb` -> tracks local `lb`.
    let ac4_git = run_case("AC4", Some("always"), "n4", &["checkout", "-b", "n4", "lb"]);
    assert_eq!(
        ac4_git,
        (Some(".".to_string()), Some("refs/heads/lb".to_string()))
    );

    // AC5: `branch.autoSetupMerge=inherit` + `base` -> copies `base`'s upstream.
    let ac5_git = run_case(
        "AC5",
        Some("inherit"),
        "n5",
        &["checkout", "-b", "n5", "base"],
    );
    assert_eq!(
        ac5_git,
        (
            Some("origin".to_string()),
            Some("refs/heads/main".to_string())
        )
    );

    // AC6: `branch.autoSetupMerge=false` + `origin/main` -> no upstream.
    let ac6_git = run_case(
        "AC6",
        Some("false"),
        "n6",
        &["checkout", "-b", "n6", "origin/main"],
    );
    assert_eq!(ac6_git, (None, None));

    // AC7: `branch.autoSetupMerge=always` + `--no-track -b n7 lb` -> no upstream.
    let ac7_git = run_case(
        "AC7",
        Some("always"),
        "n7",
        &["checkout", "--no-track", "-b", "n7", "lb"],
    );
    assert_eq!(ac7_git, (None, None));

    // AC8: `--track=bad` rejected with `LBR-CLI-002` and repository snapshot S unchanged.
    {
        let fx = csr10_setup_fixture();
        let before = csr_libra_snapshot(&fx.libra_dir);
        let out = run_libra_command(
            &["checkout", "-b", "n8", "--track=bad", "base"],
            &fx.libra_dir,
        );
        assert!(!out.status.success(), "AC8 --track=bad must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC8 expected LBR-CLI-002, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(&fx.libra_dir), before, "AC8 S unchanged");
    }
}

/// CSR-10a (V1 / AC1–AC3; #709): bare `--track` matches `--track=direct`, and
/// `checkout --track origin/main` derives and creates local `main` tracking
/// `origin/main`.
#[test]
fn bare_track_matches_direct() {
    // AC1: `libra checkout -b n9 --track base` matches Git (`remote = .`, `merge = refs/heads/base`).
    {
        let fx = csr10_setup_fixture();
        let l_out = run_libra_command(&["checkout", "-b", "n9", "--track", "base"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-10a AC1 libra checkout -b n9 --track base");
        let g_out = csr_run_git_bytes(
            &fx.git_dir,
            &["checkout", "-b", "n9", "--track", "base"],
            None,
        );
        assert!(g_out.status.success(), "git AC1 failed");

        let l_cfg = (
            csr_libra_config_get(&fx.libra_dir, "branch.n9.remote"),
            csr_libra_config_get(&fx.libra_dir, "branch.n9.merge"),
        );
        let g_cfg = (
            csr_git_config_get(&fx.git_dir, "branch.n9.remote"),
            csr_git_config_get(&fx.git_dir, "branch.n9.merge"),
        );
        assert_eq!(
            l_cfg,
            (Some(".".to_string()), Some("refs/heads/base".to_string()))
        );
        assert_eq!(l_cfg, g_cfg, "AC1 upstream config must match Git");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/n9"
        );
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC1 index must match Git"
        );
    }

    // AC2 & AC3: repository initialized on `trunk` (no local `main`), then
    // `libra checkout --track origin/main` creates local `main` at C0, switches
    // HEAD to `refs/heads/main`, and configures upstream (`origin`, `refs/heads/main`).
    {
        let fx = csr10_setup_fixture_with_branch("trunk");
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/main"], &fx.libra_dir)
                .status
                .success(),
            "precondition: local main must not exist before checkout --track origin/main"
        );

        let l_out = run_libra_command(&["checkout", "--track", "origin/main"], &fx.libra_dir);
        assert_cli_success(&l_out, "CSR-10a AC2 libra checkout --track origin/main");
        let g_out = csr_run_git_bytes(&fx.git_dir, &["checkout", "--track", "origin/main"], None);
        assert!(
            g_out.status.success(),
            "git AC2 failed: {}",
            String::from_utf8_lossy(&g_out.stderr)
        );

        let main_oid = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/main"], &fx.libra_dir).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(main_oid, fx.libra_c0, "AC2 local main must point to C0");
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/main",
            "AC2 HEAD must point to refs/heads/main"
        );

        let l_cfg = (
            csr_libra_config_get(&fx.libra_dir, "branch.main.remote"),
            csr_libra_config_get(&fx.libra_dir, "branch.main.merge"),
        );
        let g_cfg = (
            csr_git_config_get(&fx.git_dir, "branch.main.remote"),
            csr_git_config_get(&fx.git_dir, "branch.main.merge"),
        );
        assert_eq!(
            l_cfg,
            (
                Some("origin".to_string()),
                Some("refs/heads/main".to_string())
            )
        );
        assert_eq!(l_cfg, g_cfg, "AC3 upstream config must match Git");
        assert_eq!(
            csr_worktree_snapshot(&fx.libra_dir),
            csr_worktree_snapshot(&fx.git_dir),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&fx.libra_dir),
            csr03_git_index_snapshot(&fx.git_dir),
            "AC2 index must match Git"
        );
    }
}

/// Regression for Codex #4: when persisting planned upstream tracking fails
/// during `checkout -b`, `checkout -B`, or `checkout --track <remote>/<branch>`,
/// HEAD must remain on the original branch, no new branch ref may be left
/// behind, existing branch tips/configs must stay intact, and partial tracking
/// writes (`branch.<name>.remote`) must be rolled back.
#[test]
fn checkout_track_persistence_failure_preserves_head_and_rolls_back() {
    // 1. `checkout -b broken --track=direct base` when `branch.broken.merge` is
    //    multi-valued (so `ConfigKv::set("branch.broken.remote", ...)` succeeds
    //    and `ConfigKv::set("branch.broken.merge", ...)` fails).
    {
        let fx = csr10_setup_fixture();
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.broken.merge", "refs/heads/one"],
                &fx.libra_dir,
            ),
            "seed branch.broken.merge #1",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.broken.merge", "refs/heads/two"],
                &fx.libra_dir,
            ),
            "seed branch.broken.merge #2",
        );
        let before = csr_libra_snapshot(&fx.libra_dir);

        let out = run_libra_command(
            &["checkout", "-b", "broken", "--track=direct", "base"],
            &fx.libra_dir,
        );
        assert!(
            !out.status.success(),
            "checkout -b must fail when tracking persistence fails"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/main",
            "HEAD must remain on main when checkout -b tracking write fails"
        );
        assert!(
            !run_libra_command(
                &["show-ref", "--verify", "refs/heads/broken"],
                &fx.libra_dir
            )
            .status
            .success(),
            "newly created branch 'broken' must be deleted on failure"
        );
        assert_eq!(
            csr_libra_config_get(&fx.libra_dir, "branch.broken.remote"),
            None,
            "partial branch.broken.remote write must be rolled back"
        );
        assert_eq!(
            csr_libra_snapshot(&fx.libra_dir),
            before,
            "repository snapshot must remain unchanged after checkout -b tracking failure"
        );
    }

    // 2. `checkout -B broken --track=direct base` for a non-existent branch.
    {
        let fx = csr10_setup_fixture();
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.broken.merge", "refs/heads/one"],
                &fx.libra_dir,
            ),
            "seed -B branch.broken.merge #1",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.broken.merge", "refs/heads/two"],
                &fx.libra_dir,
            ),
            "seed -B branch.broken.merge #2",
        );
        let before = csr_libra_snapshot(&fx.libra_dir);

        let out = run_libra_command(
            &["checkout", "-B", "broken", "--track=direct", "base"],
            &fx.libra_dir,
        );
        assert!(
            !out.status.success(),
            "checkout -B must fail when tracking persistence fails"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/main",
            "HEAD must remain on main when checkout -B tracking write fails"
        );
        assert!(
            !run_libra_command(
                &["show-ref", "--verify", "refs/heads/broken"],
                &fx.libra_dir
            )
            .status
            .success(),
            "checkout -B must not leave new branch 'broken' behind on failure"
        );
        assert_eq!(
            csr_libra_config_get(&fx.libra_dir, "branch.broken.remote"),
            None,
            "partial branch.broken.remote write must be rolled back for -B"
        );
        assert_eq!(
            csr_libra_snapshot(&fx.libra_dir),
            before,
            "repository snapshot must remain unchanged after checkout -B tracking failure"
        );
    }

    // 3. `checkout -B existing --track=direct base` where `existing` already
    //    exists at `main` (Cr) with `branch.existing.remote = origin`.
    {
        let fx = csr10_setup_fixture();
        assert_cli_success(
            &run_libra_command(&["branch", "existing"], &fx.libra_dir),
            "create existing branch at main",
        );
        let original_existing_oid = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/existing"], &fx.libra_dir).stdout,
        )
        .trim()
        .to_string();
        assert_ne!(
            original_existing_oid, fx.libra_c0,
            "precondition: existing must differ from base"
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "branch.existing.remote", "origin"],
                &fx.libra_dir,
            ),
            "seed branch.existing.remote",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.existing.merge", "refs/heads/one"],
                &fx.libra_dir,
            ),
            "seed branch.existing.merge #1",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.existing.merge", "refs/heads/two"],
                &fx.libra_dir,
            ),
            "seed branch.existing.merge #2",
        );
        let before = csr_libra_snapshot(&fx.libra_dir);

        let out = run_libra_command(
            &["checkout", "-B", "existing", "--track=direct", "base"],
            &fx.libra_dir,
        );
        assert!(
            !out.status.success(),
            "checkout -B existing must fail when tracking persistence fails"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/main",
            "HEAD must remain on main"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["rev-parse", "refs/heads/existing"], &fx.libra_dir).stdout
            )
            .trim(),
            original_existing_oid,
            "existing branch tip must not be moved when tracking write fails"
        );
        assert_eq!(
            csr_libra_config_get(&fx.libra_dir, "branch.existing.remote").as_deref(),
            Some("origin"),
            "prior branch.existing.remote value must be restored on failure"
        );
        assert_eq!(
            csr_libra_snapshot(&fx.libra_dir),
            before,
            "repository snapshot must remain unchanged after checkout -B existing failure"
        );
    }

    // 4. `checkout --track origin/main` (derived branch name) from `trunk`.
    {
        let fx = csr10_setup_fixture_with_branch("trunk");
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.main.merge", "refs/heads/one"],
                &fx.libra_dir,
            ),
            "seed branch.main.merge #1",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "branch.main.merge", "refs/heads/two"],
                &fx.libra_dir,
            ),
            "seed branch.main.merge #2",
        );
        let before = csr_libra_snapshot(&fx.libra_dir);

        let out = run_libra_command(&["checkout", "--track", "origin/main"], &fx.libra_dir);
        assert!(
            !out.status.success(),
            "checkout --track origin/main must fail when tracking persistence fails"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "HEAD"], &fx.libra_dir).stdout
            )
            .trim(),
            "refs/heads/trunk",
            "HEAD must remain on trunk when checkout --track persistence fails"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/main"], &fx.libra_dir)
                .status
                .success(),
            "derived local branch 'main' must not be left behind on failure"
        );
        assert_eq!(
            csr_libra_config_get(&fx.libra_dir, "branch.main.remote"),
            None,
            "partial branch.main.remote write must be rolled back"
        );
        assert_eq!(
            csr_libra_snapshot(&fx.libra_dir),
            before,
            "repository snapshot must remain unchanged after checkout --track failure"
        );
    }
}

/// Regression for Codex #11: `checkout --pathspec-from-file` rejects an
/// oversized pathspec file (> 16 MiB) fail-closed with `LBR-IO-001` without
/// mutating the repository.
#[test]
fn checkout_pathspec_from_file_rejects_oversized_file() {
    let (libra_repo, _) = csr09_setup_pair();
    let lp = libra_repo.path();
    let external = tempdir().expect("oversized pathspec dir");
    let big_file = external.path().join("oversized.txt");
    let f = fs::File::create(&big_file).expect("create sparse pathspec file");
    f.set_len(16 * 1024 * 1024 + 1)
        .expect("set sparse pathspec length");
    drop(f);

    let flag = format!("--pathspec-from-file={}", big_file.display());
    let before = csr_libra_snapshot(lp);
    let out = run_libra_command(&["checkout", &flag], lp);
    assert!(
        !out.status.success(),
        "oversized --pathspec-from-file must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-IO-001"),
        "expected LBR-IO-001 for oversized pathspec file, got:\n{stderr}"
    );
    assert_eq!(
        csr_libra_snapshot(lp),
        before,
        "repository snapshot must remain unchanged on oversized pathspec file"
    );
}

/// Regression for Codex R2 Finding #1: when `restore_to_commit` fails AFTER
/// `switch.rs` has already updated HEAD to the target branch, `checkout -b`,
/// `checkout -B`, `checkout --track <remote>/<branch>`, `checkout <branch>`,
/// and `checkout --detach` must roll back HEAD, any created/moved branch ref,
/// and any persisted upstream tracking config instead of leaving the repo
/// switched to the target branch.
#[test]
fn checkout_post_switch_restore_failure_rolls_back_head_ref_and_upstream() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], p),
        "init repo",
    );
    configure_identity_via_cli(p);

    // Commit 1 on `main`.
    fs::write(p.join("base.txt"), "base\n").expect("write base.txt");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Commit 2 on `other` adds an LFS pointer file whose LFS payload is not
    // present in `.libra/lfs/objects`. All Git objects (Commit, Tree, Blob) are
    // valid, so every checkout preflight (`ensure_switch_clean_or_force`,
    // `guard_target_tree_case`, `preflight_worktree_restore_to_commit`) passes,
    // `switch.rs` updates HEAD at line 2710, and `restore_to_commit` then fails
    // locally when `LFSClient::get()` rejects the unconfigured/invalid LFS URL.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "other"], p),
        "create other",
    );
    let lfs_pointer = "version https://git-lfs.github.com/spec/v1\n\
oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
size 12345\n";
    fs::write(p.join("lfs-asset.bin"), lfs_pointer).expect("write lfs-asset.bin");
    assert_cli_success(
        &run_libra_command(&["add", "lfs-asset.bin"], p),
        "add lfs-asset.bin",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add lfs pointer", "--no-verify"], p),
        "commit lfs pointer",
    );
    let other_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(main_oid, other_oid);

    // Seed an existing branch `existing` at `main_oid` with prior tracking config,
    // and a remote-tracking ref `refs/remotes/origin/remote-topic` at `other_oid`
    // using an invalid remote URL so `LFSClient::new()` fails locally with no
    // network access.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "switch back to main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "existing"], p),
        "create existing at main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.existing.remote", "origin"], p),
        "set existing remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.existing.merge",
                "refs/heads/prior-upstream",
            ],
            p,
        ),
        "set existing merge",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", ":::invalid-lfs-url"], p),
        "add origin remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/remotes/origin/remote-topic", &other_oid],
            p,
        ),
        "seed remote tracking ref",
    );

    // 1. `checkout -b feat --track=direct other`
    let out = run_libra_command(&["checkout", "-b", "feat", "--track=direct", "other"], p);
    assert!(
        !out.status.success(),
        "checkout -b must fail on restore error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to download LFS content"),
        "expected post-switch restore LFS download failure, got:\n{stderr}"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to feat"),
        "test must hit post-HEAD-update restore failure; HEAD reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after checkout -b restore failure"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/feat"], p)
            .status
            .success(),
        "newly created branch feat must be deleted on post-switch rollback"
    );
    assert_eq!(csr_libra_config_get(p, "branch.feat.remote"), None);
    assert_eq!(csr_libra_config_get(p, "branch.feat.merge"), None);

    // 2. `checkout -B fresh --track=direct other` (new branch)
    let out = run_libra_command(&["checkout", "-B", "fresh", "--track=direct", "other"], p);
    assert!(
        !out.status.success(),
        "checkout -B fresh must fail on restore error"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to fresh"),
        "test must hit post-HEAD-update restore failure for -B fresh; reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after checkout -B fresh failure"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/fresh"], p)
            .status
            .success(),
        "newly created branch fresh must be deleted on post-switch rollback"
    );
    assert_eq!(csr_libra_config_get(p, "branch.fresh.remote"), None);
    assert_eq!(csr_libra_config_get(p, "branch.fresh.merge"), None);

    // 3. `checkout -B existing --track=direct other` (existing branch with prior tip & config)
    let out = run_libra_command(
        &["checkout", "-B", "existing", "--track=direct", "other"],
        p,
    );
    assert!(
        !out.status.success(),
        "checkout -B existing must fail on restore error"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to existing"),
        "test must hit post-HEAD-update restore failure for -B existing; reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after checkout -B existing failure"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/existing"], p).stdout
        )
        .trim(),
        main_oid,
        "existing branch tip must be restored to prior commit on post-switch rollback"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.existing.remote").as_deref(),
        Some("origin"),
        "prior branch.existing.remote must be restored on post-switch rollback"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.existing.merge").as_deref(),
        Some("refs/heads/prior-upstream"),
        "prior branch.existing.merge must be restored on post-switch rollback"
    );

    // 4. `checkout --track origin/remote-topic` (derived local branch)
    let out = run_libra_command(&["checkout", "--track", "origin/remote-topic"], p);
    assert!(
        !out.status.success(),
        "checkout --track must fail on restore error"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to remote-topic"),
        "test must hit post-HEAD-update restore failure for --track; reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after checkout --track failure"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/remote-topic"], p)
            .status
            .success(),
        "derived branch remote-topic must be deleted on post-switch rollback"
    );
    assert_eq!(csr_libra_config_get(p, "branch.remote-topic.remote"), None);
    assert_eq!(csr_libra_config_get(p, "branch.remote-topic.merge"), None);

    // 5. Plain `checkout other` and `checkout --detach other` must not strand HEAD.
    let out = run_libra_command(&["checkout", "other"], p);
    assert!(
        !out.status.success(),
        "checkout other must fail on restore error"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after plain checkout restore failure"
    );

    let out = run_libra_command(&["checkout", "--detach", "other"], p);
    assert!(
        !out.status.success(),
        "checkout --detach other must fail on restore error"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main after detached checkout restore failure"
    );
}

/// Unix companion regression for Codex R2 Finding #1: a real filesystem write
/// error (read-only target parent directory) during worktree restore after
/// `switch.rs` updates HEAD rolls back HEAD, branch ref, and tracking config
/// for both `checkout -b` and `checkout -B`.
#[cfg(unix)]
#[test]
fn checkout_post_switch_unwritable_dir_rolls_back_head_ref_and_upstream() {
    use std::os::unix::fs::PermissionsExt;

    struct DirPermRestore(std::path::PathBuf);
    impl Drop for DirPermRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], p),
        "init repo",
    );
    configure_identity_via_cli(p);

    let sub = p.join("sub");
    fs::create_dir_all(&sub).expect("create sub dir");
    fs::write(sub.join("keep.txt"), "keep\n").expect("write keep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "sub/keep.txt"], p),
        "add sub/keep.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "other"], p),
        "create other",
    );
    fs::write(sub.join("added.txt"), "added\n").expect("write added.txt");
    assert_cli_success(
        &run_libra_command(&["add", "sub/added.txt"], p),
        "add sub/added.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub/added.txt", "--no-verify"], p),
        "commit other",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "switch back to main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "existing"], p),
        "create existing",
    );

    // Make `sub/` read-only so creating `sub/added.txt` fails with EACCES.
    // Skip cleanly if the test process has CAP_DAC_OVERRIDE (e.g. root).
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).expect("chmod sub 0555");
    let _perm_guard = DirPermRestore(sub.clone());
    if fs::write(sub.join(".probe"), "x").is_ok() {
        let _ = fs::remove_file(sub.join(".probe"));
        return;
    }

    let out = run_libra_command(&["checkout", "-b", "ro-b", "--track=direct", "other"], p);
    assert!(
        !out.status.success(),
        "checkout -b must fail when target directory is read-only"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to ro-b"),
        "unwritable-dir test must hit post-HEAD-update restore failure (-b); reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main on unwritable-dir failure (-b)"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/ro-b"], p)
            .status
            .success(),
        "ro-b ref must be deleted on rollback"
    );
    assert_eq!(csr_libra_config_get(p, "branch.ro-b.remote"), None);
    assert_eq!(csr_libra_config_get(p, "branch.ro-b.merge"), None);

    let out = run_libra_command(
        &["checkout", "-B", "existing", "--track=direct", "other"],
        p,
    );
    assert!(
        !out.status.success(),
        "checkout -B must fail when target directory is read-only"
    );
    let reflog = String::from_utf8_lossy(&run_libra_command(&["reflog", "show", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        reflog.contains("moving from main to existing"),
        "unwritable-dir test must hit post-HEAD-update restore failure (-B); reflog:\n{reflog}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must be rolled back to refs/heads/main on unwritable-dir failure (-B)"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/existing"], p).stdout
        )
        .trim(),
        main_oid,
        "existing branch tip must be restored to prior commit on rollback"
    );
    assert_eq!(csr_libra_config_get(p, "branch.existing.remote"), None);
    assert_eq!(csr_libra_config_get(p, "branch.existing.merge"), None);
}

/// Regression for Codex R3 Finding #2: `checkout -B <current-branch> <older-commit>`
/// must restore BOTH the index and the working tree to `<older-commit>` (not just
/// move the branch ref while leaving index/files at the previous tip), must still
/// refuse dirty worktrees without `-f`, must discard dirty tracked changes with `-f`,
/// and must roll back the branch ref and prior tracking config if restore fails.
#[test]
fn checkout_force_reset_current_branch_restores_index_and_worktree() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], p),
        "init repo",
    );
    configure_identity_via_cli(p);

    // Commit 1 (`c1`): `shared.txt` = v1, `only_c1.txt` = present.
    fs::write(p.join("shared.txt"), "v1\n").expect("write shared.txt v1");
    fs::write(p.join("only_c1.txt"), "only in c1\n").expect("write only_c1.txt");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt", "only_c1.txt"], p),
        "add c1 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Commit 2 (`c2`): modify `shared.txt` -> v2, add `only_c2.txt`, remove `only_c1.txt`.
    fs::write(p.join("shared.txt"), "v2\n").expect("write shared.txt v2");
    fs::write(p.join("only_c2.txt"), "only in c2\n").expect("write only_c2.txt");
    assert_cli_success(
        &run_libra_command(&["rm", "only_c1.txt"], p),
        "remove only_c1.txt",
    );
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt", "only_c2.txt"], p),
        "stage c2 changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    // 1. Dirty worktree without `-f` must refuse cleanly without mutating ref, index, or files.
    fs::write(p.join("shared.txt"), "dirty-unforced\n").expect("dirty shared.txt");
    let dirty_out = run_libra_command(&["checkout", "-B", "main", &c1], p);
    assert!(
        !dirty_out.status.success(),
        "checkout -B <current-branch> <older> must refuse dirty worktree without -f"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        c2,
        "refused dirty checkout -B must not move main"
    );
    assert_eq!(
        fs::read_to_string(p.join("shared.txt")).expect("read dirty shared.txt"),
        "dirty-unforced\n",
        "refused dirty checkout -B must preserve local edits"
    );
    assert!(p.join("only_c2.txt").exists());
    assert!(!p.join("only_c1.txt").exists());

    // Restore clean c2 worktree.
    fs::write(p.join("shared.txt"), "v2\n").expect("restore clean shared.txt");

    // 2. Clean `checkout -B main <c1>` must update ref, working tree, AND index.
    let reset_out = run_libra_command(&["checkout", "-B", "main", &c1], p);
    assert_cli_success(&reset_out, "checkout -B main <c1>");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main",
        "HEAD must stay attached to main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        c1,
        "HEAD commit must match <c1>"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout).trim(),
        c1,
        "refs/heads/main must match <c1>"
    );
    assert_eq!(
        fs::read_to_string(p.join("shared.txt")).expect("read reverted shared.txt"),
        "v1\n",
        "modified file must be reverted to <c1> content"
    );
    assert!(
        !p.join("only_c2.txt").exists(),
        "file added in c2 must be removed from worktree"
    );
    assert_eq!(
        fs::read_to_string(p.join("only_c1.txt")).expect("read restored only_c1.txt"),
        "only in c1\n",
        "file deleted in c2 must be recreated from <c1>"
    );
    let status_out = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(
        &status_out,
        "status --porcelain after checkout -B main <c1>",
    );
    assert!(
        String::from_utf8_lossy(&status_out.stdout)
            .trim()
            .is_empty(),
        "index and working tree must be completely clean after checkout -B main <c1>, got:\n{}",
        String::from_utf8_lossy(&status_out.stdout)
    );

    // 3. `checkout -f -B main <c2>` with dirty tracked changes + untracked file must
    //    discard tracked edits, preserve untracked files, and align index & worktree with c2.
    fs::write(p.join("shared.txt"), "dirty-forced\n").expect("dirty shared.txt");
    fs::write(p.join("keep_untracked.txt"), "keep\n").expect("write untracked file");
    let force_out = run_libra_command(&["checkout", "-f", "-B", "main", &c2], p);
    assert_cli_success(&force_out, "checkout -f -B main <c2>");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        c2
    );
    assert_eq!(
        fs::read_to_string(p.join("shared.txt")).expect("read shared.txt at c2"),
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("only_c2.txt")).expect("read only_c2.txt at c2"),
        "only in c2\n"
    );
    assert!(!p.join("only_c1.txt").exists());
    assert_eq!(
        fs::read_to_string(p.join("keep_untracked.txt")).expect("read keep_untracked.txt"),
        "keep\n",
        "untracked file must be preserved by checkout -f -B"
    );
    fs::remove_file(p.join("keep_untracked.txt")).expect("remove keep_untracked.txt");
    let status_out = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(
        &status_out,
        "status --porcelain after checkout -f -B main <c2>",
    );
    assert!(
        String::from_utf8_lossy(&status_out.stdout)
            .trim()
            .is_empty(),
        "index and worktree must be clean after checkout -f -B main <c2>, got:\n{}",
        String::from_utf8_lossy(&status_out.stdout)
    );

    // 4. Same-branch `-B` post-update restore failure must roll back `main` ref and
    //    prior upstream tracking config.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "lfs-topic"], p),
        "create lfs-topic",
    );
    let lfs_pointer = "version https://git-lfs.github.com/spec/v1\n\
oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
size 12345\n";
    fs::write(p.join("lfs-asset.bin"), lfs_pointer).expect("write lfs-asset.bin");
    assert_cli_success(
        &run_libra_command(&["add", "lfs-asset.bin"], p),
        "stage lfs-asset.bin",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add lfs pointer", "--no-verify"], p),
        "commit lfs pointer",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "return to main",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", ":::invalid-lfs-url"], p),
        "add invalid origin remote for local LFS failure",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.remote", "origin"], p),
        "set prior branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.merge",
                "refs/heads/prior-main",
            ],
            p,
        ),
        "set prior branch.main.merge",
    );

    let fail_out = run_libra_command(
        &["checkout", "-B", "main", "--track=direct", "lfs-topic"],
        p,
    );
    assert!(
        !fail_out.status.success(),
        "same-branch checkout -B must fail when worktree restore fails"
    );
    let stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        stderr.contains("failed to download LFS content"),
        "expected LFS restore failure on same-branch checkout -B, got:\n{stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout).trim(),
        c2,
        "same-branch checkout -B restore failure must roll back main ref to c2"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.remote").as_deref(),
        Some("origin"),
        "same-branch checkout -B restore failure must restore branch.main.remote"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.merge").as_deref(),
        Some("refs/heads/prior-main"),
        "same-branch checkout -B restore failure must restore branch.main.merge"
    );
}

/// Regression for Codex R4 Finding #2 (Unix mid-restore write failure):
/// When same-branch `checkout -B` / `checkout -f -B` modifies, deletes, and creates
/// earlier files before a later file fails mid-restore (`EACCES` on read-only `sub/`),
/// rollback MUST restore every earlier modified/deleted file back to its exact
/// pre-checkout content and mode (preserving even `-f` dirty edits), remove newly
/// created files and directories, leave the index byte-for-byte untouched, and
/// restore the branch ref and prior upstream tracking config.
#[cfg(unix)]
#[test]
fn checkout_same_branch_force_reset_mid_restore_failure_rolls_back_worktree_and_index() {
    use std::os::unix::fs::PermissionsExt;

    struct DirPermRestore(std::path::PathBuf);
    impl Drop for DirPermRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], p),
        "init repo",
    );
    configure_identity_via_cli(p);

    // Commit 1 (`c1`): files ordered lexicographically before `sub/z_fail.txt`
    // so `restore_worktree_tracked` mutates them BEFORE hitting EACCES in `sub/`.
    let sub = p.join("sub");
    fs::create_dir_all(&sub).expect("create sub/");
    fs::create_dir_all(p.join("d_newdir")).expect("create d_newdir/");
    fs::write(p.join("a_modified.txt"), "a-v1\n").expect("write a_modified.txt v1");
    fs::write(p.join("c_created.txt"), "c-v1\n").expect("write c_created.txt v1");
    fs::write(p.join("d_newdir").join("nested.txt"), "nested-v1\n").expect("write nested.txt v1");
    fs::write(sub.join("keep.txt"), "keep\n").expect("write sub/keep.txt");
    fs::write(sub.join("z_fail.txt"), "z-v1\n").expect("write sub/z_fail.txt");
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "a_modified.txt",
                "c_created.txt",
                "d_newdir/nested.txt",
                "sub/keep.txt",
                "sub/z_fail.txt",
            ],
            p,
        ),
        "stage c1 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "c1-branch"], p),
        "tag c1-branch",
    );

    // Commit 2 (`c2`): modify `a_modified.txt`, add `b_deleted.txt`, remove
    // `c_created.txt`, `d_newdir/nested.txt`, and `sub/z_fail.txt`.
    fs::write(p.join("a_modified.txt"), "a-v2\n").expect("write a_modified.txt v2");
    fs::write(p.join("b_deleted.txt"), "b-v2\n").expect("write b_deleted.txt v2");
    assert_cli_success(
        &run_libra_command(
            &[
                "rm",
                "c_created.txt",
                "d_newdir/nested.txt",
                "sub/z_fail.txt",
            ],
            p,
        ),
        "remove c1-only files",
    );
    let _ = fs::remove_dir(p.join("d_newdir"));
    assert_cli_success(
        &run_libra_command(&["add", "a_modified.txt", "b_deleted.txt"], p),
        "stage c2 changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.remote", "origin"], p),
        "set prior branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.merge",
                "refs/heads/prior-main",
            ],
            p,
        ),
        "set prior branch.main.merge",
    );

    // Make `sub/` read-only so creating `sub/z_fail.txt` fails mid-restore with EACCES.
    // Skip cleanly if running with CAP_DAC_OVERRIDE (e.g. root).
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).expect("chmod sub 0555");
    let _perm_guard = DirPermRestore(sub.clone());
    if fs::write(sub.join(".probe"), "x").is_ok() {
        let _ = fs::remove_file(sub.join(".probe"));
        return;
    }

    // 1. Clean same-branch `checkout -B main --track=direct c1-branch`
    let index_before_clean = fs::read(p.join(".libra").join("index")).expect("read index before");
    let out = run_libra_command(
        &["checkout", "-B", "main", "--track=direct", "c1-branch"],
        p,
    );
    assert!(
        !out.status.success(),
        "same-branch checkout -B must fail when sub/z_fail.txt hits EACCES"
    );
    assert_eq!(
        fs::read_to_string(p.join("a_modified.txt")).expect("read a_modified.txt"),
        "a-v2\n",
        "earlier modified file must be rolled back to exact pre-checkout content"
    );
    assert_eq!(
        fs::read_to_string(p.join("b_deleted.txt")).expect("read b_deleted.txt"),
        "b-v2\n",
        "earlier deleted file must be restored on mid-restore rollback"
    );
    assert!(
        !p.join("c_created.txt").exists(),
        "newly created file must be removed on mid-restore rollback"
    );
    assert!(
        !p.join("d_newdir").exists(),
        "newly created file and parent directory must be removed on mid-restore rollback"
    );
    assert_eq!(
        fs::read_to_string(sub.join("keep.txt")).expect("read sub/keep.txt"),
        "keep\n"
    );
    assert!(!sub.join("z_fail.txt").exists());
    assert_eq!(
        fs::read(p.join(".libra").join("index")).expect("read index after clean fail"),
        index_before_clean,
        "index must remain byte-for-byte untouched on failed same-branch -B"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout).trim(),
        c2,
        "main ref must be rolled back to c2"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.remote").as_deref(),
        Some("origin")
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.merge").as_deref(),
        Some("refs/heads/prior-main")
    );

    // 2. Dirty `-f` same-branch `checkout -f -B main --track=direct c1-branch`:
    //    must NOT discard pre-existing dirty edits or custom executable mode!
    fs::write(p.join("a_modified.txt"), "dirty-a-user-edit\n").expect("dirty a_modified.txt");
    fs::set_permissions(p.join("a_modified.txt"), fs::Permissions::from_mode(0o755))
        .expect("chmod a_modified.txt 0755");
    fs::write(p.join("b_deleted.txt"), "dirty-b-user-edit\n").expect("dirty b_deleted.txt");
    fs::write(p.join("keep_untracked.txt"), "untracked\n").expect("write untracked");
    let index_before_force =
        fs::read(p.join(".libra").join("index")).expect("read index before -f");

    let force_out = run_libra_command(
        &[
            "checkout",
            "-f",
            "-B",
            "main",
            "--track=direct",
            "c1-branch",
        ],
        p,
    );
    assert!(
        !force_out.status.success(),
        "same-branch checkout -f -B must fail when sub/z_fail.txt hits EACCES"
    );
    assert_eq!(
        fs::read_to_string(p.join("a_modified.txt")).expect("read dirty a_modified.txt"),
        "dirty-a-user-edit\n",
        "dirty tracked edits on modified file must NOT be discarded when -f -B fails mid-restore"
    );
    let restored_mode = fs::symlink_metadata(p.join("a_modified.txt"))
        .expect("stat a_modified.txt")
        .permissions()
        .mode();
    assert_eq!(
        restored_mode & 0o777,
        0o755,
        "pre-checkout executable permissions on dirty file must be restored"
    );
    assert_eq!(
        fs::read_to_string(p.join("b_deleted.txt")).expect("read dirty b_deleted.txt"),
        "dirty-b-user-edit\n",
        "dirty tracked edits on deleted file must NOT be discarded when -f -B fails mid-restore"
    );
    assert!(
        !p.join("c_created.txt").exists(),
        "newly created file must be removed after failed -f -B"
    );
    assert!(
        !p.join("d_newdir").exists(),
        "newly created dir must be removed after failed -f -B"
    );
    assert_eq!(
        fs::read_to_string(p.join("keep_untracked.txt")).expect("read untracked"),
        "untracked\n"
    );
    assert_eq!(
        fs::read(p.join(".libra").join("index")).expect("read index after -f fail"),
        index_before_force,
        "index must remain byte-for-byte untouched on failed same-branch -f -B"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout).trim(),
        c2,
        "main ref must be rolled back to c2 after failed -f -B"
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.remote").as_deref(),
        Some("origin")
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.merge").as_deref(),
        Some("refs/heads/prior-main")
    );
}

/// Cross-platform regression for Codex R4 Finding #2 (missing blob on later file):
/// When same-branch `checkout -f -B` targets a commit where an earlier file would
/// be overwritten/deleted and a later file's blob object is missing, the pre-verify
/// and rollback path must preserve all dirty edits, leave no partial files, and roll
/// back the index, branch ref, and tracking config cleanly on both SQLite and Redb.
#[test]
fn checkout_same_branch_force_reset_missing_blob_preserves_dirty_edits() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], p),
        "init repo",
    );
    configure_identity_via_cli(p);

    // Commit 1 (`c1`): `a_first.txt` + `z_missing.txt` (ordered after `a_first.txt`).
    fs::write(p.join("a_first.txt"), "a-v1\n").expect("write a_first.txt v1");
    fs::write(p.join("z_missing.txt"), "z-missing-blob-payload\n").expect("write z_missing.txt");
    let z_oid = libra::command::calc_file_blob_hash(p.join("z_missing.txt"))
        .expect("hash z_missing.txt")
        .to_string();
    assert_cli_success(
        &run_libra_command(&["add", "a_first.txt", "z_missing.txt"], p),
        "stage c1 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "c1-branch"], p),
        "create c1-branch",
    );

    // Commit 2 (`c2`): modify `a_first.txt`, add `b_removed.txt`, remove `z_missing.txt`.
    fs::write(p.join("a_first.txt"), "a-v2\n").expect("write a_first.txt v2");
    fs::write(p.join("b_removed.txt"), "b-v2\n").expect("write b_removed.txt v2");
    assert_cli_success(
        &run_libra_command(&["rm", "z_missing.txt"], p),
        "rm z_missing.txt",
    );
    assert_cli_success(
        &run_libra_command(&["add", "a_first.txt", "b_removed.txt"], p),
        "stage c2 changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Remove the loose blob object for `z_missing.txt`.
    let z_blob_path = p
        .join(".libra")
        .join("objects")
        .join(&z_oid[..2])
        .join(&z_oid[2..]);
    fs::remove_file(&z_blob_path).expect("remove loose blob object for z_missing.txt");

    assert_cli_success(
        &run_libra_command(&["config", "set", "branch.main.remote", "origin"], p),
        "set prior remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "branch.main.merge",
                "refs/heads/prior-main",
            ],
            p,
        ),
        "set prior merge",
    );

    // Dirty tracked edits that `-f` would otherwise discard if restore proceeded partially.
    fs::write(p.join("a_first.txt"), "dirty-a-preserved\n").expect("dirty a_first.txt");
    fs::write(p.join("b_removed.txt"), "dirty-b-preserved\n").expect("dirty b_removed.txt");
    let index_before = fs::read(p.join(".libra").join("index")).expect("read index before");

    let out = run_libra_command(
        &[
            "checkout",
            "-f",
            "-B",
            "main",
            "--track=direct",
            "c1-branch",
        ],
        p,
    );
    assert!(
        !out.status.success(),
        "checkout -f -B must fail when z_missing.txt blob is missing"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read object"),
        "expected missing-blob error, got:\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(p.join("a_first.txt")).expect("read a_first.txt"),
        "dirty-a-preserved\n",
        "dirty edit on a_first.txt must be preserved"
    );
    assert_eq!(
        fs::read_to_string(p.join("b_removed.txt")).expect("read b_removed.txt"),
        "dirty-b-preserved\n",
        "dirty edit on b_removed.txt must be preserved"
    );
    assert!(!p.join("z_missing.txt").exists());
    assert_eq!(
        fs::read(p.join(".libra").join("index")).expect("read index after"),
        index_before,
        "index must remain unchanged"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout).trim(),
        c2
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.remote").as_deref(),
        Some("origin")
    );
    assert_eq!(
        csr_libra_config_get(p, "branch.main.merge").as_deref(),
        Some("refs/heads/prior-main")
    );
}

/// Regression for Codex R4 Finding #1 (multi-process CLI concurrency):
/// Concurrent `checkout -B topic <c2>` in main worktree and `checkout topic`
/// in a linked worktree must serialize via `branch-attach.lock`: exactly one
/// worktree may own `topic`, and the branch tip must match the winner's commit
/// (never moving `topic` to `c2` while `wt1` finishes attaching at `c1`).
#[test]
fn checkout_force_reset_concurrent_worktree_attach_preserves_ownership_invariants() {
    let parent = tempdir().expect("parent tempdir");
    let main_dir = parent.path().join("main");
    fs::create_dir_all(&main_dir).expect("create main dir");

    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], &main_dir),
        "init repo",
    );
    configure_identity_via_cli(&main_dir);

    fs::write(main_dir.join("file.txt"), "c1\n").expect("write c1");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], &main_dir),
        "add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &main_dir),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &main_dir).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], &main_dir),
        "create topic at c1",
    );

    fs::write(main_dir.join("file.txt"), "c2\n").expect("write c2");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], &main_dir),
        "add c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &main_dir),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &main_dir).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    let wt1_dir = parent.path().join("wt1");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt1",
                "--path",
                wt1_dir.to_string_lossy().as_ref(),
                "--detach",
            ],
            &main_dir,
        ),
        "add detached wt1",
    );

    let main_path = main_dir.clone();
    let wt1_path = wt1_dir.clone();
    let c2_arg = c2.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b1 = barrier.clone();
    let b2 = barrier.clone();

    let h_reset = std::thread::spawn(move || {
        b1.wait();
        run_libra_command(&["checkout", "-B", "topic", &c2_arg], &main_path)
    });
    let h_attach = std::thread::spawn(move || {
        b2.wait();
        run_libra_command(&["checkout", "topic"], &wt1_path)
    });

    let reset_out = h_reset.join().expect("join reset thread");
    let attach_out = h_attach.join().expect("join attach thread");

    // Exactly one of the two competing branch claims may succeed.
    assert_ne!(
        reset_out.status.success(),
        attach_out.status.success(),
        "exactly one worktree may claim 'topic'; reset_ok={}, attach_ok={}\nreset stderr:\n{}\nattach stderr:\n{}",
        reset_out.status.success(),
        attach_out.status.success(),
        String::from_utf8_lossy(&reset_out.stderr),
        String::from_utf8_lossy(&attach_out.stderr),
    );

    let topic_tip = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/topic"], &main_dir).stdout,
    )
    .trim()
    .to_string();
    let main_sym = run_libra_command(&["symbolic-ref", "HEAD"], &main_dir);
    let wt1_sym = run_libra_command(&["symbolic-ref", "HEAD"], &wt1_dir);

    if reset_out.status.success() {
        assert_eq!(
            String::from_utf8_lossy(&main_sym.stdout).trim(),
            "refs/heads/topic"
        );
        assert!(
            !wt1_sym.status.success(),
            "wt1 must stay detached when main won topic"
        );
        assert_eq!(topic_tip, c2, "topic tip must match main's -B target c2");
    } else {
        assert_eq!(
            String::from_utf8_lossy(&wt1_sym.stdout).trim(),
            "refs/heads/topic"
        );
        assert_eq!(
            String::from_utf8_lossy(&main_sym.stdout).trim(),
            "refs/heads/main",
            "main must remain on main when wt1 won topic"
        );
        assert_eq!(
            topic_tip, c1,
            "topic tip must remain at c1 when wt1 won the lock race (never moved to c2)"
        );
        assert_eq!(
            fs::read_to_string(wt1_dir.join("file.txt")).expect("read wt1 file.txt"),
            "c1\n"
        );
    }
}

/// Codex R6 Finding #1 regression: `checkout -f -B` / `-b` with a tracked file
/// larger than the former 512 MiB backup cap must (1) succeed without rejecting
/// the rollback snapshot and clean up `.libra/tmp/checkout-restore-*`, and
/// (2) restore the full >512 MiB file intact when restore fails mid-way.
#[test]
fn checkout_large_file_over_512mib_succeeds_and_rolls_back() {
    use std::io::{Read, Seek, SeekFrom, Write};

    const LARGE_FILE_LEN: u64 = 513 * 1024 * 1024;
    const HEADER: &[u8; 8] = b"HEAD513M";
    const TRAILER: &[u8; 8] = b"TAIL513M";

    let write_sparse_large_file = |path: &std::path::Path| {
        let mut f = fs::File::create(path).expect("create large sparse file");
        f.set_len(LARGE_FILE_LEN).expect("set_len 513 MiB");
        f.seek(SeekFrom::Start(0)).expect("seek start");
        f.write_all(HEADER).expect("write header");
        f.seek(SeekFrom::Start(LARGE_FILE_LEN - TRAILER.len() as u64))
            .expect("seek trailer");
        f.write_all(TRAILER).expect("write trailer");
        f.flush().expect("flush large sparse file");
    };

    let assert_sparse_large_file = |path: &std::path::Path, label: &str| {
        let meta = fs::metadata(path).expect("stat restored large file");
        assert_eq!(
            meta.len(),
            LARGE_FILE_LEN,
            "{label}: restored file length must stay 513 MiB"
        );
        let mut f = fs::File::open(path).expect("open restored large file");
        let mut buf = vec![0u8; 64 * 1024];
        let mut offset: u64 = 0;
        let trailer_start = LARGE_FILE_LEN - TRAILER.len() as u64;
        loop {
            let n = f.read(&mut buf).expect("stream-read restored large file");
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            let chunk_start = offset;
            let chunk_end = offset + n as u64;
            // Verify header slice overlap `[0, HEADER.len())` for any chunk size.
            if chunk_start < HEADER.len() as u64 {
                let end = (HEADER.len() as u64).min(chunk_end);
                let len = (end - chunk_start) as usize;
                assert_eq!(
                    &chunk[..len],
                    &HEADER[chunk_start as usize..end as usize],
                    "{label}: header sentinel mismatch"
                );
            }
            // Verify every single interior byte in `[HEADER.len(), trailer_start)` is zero.
            let zero_lo = (HEADER.len() as u64).max(chunk_start);
            let zero_hi = trailer_start.min(chunk_end);
            if zero_lo < zero_hi {
                let lo = (zero_lo - chunk_start) as usize;
                let hi = (zero_hi - chunk_start) as usize;
                assert!(
                    chunk[lo..hi].iter().all(|&b| b == 0),
                    "{label}: unexpected non-zero interior byte in range [{zero_lo}, {zero_hi})"
                );
            }
            // Verify trailer slice overlap `[trailer_start, LARGE_FILE_LEN)` for any chunk size.
            if chunk_end > trailer_start {
                let start = trailer_start.max(chunk_start);
                let end = LARGE_FILE_LEN.min(chunk_end);
                let local_off = (start - chunk_start) as usize;
                let tail_off = (start - trailer_start) as usize;
                let len = (end - start) as usize;
                assert_eq!(
                    &chunk[local_off..local_off + len],
                    &TRAILER[tail_off..tail_off + len],
                    "{label}: trailer sentinel mismatch"
                );
            }
            offset = chunk_end;
        }
        assert_eq!(
            offset, LARGE_FILE_LEN,
            "{label}: full-file stream byte count mismatch"
        );
    };

    // Deterministic, privilege-independent, cross-platform test:
    // Part 1 triggers `RestoreError::WriteWorktree` on `z_blocked/z_fail.txt`
    // AFTER `a_large.bin` (513 MiB) is snapshotted and overwritten, verifying
    // full rollback of the >512 MiB file, HEAD attachment, and `refs/heads/main`.
    // Part 2 runs the same checkout cleanly and verifies success + staging cleanup.
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
        "init",
    );
    configure_identity_via_cli(root);

    let z_blocked = root.join("z_blocked");
    fs::create_dir_all(&z_blocked).expect("mkdir z_blocked");
    fs::write(root.join("a_large.bin"), b"c1-small\n").expect("write c1 a_large.bin");
    fs::write(z_blocked.join("keep.txt"), b"keep\n").expect("write keep.txt");
    fs::write(z_blocked.join("z_fail.txt"), b"c1-blocked\n").expect("write c1 z_fail.txt");
    assert_cli_success(&run_libra_command(&["add", "."], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    fs::write(root.join("a_large.bin"), b"c2-small\n").expect("write c2 a_large.bin");
    assert_cli_success(
        &run_libra_command(&["rm", "z_blocked/z_fail.txt"], root),
        "rm z_blocked/z_fail.txt",
    );
    assert_cli_success(&run_libra_command(&["add", "a_large.bin"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Replace `a_large.bin` with a 513 MiB dirty file and inject a deterministic
    // write failure on `z_blocked/z_fail.txt` (sorted after `a_large.bin`), so
    // `a_large.bin` is snapshotted and overwritten BEFORE restore fails.
    write_sparse_large_file(&root.join("a_large.bin"));
    let failed = run_libra_command_with_env(
        &["checkout", "-f", "-B", "main", &c1],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESTORE_FAIL_PATH", "z_blocked/z_fail.txt"),
        ],
    );
    assert!(
        !failed.status.success(),
        "checkout must fail on injected mid-restore write error"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        !stderr.contains("536870912") && !stderr.contains("backup exceeded"),
        "must not fail with legacy 512 MiB cap: {stderr}"
    );
    assert!(
        stderr.contains("failed to write worktree file") && stderr.contains("LBR-IO-002"),
        "must fail during worktree write on z_blocked/z_fail.txt, not preflight: {stderr}"
    );
    assert_sparse_large_file(&root.join("a_large.bin"), "mid-restore rollback");
    assert!(
        !z_blocked.join("z_fail.txt").exists(),
        "z_blocked/z_fail.txt must remain absent after rollback"
    );
    let sym_after_fail = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert_cli_success(&sym_after_fail, "HEAD must stay symbolic on main");
    assert_eq!(
        String::from_utf8_lossy(&sym_after_fail.stdout).trim(),
        "refs/heads/main",
        "HEAD must remain attached to refs/heads/main after rollback"
    );
    let main_ref_after_fail =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        main_ref_after_fail, c2,
        "refs/heads/main must be restored to c2 after rollback"
    );
    let head_after_fail =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after_fail, c2, "HEAD must stay at c2 after rollback");

    // Part 2: Without the fault, `checkout -f -B` with the 513 MiB file must
    // succeed cleanly and remove its temporary backup staging directory.
    let ok = run_libra_command(&["checkout", "-f", "-B", "main", &c1], root);
    assert_cli_success(&ok, "checkout -f -B with 513 MiB file must succeed");
    assert_eq!(
        fs::read(root.join("a_large.bin")).expect("read c1 a_large.bin"),
        b"c1-small\n"
    );
    assert_eq!(
        fs::read(z_blocked.join("z_fail.txt")).expect("read c1 z_fail.txt"),
        b"c1-blocked\n"
    );
    let sym_after_ok = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert_cli_success(
        &sym_after_ok,
        "HEAD must stay symbolic on main after success",
    );
    assert_eq!(
        String::from_utf8_lossy(&sym_after_ok.stdout).trim(),
        "refs/heads/main"
    );
    let main_ref_after_ok =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(main_ref_after_ok, c1, "refs/heads/main must move to c1");
    let head_after_ok =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after_ok, c1, "HEAD must move to c1");
    let tmp_dir = root.join(".libra").join("tmp");
    if tmp_dir.exists() {
        let leftover: Vec<_> = fs::read_dir(&tmp_dir)
            .expect("read .libra/tmp")
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("checkout-restore-")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "successful large-file checkout must clean up staging dir: {leftover:?}"
        );
    }
}

/// Codex R10 Finding #2 regression: `checkout --track=inherit <remote>/<branch>`
/// where the remote-tracking start point has no upstream of its own to inherit
/// must NOT write tracking config or claim tracking was configured in human or
/// JSON output.
#[test]
fn checkout_track_inherit_remote_start_does_not_report_tracking() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
        "init",
    );
    configure_identity_via_cli(root);
    fs::write(root.join("f.txt"), "v1\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Seed two remote-tracking refs with no upstream config of their own.
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "https://example.invalid/r.git"],
            root,
        ),
        "remote add origin",
    );
    for remote_ref in [
        "refs/remotes/origin/topic-human",
        "refs/remotes/origin/topic-json",
    ] {
        assert_cli_success(
            &run_libra_command(&["update-ref", remote_ref, &c1], root),
            "seed remote tracking ref",
        );
    }

    // 1. Human mode: branch is created and checked out, stderr warns, stdout
    //    prints branch switch only (never "set up to track"), and no tracking
    //    config is persisted.
    let human = run_libra_command(&["checkout", "--track=inherit", "origin/topic-human"], root);
    assert_cli_success(&human, "checkout --track=inherit origin/topic-human");
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    let human_stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        !human_stdout.contains("set up to track"),
        "human stdout must NOT claim tracking was configured, got stdout={human_stdout:?}"
    );
    assert!(
        human_stdout.contains("Switched to a new branch 'topic-human'"),
        "human stdout should still report switching to the created branch, got stdout={human_stdout:?}"
    );
    assert!(
        human_stderr.contains("asked to inherit tracking from 'origin/topic-human'"),
        "stderr should warn about missing inherited tracking, got stderr={human_stderr:?}"
    );
    let remote_cfg = run_libra_command(&["config", "--get", "branch.topic-human.remote"], root);
    assert!(
        !remote_cfg.status.success(),
        "branch.topic-human.remote must not be set, got: {}",
        String::from_utf8_lossy(&remote_cfg.stdout)
    );
    let merge_cfg = run_libra_command(&["config", "--get", "branch.topic-human.merge"], root);
    assert!(
        !merge_cfg.status.success(),
        "branch.topic-human.merge must not be set, got: {}",
        String::from_utf8_lossy(&merge_cfg.stdout)
    );

    // 2. JSON mode: `action` is `"create"` and `tracking` is `null`.
    let json_out = run_libra_command(
        &["--json", "checkout", "--track=inherit", "origin/topic-json"],
        root,
    );
    assert_cli_success(
        &json_out,
        "--json checkout --track=inherit origin/topic-json",
    );
    let json = parse_json_stdout(&json_out);
    assert_eq!(
        json["data"]["action"], "create",
        "JSON action must be 'create' when no tracking was configured: {json}"
    );
    assert!(
        json["data"]["tracking"].is_null(),
        "JSON tracking must be null when no tracking was configured: {json}"
    );
    assert_eq!(json["data"]["branch"], "topic-json");
    let remote_cfg_j = run_libra_command(&["config", "--get", "branch.topic-json.remote"], root);
    assert!(
        !remote_cfg_j.status.success(),
        "branch.topic-json.remote must not be set"
    );
}

/// Codex R10 Finding #3 regression: implicit path disambiguation in `checkout`
/// must propagate `core.ignorecase` config errors, corrupt index read errors,
/// and invalid pathspec syntax errors fail-closed instead of swallowing them
/// and falling through to unknown-branch diagnostics.
#[test]
fn checkout_path_disambiguation_propagates_config_and_index_errors() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
        "init",
    );
    configure_identity_via_cli(root);
    fs::write(root.join("README.md"), "hello\n").expect("write README.md");
    assert_cli_success(&run_libra_command(&["add", "README.md"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("README.md"), "dirty\n").expect("modify README.md");

    // 1. Invalid `core.ignorecase` must fail closed during `checkout <path>`.
    assert_cli_success(
        &run_libra_command(&["config", "core.ignorecase", "not-a-bool"], root),
        "set invalid core.ignorecase",
    );
    let bad_cfg = run_libra_command(&["--json", "checkout", "readme.md"], root);
    assert!(
        !bad_cfg.status.success(),
        "checkout with invalid core.ignorecase must fail"
    );
    let bad_cfg_err = String::from_utf8_lossy(&bad_cfg.stderr);
    assert!(
        bad_cfg_err.contains("unsupported core.ignorecase"),
        "expected core.ignorecase config error, got stderr={bad_cfg_err:?}"
    );
    assert!(
        bad_cfg_err.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for invalid core.ignorecase, got stderr={bad_cfg_err:?}"
    );
    assert!(
        !bad_cfg_err.contains("did not match any files"),
        "must not swallow config error into unknown-branch/pathspec miss: {bad_cfg_err:?}"
    );

    // Restore valid `core.ignorecase`.
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "core.ignorecase"], root),
        "unset core.ignorecase",
    );

    // 2. Invalid pathspec magic must fail closed with the pathspec error.
    let bad_magic = run_libra_command(&["checkout", ":(bogus)README.md"], root);
    assert!(
        !bad_magic.status.success(),
        "invalid pathspec magic must fail"
    );
    let bad_magic_err = String::from_utf8_lossy(&bad_magic.stderr);
    assert!(
        bad_magic_err.contains("unsupported pathspec magic 'bogus'"),
        "expected unsupported pathspec magic error, got stderr={bad_magic_err:?}"
    );

    // 3. Corrupt `.libra/index` must fail closed with an index read error.
    let index_path = root.join(".libra").join("index");
    let saved_index = fs::read(&index_path).expect("read valid index");
    fs::write(&index_path, b"NOT-A-VALID-DIRC-INDEX").expect("corrupt index");
    let bad_idx = run_libra_command(&["--json", "checkout", "README.md"], root);
    fs::write(&index_path, &saved_index).expect("restore valid index");
    assert!(
        !bad_idx.status.success(),
        "corrupt index must fail checkout"
    );
    let bad_idx_err = String::from_utf8_lossy(&bad_idx.stderr);
    assert!(
        bad_idx_err.contains("failed to read repository index"),
        "expected repository index read error, got stderr={bad_idx_err:?}"
    );
    assert!(
        bad_idx_err.contains("LBR-IO-001"),
        "expected LBR-IO-001 for corrupt index, got stderr={bad_idx_err:?}"
    );
}

// =========================================================================
// CSR-11..CSR-20 / CSR-29 / CSR-15a / CSR-30 integration tests
// =========================================================================

fn csr_libra_rev_parse(root: &Path, spec: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], root);
    assert_cli_success(&out, &format!("libra rev-parse {spec}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn csr_git_rev_parse(root: &Path, spec: &str) -> String {
    let out = csr_run_git_bytes(root, &["rev-parse", spec], None);
    assert!(
        out.status.success(),
        "git rev-parse {spec} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn csr_libra_head_sym(root: &Path) -> Option<String> {
    let out = run_libra_command(&["symbolic-ref", "HEAD"], root);
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

/// Fixture F11 (#712): C1 (`a.txt`="A1\n"), C2 (`a.txt`="A2\n", `dir/f`="F\n"),
/// branch `old` at C1, then `mv dir untracked && ln -s untracked dir` + `u.txt`="U\n".
#[cfg(unix)]
fn csr11_setup_pair() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let libra_repo = tempdir().expect("csr11 libra tempdir");
    let git_repo = tempdir().expect("csr11 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // Libra repo
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), "A1\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add a1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    let c1 = csr_libra_rev_parse(lp, "HEAD");
    assert_cli_success(
        &run_libra_command(&["branch", "old"], lp),
        "libra branch old",
    );
    fs::write(lp.join("a.txt"), "A2\n").expect("write a2");
    fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
    fs::write(lp.join("dir/f"), "F\n").expect("write dir/f");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "dir/f"], lp),
        "libra add C2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );
    fs::rename(lp.join("dir"), lp.join("untracked")).expect("mv dir untracked");
    std::os::unix::fs::symlink("untracked", lp.join("dir")).expect("symlink dir");
    fs::write(lp.join("u.txt"), "U\n").expect("write u.txt");

    // Git repo
    csr_init_git_repo(gp);
    fs::write(gp.join("a.txt"), "A1\n").expect("git write a1");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["branch", "old"], None)
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), "A2\n").expect("git write a2");
    fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
    fs::write(gp.join("dir/f"), "F\n").expect("git write dir/f");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt", "dir/f"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C2"], None)
            .status
            .success()
    );
    fs::rename(gp.join("dir"), gp.join("untracked")).expect("git mv dir untracked");
    std::os::unix::fs::symlink("untracked", gp.join("dir")).expect("git symlink dir");
    fs::write(gp.join("u.txt"), "U\n").expect("git write u.txt");

    (libra_repo, git_repo, c1)
}

/// CSR-11 (V1 / AC1–AC3): `checkout -f HEAD~1` does not follow a leading symlink
/// when deleting tracked paths absent from the target tree.
#[cfg(unix)]
#[test]
fn force_checkout_does_not_follow_leading_symlink() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        let (libra_repo, git_repo, c1) = csr11_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let ext_before = csr_worktree_snapshot(&lp.join("untracked"));

        let git_out = csr_run_git_bytes(gp, &["checkout", "-f", "HEAD~1"], None);
        assert!(
            git_out.status.success(),
            "git checkout -f HEAD~1 failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );

        let libra_out = run_libra_command(&["checkout", "-f", "HEAD~1"], lp);
        assert_cli_success(&libra_out, "AC1 libra checkout -f HEAD~1");

        // AC1: `untracked/` unchanged
        assert_eq!(
            csr_worktree_snapshot(&lp.join("untracked")),
            ext_before,
            "AC1 untracked/ must not be modified through leading symlink"
        );
        // AC2: worktree + index match Git
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC2 index must match Git"
        );
        // AC3: detached HEAD at C1
        assert_eq!(csr_libra_head_sym(lp), None, "AC3 HEAD must be detached");
        assert_eq!(
            csr_libra_rev_parse(lp, "HEAD"),
            c1,
            "AC3 HEAD must equal C1"
        );
    }
}

/// Fixture F12 (#713): C0 (`main`) has `f.txt` lines 1..=10, branch `other` (C1)
/// changes line 2 to `O2`; local edit either changes line 9 to `L9` (clean) or
/// line 2 to `L2` (conflict).
fn csr12_setup_pair(conflict: bool) -> (tempfile::TempDir, tempfile::TempDir, String) {
    let base_text = (1..=10).map(|n| format!("{n}\n")).collect::<String>();
    let other_text = base_text.replace("2\n", "O2\n");
    let local_text = if conflict {
        base_text.replace("2\n", "L2\n")
    } else {
        base_text.replace("9\n", "L9\n")
    };

    let libra_repo = tempdir().expect("csr12 libra tempdir");
    let git_repo = tempdir().expect("csr12 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("f.txt"), &base_text).expect("write base f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
        "commit C0",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "other"], lp),
        "checkout -b other",
    );
    fs::write(lp.join("f.txt"), &other_text).expect("write other f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "back to main",
    );
    fs::write(lp.join("f.txt"), &local_text).expect("write local f.txt");

    csr_init_git_repo(gp);
    fs::write(gp.join("f.txt"), &base_text).expect("git write base");
    assert!(
        csr_run_git_bytes(gp, &["add", "f.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C0"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "-b", "other"], None)
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), &other_text).expect("git write other");
    assert!(
        csr_run_git_bytes(gp, &["add", "f.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "main"], None)
            .status
            .success()
    );
    fs::write(gp.join("f.txt"), &local_text).expect("git write local");

    (libra_repo, git_repo, other_text)
}

/// CSR-12 (V1 / AC1–AC7): `checkout -m other` merges clean changes, creates
/// stages 1/2/3 & conflict markers on conflict, resolves back to stage 0 under
/// `checkout -f other`, and rejects `-f -m`.
#[test]
fn merge_checkout_creates_conflict_stages() {
    // AC1 & AC2: clean merge
    {
        let (libra_repo, git_repo, _other_text) = csr12_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let git_out = csr_run_git_bytes(gp, &["checkout", "-m", "other"], None);
        assert!(
            git_out.status.success(),
            "git clean checkout -m failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let libra_out = run_libra_command(&["checkout", "-m", "other"], lp);
        assert_cli_success(&libra_out, "AC1 libra checkout -m other");

        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/other"),
            "AC1 HEAD must point to refs/heads/other"
        );
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC2 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC2 index must match Git"
        );
    }

    // AC3, AC4, AC5, AC6: conflicted merge then `checkout -f other`
    {
        let (libra_repo, git_repo, other_text) = csr12_setup_pair(true);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let _git_out = csr_run_git_bytes(gp, &["checkout", "-m", "other"], None);
        let _libra_out = run_libra_command(&["checkout", "-m", "other"], lp);

        // AC3: HEAD points to refs/heads/other
        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/other"),
            "AC3 HEAD must switch to refs/heads/other even on conflict"
        );
        // AC4: f.txt bytes match Git verbatim and contain conflict markers
        let libra_bytes = fs::read(lp.join("f.txt")).expect("read libra f.txt");
        let git_bytes = fs::read(gp.join("f.txt")).expect("read git f.txt");
        let libra_str = String::from_utf8_lossy(&libra_bytes);
        assert!(
            libra_str.contains("<<<<<<<")
                && libra_str.contains("=======")
                && libra_str.contains(">>>>>>>"),
            "AC4 conflict markers missing: {libra_str}"
        );
        assert_eq!(
            libra_bytes,
            git_bytes,
            "AC4 f.txt bytes must match Git verbatim:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&libra_bytes),
            String::from_utf8_lossy(&git_bytes)
        );
        // AC5: ls-files --stage -- f.txt matches Git (3 lines, stages 1/2/3)
        let libra_stage = run_libra_command(&["ls-files", "--stage", "--", "f.txt"], lp);
        assert_cli_success(&libra_stage, "libra ls-files --stage -- f.txt");
        let git_stage = csr_run_git_bytes(gp, &["ls-files", "--stage", "--", "f.txt"], None);
        assert!(git_stage.status.success(), "git ls-files --stage");
        let libra_stage_out = String::from_utf8_lossy(&libra_stage.stdout).into_owned();
        let git_stage_out = String::from_utf8_lossy(&git_stage.stdout).into_owned();
        assert_eq!(
            libra_stage_out.lines().count(),
            3,
            "AC5 expected 3 stage lines, got:\n{libra_stage_out}"
        );
        assert_eq!(
            libra_stage_out, git_stage_out,
            "AC5 ls-files --stage must match Git"
        );

        // AC6: `checkout -f other` resolves back to single stage 0 entry == C1
        let force_out = run_libra_command(&["checkout", "-f", "other"], lp);
        assert_cli_success(&force_out, "AC6 libra checkout -f other");
        let resolved_stage = run_libra_command(&["ls-files", "--stage", "--", "f.txt"], lp);
        assert_cli_success(&resolved_stage, "AC6 ls-files after force");
        let resolved_lines: Vec<_> = String::from_utf8_lossy(&resolved_stage.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            resolved_lines.len(),
            1,
            "AC6 expected exactly 1 stage 0 entry, got: {resolved_lines:?}"
        );
        assert!(
            resolved_lines[0].contains(" 0\t"),
            "AC6 expected stage 0 entry, got: {:?}",
            resolved_lines[0]
        );
        assert_eq!(
            fs::read_to_string(lp.join("f.txt")).expect("read resolved f.txt"),
            other_text,
            "AC6 f.txt must equal C1 content"
        );
    }

    // AC7: `-f -m other` rejected with LBR-CLI-002 and state unchanged
    {
        let (libra_repo, _gr, _other_text) = csr12_setup_pair(true);
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "-f", "-m", "other"], lp);
        assert!(!out.status.success(), "AC7 -f -m must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC7 expected LBR-CLI-002, got stderr:\n{stderr}"
        );
        assert_eq!(
            csr_libra_snapshot(lp),
            before,
            "AC7 state must be unchanged"
        );
    }
}

/// CSR-12 (V2 / AC8): injected failure after writing merged index rolls back
/// HEAD, refs, index, and worktree verbatim with `LBR-IO-002`.
#[test]
fn merge_checkout_failure_rolls_back() {
    let (libra_repo, _gr, _other_text) = csr12_setup_pair(false);
    let lp = libra_repo.path();
    let before = csr_libra_snapshot(lp);

    let out = run_libra_command_with_env(
        &["checkout", "-m", "other"],
        lp,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHECKOUT_MERGE_FAIL_AFTER_INDEX", "1"),
        ],
    );
    assert!(!out.status.success(), "AC8 injected failure must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-IO-002"),
        "AC8 expected LBR-IO-002, got stderr:\n{stderr}"
    );
    assert_eq!(
        csr_libra_snapshot(lp),
        before,
        "AC8 state must roll back verbatim"
    );
}

/// Fixture F13 (#714): `main` C1 has `dir/file`="D\n" and `F.t`="T1\n"; worktree
/// replaces `dir/` with regular file `dir`="X\n" and modifies `F.t`="T2\n".
fn csr13_setup_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr13 libra tempdir");
    let git_repo = tempdir().expect("csr13 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
    fs::write(lp.join("dir/file"), "D\n").expect("write dir/file");
    fs::write(lp.join("F.t"), "T1\n").expect("write F.t");
    assert_cli_success(
        &run_libra_command(&["add", "dir/file", "F.t"], lp),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    fs::remove_dir_all(lp.join("dir")).expect("rm -r dir");
    fs::write(lp.join("dir"), "X\n").expect("write file dir");
    fs::write(lp.join("F.t"), "T2\n").expect("modify F.t");

    csr_init_git_repo(gp);
    fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
    fs::write(gp.join("dir/file"), "D\n").expect("git write dir/file");
    fs::write(gp.join("F.t"), "T1\n").expect("git write F.t");
    assert!(
        csr_run_git_bytes(gp, &["add", "dir/file", "F.t"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    fs::remove_dir_all(gp.join("dir")).expect("git rm -r dir");
    fs::write(gp.join("dir"), "X\n").expect("git write file dir");
    fs::write(gp.join("F.t"), "T2\n").expect("git modify F.t");

    (libra_repo, git_repo)
}

/// CSR-13 (V1 / AC1–AC5): tracked directory replaced by a regular file does not
/// fail `status` with `LBR-IO-001`, matches `git status --porcelain`, and plain
/// `checkout HEAD` is a no-op preserving worktree, index, and branch attachment.
#[test]
fn tracked_dir_replaced_by_file_status_and_noop() {
    let (libra_repo, git_repo) = csr13_setup_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1: `libra status` exit 0, no LBR-IO-001
    let status_out = run_libra_command(&["status"], lp);
    assert_cli_success(&status_out, "AC1 libra status");
    assert!(
        !String::from_utf8_lossy(&status_out.stderr).contains("Error-Code: LBR-IO-001"),
        "AC1 stderr must not contain LBR-IO-001"
    );

    // AC2: `libra status --porcelain` matches `git status --porcelain`
    let libra_porcelain = run_libra_command(&["status", "--porcelain"], lp);
    assert_cli_success(&libra_porcelain, "AC2 libra status --porcelain");
    let git_porcelain = csr_run_git_bytes(gp, &["status", "--porcelain"], None);
    assert!(git_porcelain.status.success(), "git status --porcelain");
    let lp_stdout = String::from_utf8_lossy(&libra_porcelain.stdout);
    let gp_stdout = String::from_utf8_lossy(&git_porcelain.stdout);
    assert!(
        lp_stdout.contains(" D dir/file"),
        "AC2 expected ' D dir/file' in porcelain output, got:\n{lp_stdout}"
    );
    assert_eq!(lp_stdout, gp_stdout, "AC2 porcelain output must match Git");

    // AC3–AC5: plain `libra checkout HEAD` exits 0, preserves wt/idx and main branch
    let wt_before = csr_worktree_snapshot(lp);
    let idx_before = csr03_libra_index_snapshot(lp);
    let co_out = run_libra_command(&["checkout", "HEAD"], lp);
    assert_cli_success(&co_out, "AC3 libra checkout HEAD");
    assert_eq!(
        csr_worktree_snapshot(lp),
        wt_before,
        "AC4 worktree unchanged"
    );
    assert_eq!(
        csr03_libra_index_snapshot(lp),
        idx_before,
        "AC4 index unchanged"
    );
    assert_eq!(
        csr_libra_head_sym(lp).as_deref(),
        Some("refs/heads/main"),
        "AC5 HEAD must remain on refs/heads/main"
    );
}

/// CSR-29 (V1 / AC1–AC2): `checkout --force HEAD` removes the blocking regular
/// file `dir`, restores `dir/file` and `F.t`, and keeps `HEAD` attached to `main`.
#[test]
fn force_head_recovers_dir_and_ft() {
    let (libra_repo, git_repo) = csr13_setup_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let git_out = csr_run_git_bytes(gp, &["checkout", "--force", "HEAD"], None);
    assert!(
        git_out.status.success(),
        "git checkout --force HEAD failed: {}",
        String::from_utf8_lossy(&git_out.stderr)
    );
    let libra_out = run_libra_command(&["checkout", "--force", "HEAD"], lp);
    assert_cli_success(&libra_out, "AC1 libra checkout --force HEAD");

    assert_eq!(
        csr_worktree_snapshot(lp),
        csr_worktree_snapshot(gp),
        "AC1 worktree must match Git"
    );
    assert_eq!(
        csr03_libra_index_snapshot(lp),
        csr03_git_index_snapshot(gp),
        "AC1 index must match Git"
    );
    assert_eq!(
        csr_libra_head_sym(lp).as_deref(),
        Some("refs/heads/main"),
        "AC2 HEAD must stay attached to refs/heads/main"
    );
}

/// Fixture F14 (#715): `main` has `dir/file`="F\n", branch `t` changes `dir/file`
/// to "F2\n"; worktree replaces `dir` with a symlink to external `<ext>` (`e`="E\n").
#[cfg(unix)]
fn csr14_setup_pair() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let libra_repo = tempdir().expect("csr14 libra tempdir");
    let git_repo = tempdir().expect("csr14 git tempdir");
    let libra_ext = tempdir().expect("csr14 libra ext");
    let git_ext = tempdir().expect("csr14 git ext");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    fs::write(libra_ext.path().join("e"), "E\n").expect("write libra ext/e");
    fs::write(git_ext.path().join("e"), "E\n").expect("write git ext/e");

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::create_dir_all(lp.join("dir")).expect("mkdir dir");
    fs::write(lp.join("dir/file"), "F\n").expect("write dir/file");
    assert_cli_success(&run_libra_command(&["add", "dir/file"], lp), "add F");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], lp),
        "commit main",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "t"], lp),
        "checkout -b t",
    );
    fs::write(lp.join("dir/file"), "F2\n").expect("write F2");
    assert_cli_success(&run_libra_command(&["add", "dir/file"], lp), "add F2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t", "--no-verify"], lp),
        "commit t",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "back to main",
    );
    fs::remove_dir_all(lp.join("dir")).expect("rm -r dir");
    std::os::unix::fs::symlink(libra_ext.path(), lp.join("dir")).expect("symlink dir");

    csr_init_git_repo(gp);
    fs::create_dir_all(gp.join("dir")).expect("git mkdir dir");
    fs::write(gp.join("dir/file"), "F\n").expect("git write F");
    assert!(
        csr_run_git_bytes(gp, &["add", "dir/file"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "main"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "-b", "t"], None)
            .status
            .success()
    );
    fs::write(gp.join("dir/file"), "F2\n").expect("git write F2");
    assert!(
        csr_run_git_bytes(gp, &["add", "dir/file"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "t"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "main"], None)
            .status
            .success()
    );
    fs::remove_dir_all(gp.join("dir")).expect("git rm -r dir");
    std::os::unix::fs::symlink(git_ext.path(), gp.join("dir")).expect("git symlink dir");

    (libra_repo, git_repo, libra_ext, git_ext)
}

/// CSR-14 (V1 / AC1–AC3): `checkout --force HEAD` replaces a leading directory
/// symlink with a real directory without modifying `<ext>`, and non-force
/// `checkout t` never writes into `<ext>`.
#[cfg(unix)]
#[test]
fn force_replaces_leading_dir_symlink() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        // AC1 & AC2: `checkout --force HEAD`
        {
            let (libra_repo, git_repo, libra_ext, _git_ext) = csr14_setup_pair();
            let lp = libra_repo.path();
            let gp = git_repo.path();
            let ext_before = csr_worktree_snapshot(libra_ext.path());

            let git_out = csr_run_git_bytes(gp, &["checkout", "--force", "HEAD"], None);
            assert!(
                git_out.status.success(),
                "git checkout --force HEAD failed: {}",
                String::from_utf8_lossy(&git_out.stderr)
            );
            let libra_out = run_libra_command(&["checkout", "--force", "HEAD"], lp);
            assert_cli_success(&libra_out, "AC1 libra checkout --force HEAD");

            let dir_meta = fs::symlink_metadata(lp.join("dir")).expect("lstat dir");
            assert!(
                dir_meta.is_dir() && !dir_meta.file_type().is_symlink(),
                "AC1 dir must be a real directory"
            );
            assert_eq!(
                csr_worktree_snapshot(lp),
                csr_worktree_snapshot(gp),
                "AC1 worktree must match Git"
            );
            assert_eq!(
                csr03_libra_index_snapshot(lp),
                csr03_git_index_snapshot(gp),
                "AC1 index must match Git"
            );
            assert_eq!(
                csr_worktree_snapshot(libra_ext.path()),
                ext_before,
                "AC2 external symlink target must not be modified"
            );
        }

        // AC3: non-force `checkout t` must not touch `<ext>`
        {
            let (libra_repo, _git_repo, libra_ext, _git_ext) = csr14_setup_pair();
            let lp = libra_repo.path();
            let ext_before = csr_worktree_snapshot(libra_ext.path());

            let _out = run_libra_command(&["checkout", "t"], lp);
            assert_eq!(
                csr_worktree_snapshot(libra_ext.path()),
                ext_before,
                "AC3 non-force checkout must never write into symlink target <ext>"
            );
        }
    }
}

/// Fixture F15 (#716): `main` C1 (`a.txt`="A1\n") -> C2 (`a.txt`="A2\n", `b.txt`="B\n"),
/// branch `s1` from C1 adding `n.txt`="N\n".
fn csr15_setup_pair() -> (tempfile::TempDir, tempfile::TempDir, String, String) {
    let libra_repo = tempdir().expect("csr15 libra tempdir");
    let git_repo = tempdir().expect("csr15 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), "A1\n").expect("write A1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "add A1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );
    let l_c1 = csr_libra_rev_parse(lp, "HEAD");
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "s1"], lp),
        "create s1",
    );
    fs::write(lp.join("n.txt"), "N\n").expect("write N");
    assert_cli_success(&run_libra_command(&["add", "n.txt"], lp), "add N");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C3", "--no-verify"], lp),
        "commit C3",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "back to main",
    );
    fs::write(lp.join("a.txt"), "A2\n").expect("write A2");
    fs::write(lp.join("b.txt"), "B\n").expect("write B");
    assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], lp), "add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "commit C2",
    );

    csr_init_git_repo(gp);
    fs::write(gp.join("a.txt"), "A1\n").expect("git write A1");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    let g_c1 = csr_git_rev_parse(gp, "HEAD");
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "-b", "s1"], None)
            .status
            .success()
    );
    fs::write(gp.join("n.txt"), "N\n").expect("git write N");
    assert!(
        csr_run_git_bytes(gp, &["add", "n.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C3"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "main"], None)
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), "A2\n").expect("git write A2");
    fs::write(gp.join("b.txt"), "B\n").expect("git write B");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt", "b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C2"], None)
            .status
            .success()
    );

    (libra_repo, git_repo, l_c1, g_c1)
}

/// CSR-15 (V1 / AC1–AC6): `checkout --orphan <new-branch> [<start-point>]`
/// populates index and worktree from `<start-point>`, creates root commit on
/// first commit, rejects unknown start-point with `LBR-CLI-003`, and preserves
/// index/worktree when `<start-point>` is omitted.
#[test]
fn orphan_with_start_point() {
    // Control: Git without start-point retains `b.txt`
    let git_no_sp_wt = {
        let (_lr, git_repo, _lc1, _gc1) = csr15_setup_pair();
        let gp = git_repo.path();
        assert!(
            csr_run_git_bytes(gp, &["checkout", "--orphan", "fresh2"], None)
                .status
                .success()
        );
        csr_worktree_snapshot(gp)
    };

    // AC1–AC4: `checkout --orphan fresh C1` then `commit -m root`
    {
        let (libra_repo, git_repo, l_c1, g_c1) = csr15_setup_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let git_out = csr_run_git_bytes(gp, &["checkout", "--orphan", "fresh", &g_c1], None);
        assert!(
            git_out.status.success(),
            "git checkout --orphan fresh C1 failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let git_sp_wt = csr_worktree_snapshot(gp);
        assert_ne!(
            git_sp_wt, git_no_sp_wt,
            "control: orphan with C1 must differ from orphan without start-point"
        );

        let libra_out = run_libra_command(&["checkout", "--orphan", "fresh", &l_c1], lp);
        assert_cli_success(&libra_out, "AC1 libra checkout --orphan fresh C1");

        // AC1: HEAD symbolic to refs/heads/fresh and unborn
        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/fresh"),
            "AC1 HEAD must point to refs/heads/fresh"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/fresh"], lp)
                .status
                .success(),
            "AC1 refs/heads/fresh must be unborn"
        );
        // AC2 & AC3: index and worktree match Git
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC2 index must match Git"
        );
        assert_eq!(
            csr_worktree_snapshot(lp),
            git_sp_wt,
            "AC3 worktree must match Git"
        );
        // AC4: first commit is a root commit (no `parent ` line)
        let commit_out = run_libra_command(&["commit", "-m", "root", "--no-verify"], lp);
        assert_cli_success(&commit_out, "AC4 libra commit -m root");
        let cat_out = run_libra_command(&["cat-file", "-p", "HEAD"], lp);
        assert_cli_success(&cat_out, "AC4 cat-file -p HEAD");
        let cat_text = String::from_utf8_lossy(&cat_out.stdout);
        assert!(
            !cat_text.lines().any(|line| line.starts_with("parent ")),
            "AC4 root commit must have no parent line, got:\n{cat_text}"
        );
    }

    // AC5: invalid start-point rejected with LBR-CLI-003, state unchanged
    {
        let (libra_repo, _gr, _lc1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "--orphan", "bad", "nosuch"], lp);
        assert!(!out.status.success(), "AC5 unknown start-point must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-003"),
            "AC5 expected LBR-CLI-003, got stderr:\n{stderr}"
        );
        assert_eq!(
            csr_libra_snapshot(lp),
            before,
            "AC5 state must be unchanged"
        );
    }

    // AC6: without start-point, index and worktree are preserved
    {
        let (libra_repo, _gr, _lc1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        let wt_before = csr_worktree_snapshot(lp);
        let idx_before = csr03_libra_index_snapshot(lp);
        let out = run_libra_command(&["checkout", "--orphan", "fresh2"], lp);
        assert_cli_success(&out, "AC6 libra checkout --orphan fresh2");
        assert_eq!(
            csr_worktree_snapshot(lp),
            wt_before,
            "AC6 worktree preserved"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC6 index preserved"
        );
        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/fresh2"),
            "AC6 HEAD symbolic to refs/heads/fresh2"
        );
    }
}

/// CSR-15a (V1 / AC1–AC5): orphan start-point refuses overwriting staged,
/// unstaged, and untracked changes with `LBR-CONFLICT-002` (listing the path),
/// and rolls back atomically with `LBR-IO-002` on injected mid-write failure.
#[test]
fn orphan_start_point_dirty_conflict_and_rollback() {
    // AC1 & AC4: staged modification to `a.txt`
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        fs::write(lp.join("a.txt"), "S\n").expect("write S");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "stage a.txt");
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "--orphan", "o1", &l_c1], lp);
        assert!(!out.status.success(), "AC1 staged conflict must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC1 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert!(
            stderr.contains("a.txt"),
            "AC4 stderr must list conflicting path a.txt, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC1 state unchanged");
    }

    // AC2: unstaged modification to `a.txt`
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        fs::write(lp.join("a.txt"), "W\n").expect("write W");
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "--orphan", "o2", &l_c1], lp);
        assert!(!out.status.success(), "AC2 unstaged conflict must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC2 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC2 state unchanged");
    }

    // AC3: untracked `n.txt` overwritten by `s1`
    {
        let (libra_repo, _gr, _l_c1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        fs::write(lp.join("n.txt"), "U\n").expect("write U");
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "--orphan", "o3", "s1"], lp);
        assert!(!out.status.success(), "AC3 untracked overwrite must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC3 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC3 state unchanged");
        assert_eq!(
            fs::read_to_string(lp.join("n.txt")).expect("read n.txt"),
            "U\n",
            "AC3 n.txt preserved"
        );
    }

    // AC5: injected failure after writing index rolls back verbatim with LBR-IO-002
    {
        let (libra_repo, _gr, l_c1, _gc1) = csr15_setup_pair();
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command_with_env(
            &["checkout", "--orphan", "o5", &l_c1],
            lp,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHECKOUT_ORPHAN_FAIL_AFTER_INDEX", "1"),
            ],
        );
        assert!(!out.status.success(), "AC5 injected failure must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-IO-002"),
            "AC5 expected LBR-IO-002, got:\n{stderr}"
        );
        assert_eq!(
            csr_libra_snapshot(lp),
            before,
            "AC5 state must roll back verbatim"
        );
    }
}

/// CSR-16 (V1 / AC1–AC4): `checkout -b another` on an unborn orphan branch `o`
/// switches unborn `HEAD` to `refs/heads/another`, preserves index/worktree,
/// leaves no `refs/heads/o`, and keeps normal committed `-b` unchanged.
#[test]
fn checkout_b_from_unborn_orphan() {
    // AC1–AC3: unborn orphan `o` -> `checkout -b another`
    {
        let libra_repo = tempdir().expect("csr16 libra tempdir");
        let git_repo = tempdir().expect("csr16 git tempdir");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("a.txt"), "A\n").expect("write a.txt");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "add a.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "--orphan", "o"], lp),
            "checkout --orphan o",
        );

        csr_init_git_repo(gp);
        fs::write(gp.join("a.txt"), "A\n").expect("git write a.txt");
        assert!(
            csr_run_git_bytes(gp, &["add", "a.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(gp, &["checkout", "--orphan", "o"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(gp, &["checkout", "-b", "another"], None)
                .status
                .success()
        );

        let wt_before = csr_worktree_snapshot(lp);
        let idx_before = csr03_libra_index_snapshot(lp);
        let out = run_libra_command(&["checkout", "-b", "another"], lp);
        assert_cli_success(&out, "AC1 libra checkout -b another on unborn orphan");

        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/another"),
            "AC2 HEAD symbolic to refs/heads/another"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/another"], lp)
                .status
                .success(),
            "AC2 refs/heads/another must be unborn"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/o"], lp)
                .status
                .success(),
            "AC3 refs/heads/o must not exist"
        );
        assert_eq!(
            csr_worktree_snapshot(lp),
            wt_before,
            "AC2 worktree unchanged"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            idx_before,
            "AC2 index unchanged"
        );
    }

    // AC4: normal committed `main` -> `checkout -b n2`
    {
        let libra_repo = tempdir().expect("csr16 committed tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("a.txt"), "A\n").expect("write a.txt");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "add a.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        let c1 = csr_libra_rev_parse(lp, "HEAD");
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "n2"], lp),
            "AC4 libra checkout -b n2",
        );
        assert_eq!(
            csr_libra_rev_parse(lp, "refs/heads/n2"),
            c1,
            "AC4 refs/heads/n2 must point to C1"
        );
    }
}

/// CSR-17 (V1 / AC1–AC3): multi-remote DWIM ambiguity fails with
/// `LBR-CONFLICT-002` and `'topic' matched multiple (2) remote tracking branches`
/// without falling back to pathspec restoration, while `checkout -- topic`
/// still restores the file.
#[test]
fn dwim_ambiguous_remote_does_not_fallback_to_pathspec() {
    let root = tempdir().expect("csr17 root tempdir");
    let o1_dir = root.path().join("o1");
    let o2_dir = root.path().join("o2");
    let r_dir = root.path().join("repo");
    fs::create_dir_all(&o1_dir).expect("mkdir o1");
    fs::create_dir_all(&o2_dir).expect("mkdir o2");
    fs::create_dir_all(&r_dir).expect("mkdir repo");

    // Remote O1: branch `topic` with `o1.txt`="1\n"
    csr_init_git_repo(&o1_dir);
    assert!(
        csr_run_git_bytes(&o1_dir, &["checkout", "-q", "-b", "topic"], None)
            .status
            .success()
    );
    fs::write(o1_dir.join("o1.txt"), "1\n").expect("write o1.txt");
    assert!(
        csr_run_git_bytes(&o1_dir, &["add", "o1.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&o1_dir, &["commit", "-q", "-m", "O1"], None)
            .status
            .success()
    );

    // Remote O2: branch `topic` with `o2.txt`="2\n"
    csr_init_git_repo(&o2_dir);
    assert!(
        csr_run_git_bytes(&o2_dir, &["checkout", "-q", "-b", "topic"], None)
            .status
            .success()
    );
    fs::write(o2_dir.join("o2.txt"), "2\n").expect("write o2.txt");
    assert!(
        csr_run_git_bytes(&o2_dir, &["add", "o2.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&o2_dir, &["commit", "-q", "-m", "O2"], None)
            .status
            .success()
    );

    // Local Libra repo R: tracked file `topic`="T\n", modified to "M\n"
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

    // AC1 & AC2: `checkout topic` fails with LBR-CONFLICT-002 + count, state unchanged
    let before = csr_libra_snapshot(&r_dir);
    let out = run_libra_command(&["checkout", "topic"], &r_dir);
    assert!(!out.status.success(), "AC1 checkout topic must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CONFLICT-002"),
        "AC1 expected LBR-CONFLICT-002, got:\n{stderr}"
    );
    assert!(
        stderr.contains("'topic' matched multiple (2) remote tracking branches"),
        "AC2 expected count wording, got:\n{stderr}"
    );
    assert_eq!(csr_libra_snapshot(&r_dir), before, "AC1 state unchanged");
    assert_eq!(
        fs::read_to_string(r_dir.join("topic")).expect("read topic"),
        "M\n",
        "AC1 file topic must not be overwritten"
    );

    // AC3: explicit `checkout -- topic` restores `topic` to "T\n"
    let restore_out = run_libra_command(&["checkout", "--", "topic"], &r_dir);
    assert_cli_success(&restore_out, "AC3 libra checkout -- topic");
    assert_eq!(
        fs::read_to_string(r_dir.join("topic")).expect("read restored topic"),
        "T\n",
        "AC3 checkout -- topic must restore tracked content"
    );
}

/// Fixture F18 (#723): on `topic`, C0 (`a.txt`="A\n", `b.txt`="B0\n") -> C1
/// (`b.txt`="B1\n"); `stage_conflict=false` stages `a.txt`="AS\n", `true` stages `b.txt`="BS\n".
fn csr18_setup_pair(
    stage_conflict: bool,
) -> (tempfile::TempDir, tempfile::TempDir, String, String) {
    let libra_repo = tempdir().expect("csr18 libra tempdir");
    let git_repo = tempdir().expect("csr18 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], lp),
        "libra checkout -b topic",
    );
    fs::write(lp.join("a.txt"), "A\n").expect("write A");
    fs::write(lp.join("b.txt"), "B0\n").expect("write B0");
    assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], lp), "add C0");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
        "commit C0",
    );
    let l_c0 = csr_libra_rev_parse(lp, "HEAD");
    fs::write(lp.join("b.txt"), "B1\n").expect("write B1");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], lp), "add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );
    if stage_conflict {
        fs::write(lp.join("b.txt"), "BS\n").expect("write BS");
        assert_cli_success(&run_libra_command(&["add", "b.txt"], lp), "stage BS");
    } else {
        fs::write(lp.join("a.txt"), "AS\n").expect("write AS");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "stage AS");
    }

    csr_init_git_repo(gp);
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "-b", "topic"], None)
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), "A\n").expect("git write A");
    fs::write(gp.join("b.txt"), "B0\n").expect("git write B0");
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt", "b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C0"], None)
            .status
            .success()
    );
    let g_c0 = csr_git_rev_parse(gp, "HEAD");
    fs::write(gp.join("b.txt"), "B1\n").expect("git write B1");
    assert!(
        csr_run_git_bytes(gp, &["add", "b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "C1"], None)
            .status
            .success()
    );
    if stage_conflict {
        fs::write(gp.join("b.txt"), "BS\n").expect("git write BS");
        assert!(
            csr_run_git_bytes(gp, &["add", "b.txt"], None)
                .status
                .success()
        );
    } else {
        fs::write(gp.join("a.txt"), "AS\n").expect("git write AS");
        assert!(
            csr_run_git_bytes(gp, &["add", "a.txt"], None)
                .status
                .success()
        );
    }

    (libra_repo, git_repo, l_c0, g_c0)
}

/// CSR-18 (V1 / AC1–AC4): `checkout -B topic C0` resets `topic` to `C0`, keeps
/// `HEAD` attached to `refs/heads/topic`, preserves staged mergeable `a.txt`,
/// and refuses conflicting staged `b.txt` with `LBR-CONFLICT-002`.
#[test]
fn force_branch_b_preserves_staged_mergeable_changes() {
    // AC1–AC3: mergeable staged change preserved
    {
        let (libra_repo, git_repo, l_c0, g_c0) = csr18_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let git_out = csr_run_git_bytes(gp, &["checkout", "-B", "topic", &g_c0], None);
        assert!(
            git_out.status.success(),
            "git checkout -B topic C0 failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let libra_out = run_libra_command(&["checkout", "-B", "topic", &l_c0], lp);
        assert_cli_success(&libra_out, "AC1 libra checkout -B topic C0");

        assert_eq!(
            csr_libra_rev_parse(lp, "refs/heads/topic"),
            l_c0,
            "AC1 refs/heads/topic must be reset to C0"
        );
        assert_eq!(
            csr_libra_head_sym(lp).as_deref(),
            Some("refs/heads/topic"),
            "AC2 HEAD must stay attached to refs/heads/topic"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC3 index must match Git"
        );
        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC3 worktree must match Git"
        );
    }

    // AC4: conflicting staged change rejected with LBR-CONFLICT-002
    {
        let (libra_repo, _gr, l_c0, _g_c0) = csr18_setup_pair(true);
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "-B", "topic", &l_c0], lp);
        assert!(
            !out.status.success(),
            "AC4 conflicting checkout -B must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC4 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC4 state unchanged");
    }
}

/// CSR-19 (V1 / AC1–AC8): `checkout <branch>` DWIM-resolves any unique remote
/// (including non-`origin`), honors `checkout.defaultRemote`, uses the local
/// remote-tracking ref without running `pull`, and emits `pulled: false` +
/// `tracking.remote` in `--json`.
#[test]
fn dwim_single_non_origin_remote() {
    let setup_f19 = |with_origin: bool| {
        let root = tempdir().expect("csr19 root tempdir");
        let u_dir = root.path().join("upstream_remote");
        let o_dir = root.path().join("origin_remote");
        let l_dir = root.path().join("libra_repo");
        let g_dir = root.path().join("git_repo");
        fs::create_dir_all(&u_dir).expect("mkdir u");
        fs::create_dir_all(&o_dir).expect("mkdir o");
        fs::create_dir_all(&l_dir).expect("mkdir l");
        fs::create_dir_all(&g_dir).expect("mkdir g");

        // Remote U: branch `feat` at U1 (`f.txt`="F1\n")
        csr_init_git_repo(&u_dir);
        assert!(
            csr_run_git_bytes(&u_dir, &["checkout", "-q", "-b", "feat"], None)
                .status
                .success()
        );
        fs::write(u_dir.join("f.txt"), "F1\n").expect("write F1");
        assert!(
            csr_run_git_bytes(&u_dir, &["add", "f.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&u_dir, &["commit", "-q", "-m", "U1"], None)
                .status
                .success()
        );
        let u1 = csr_git_rev_parse(&u_dir, "HEAD");

        // Remote O: branch `feat` at O1 (`f.txt`="O1\n")
        csr_init_git_repo(&o_dir);
        assert!(
            csr_run_git_bytes(&o_dir, &["checkout", "-q", "-b", "feat"], None)
                .status
                .success()
        );
        fs::write(o_dir.join("f.txt"), "O1\n").expect("write O1");
        assert!(
            csr_run_git_bytes(&o_dir, &["add", "f.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&o_dir, &["commit", "-q", "-m", "O1"], None)
                .status
                .success()
        );
        let o1 = csr_git_rev_parse(&o_dir, "HEAD");
        assert_ne!(u1, o1);

        // Libra repo R
        init_repo_via_cli(&l_dir);
        configure_identity_via_cli(&l_dir);
        fs::write(l_dir.join("r.txt"), "R\n").expect("write R");
        assert_cli_success(&run_libra_command(&["add", "r.txt"], &l_dir), "add r.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "R", "--no-verify"], &l_dir),
            "commit R",
        );
        assert_cli_success(
            &run_libra_command(
                &["remote", "add", "upstream", &u_dir.to_string_lossy()],
                &l_dir,
            ),
            "remote add upstream",
        );
        assert_cli_success(
            &run_libra_command(&["fetch", "upstream"], &l_dir),
            "fetch upstream",
        );
        if with_origin {
            assert_cli_success(
                &run_libra_command(
                    &["remote", "add", "origin", &o_dir.to_string_lossy()],
                    &l_dir,
                ),
                "remote add origin",
            );
            assert_cli_success(
                &run_libra_command(&["fetch", "origin"], &l_dir),
                "fetch origin",
            );
        }

        // Git repo G
        csr_init_git_repo(&g_dir);
        fs::write(g_dir.join("r.txt"), "R\n").expect("git write R");
        assert!(
            csr_run_git_bytes(&g_dir, &["add", "r.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&g_dir, &["commit", "-q", "-m", "R"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(
                &g_dir,
                &["remote", "add", "upstream", &u_dir.to_string_lossy()],
                None,
            )
            .status
            .success()
        );
        assert!(
            csr_run_git_bytes(&g_dir, &["fetch", "-q", "upstream"], None)
                .status
                .success()
        );
        if with_origin {
            assert!(
                csr_run_git_bytes(
                    &g_dir,
                    &["remote", "add", "origin", &o_dir.to_string_lossy()],
                    None,
                )
                .status
                .success()
            );
            assert!(
                csr_run_git_bytes(&g_dir, &["fetch", "-q", "origin"], None)
                    .status
                    .success()
            );
        }

        (root, u_dir, l_dir, g_dir, u1, o1)
    };

    // AC1, AC2, AC3, AC8: unique non-origin remote `upstream/feat`
    {
        let (_root, _u, l_dir, g_dir, u1, _o1) = setup_f19(false);
        assert!(
            csr_run_git_bytes(&g_dir, &["checkout", "feat"], None)
                .status
                .success()
        );
        let out = run_libra_command(&["checkout", "feat"], &l_dir);
        assert_cli_success(&out, "AC1 libra checkout feat");

        assert_eq!(
            csr_libra_rev_parse(&l_dir, "refs/heads/feat"),
            u1,
            "AC1 feat must equal U1"
        );
        assert_eq!(
            csr_libra_rev_parse(&l_dir, "refs/heads/feat"),
            csr_libra_rev_parse(&l_dir, "refs/remotes/upstream/feat"),
            "AC1 feat must match upstream/feat"
        );
        assert_eq!(
            csr_libra_head_sym(&l_dir).as_deref(),
            Some("refs/heads/feat"),
            "AC2 HEAD symbolic to refs/heads/feat"
        );
        assert_eq!(
            csr_libra_config_get(&l_dir, "branch.feat.remote"),
            csr_git_config_get(&g_dir, "branch.feat.remote"),
            "AC3 branch.feat.remote"
        );
        assert_eq!(
            csr_libra_config_get(&l_dir, "branch.feat.remote").as_deref(),
            Some("upstream")
        );
        assert_eq!(
            csr_libra_config_get(&l_dir, "branch.feat.merge"),
            csr_git_config_get(&g_dir, "branch.feat.merge"),
            "AC3 branch.feat.merge"
        );
        assert_eq!(
            csr_libra_config_get(&l_dir, "branch.feat.merge").as_deref(),
            Some("refs/heads/feat")
        );
        assert_eq!(
            csr_worktree_snapshot(&l_dir),
            csr_worktree_snapshot(&g_dir),
            "AC8 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(&l_dir),
            csr03_git_index_snapshot(&g_dir),
            "AC8 index must match Git"
        );
    }

    // AC4: both `origin/feat` and `upstream/feat` with `checkout.defaultRemote=upstream`
    {
        let (_root, _u, l_dir, _g_dir, u1, o1) = setup_f19(true);
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "checkout.defaultRemote", "upstream"],
                &l_dir,
            ),
            "set checkout.defaultRemote",
        );
        let out = run_libra_command(&["checkout", "feat"], &l_dir);
        assert_cli_success(&out, "AC4 checkout feat with defaultRemote=upstream");
        let feat = csr_libra_rev_parse(&l_dir, "refs/heads/feat");
        assert_eq!(feat, u1, "AC4 feat must point to U1");
        assert_ne!(feat, o1, "AC4 feat must not point to O1");
    }

    // AC5: remote advances to U2 after fetch -> checkout uses local U1 without pulling
    {
        let (_root, u_dir, l_dir, g_dir, u1, _o1) = setup_f19(false);
        fs::write(u_dir.join("f.txt"), "F2\n").expect("write F2");
        assert!(
            csr_run_git_bytes(&u_dir, &["add", "f.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&u_dir, &["commit", "-q", "-m", "U2"], None)
                .status
                .success()
        );
        let u2 = csr_git_rev_parse(&u_dir, "HEAD");
        assert_ne!(u1, u2);

        assert!(
            csr_run_git_bytes(&g_dir, &["checkout", "feat"], None)
                .status
                .success()
        );
        let out = run_libra_command(&["checkout", "feat"], &l_dir);
        assert_cli_success(&out, "AC5 checkout feat after remote advance");
        assert_eq!(
            csr_libra_rev_parse(&l_dir, "refs/heads/feat"),
            u1,
            "AC5 feat must stay at local U1 (no pull)"
        );
        assert_eq!(
            csr_libra_rev_parse(&l_dir, "refs/remotes/upstream/feat"),
            u1,
            "AC5 refs/remotes/upstream/feat must stay at U1"
        );
        assert_eq!(
            csr_git_rev_parse(&g_dir, "refs/heads/feat"),
            u1,
            "AC5 control: Git stays at U1"
        );
    }

    // AC6 & AC7: `--json checkout feat` emits `pulled: false` and `tracking.remote == "upstream"`
    {
        let (_root, _u, l_dir, _g_dir, _u1, _o1) = setup_f19(false);
        let out = run_libra_command(&["--json", "checkout", "feat"], &l_dir);
        assert_cli_success(&out, "AC6 --json checkout feat");
        let json = parse_json_stdout(&out);
        assert_eq!(
            json["data"]["pulled"],
            serde_json::json!(false),
            "AC6 data.pulled must be false: {json}"
        );
        assert_eq!(
            json["data"]["tracking"]["remote"],
            serde_json::json!("upstream"),
            "AC7 data.tracking.remote must be upstream: {json}"
        );
    }
}

/// Fixture F20 (#1008): `source-conflict` has `destdir/foo` + `one`, `rd`/`rdb`
/// has file `destdir`="stuff\n"; worktree edits `keep.txt`="KL\n" + untracked
/// `n.txt`="N\n", optionally adding untracked `destdir/u.txt`="U\n".
fn csr20_setup_pair(with_untracked_in_destdir: bool) -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("csr20 libra tempdir");
    let git_repo = tempdir().expect("csr20 git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // Libra repo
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
        "checkout -b source-conflict HEAD~1",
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

    // Git repo
    csr_init_git_repo(gp);
    fs::write(gp.join("base"), "base\n").expect("git write base");
    assert!(
        csr_run_git_bytes(gp, &["add", "base"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "base"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-q", "--orphan", "rd"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["rm", "-rf", "-q", "."], None)
            .status
            .success()
    );
    fs::create_dir_all(gp.join("one")).expect("git mkdir one");
    fs::write(gp.join("one/file"), "stuff\n").expect("git write one/file");
    fs::write(gp.join("keep.txt"), "K\n").expect("git write keep.txt");
    assert!(
        csr_run_git_bytes(gp, &["add", "one/file", "keep.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "Common"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["mv", "one/file", "destdir"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "rd"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(
            gp,
            &["checkout", "-q", "-b", "source-conflict", "HEAD~1"],
            None
        )
        .status
        .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["rm", "-rf", "-q", "one"], None)
            .status
            .success()
    );
    fs::write(gp.join("one"), "").expect("git write empty one");
    fs::create_dir_all(gp.join("destdir")).expect("git mkdir destdir");
    fs::write(gp.join("destdir/foo"), "").expect("git write destdir/foo");
    assert!(csr_run_git_bytes(gp, &["add", "-A"], None).status.success());
    assert!(
        csr_run_git_bytes(gp, &["commit", "-q", "-m", "source-conflict"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["branch", "rdb", "rd"], None)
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

/// CSR-20 (V1 / AC1, AC3, AC5): ordinary `checkout -q rd^0` replaces non-empty
/// tracked `destdir/` with file `destdir`, keeps local edits & untracked files,
/// detaches at `rd`, and refuses with `LBR-CONFLICT-002` when `destdir/` has an
/// untracked file.
#[test]
fn replace_non_empty_tracked_dir_with_file() {
    // AC1 & AC5: tracked-only `destdir/` replaced cleanly
    {
        let (libra_repo, git_repo) = csr20_setup_pair(false);
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let rd_oid = csr_libra_rev_parse(lp, "rd");

        let git_out = csr_run_git_bytes(gp, &["checkout", "-q", "rd^0"], None);
        assert!(
            git_out.status.success(),
            "git checkout -q rd^0 failed: {}",
            String::from_utf8_lossy(&git_out.stderr)
        );
        let libra_out = run_libra_command(&["checkout", "-q", "rd^0"], lp);
        assert_cli_success(&libra_out, "AC1 libra checkout -q rd^0");

        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "AC1 worktree must match Git"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "AC1 index must match Git"
        );
        assert_eq!(csr_libra_head_sym(lp), None, "AC5 HEAD must be detached");
        assert_eq!(csr_libra_rev_parse(lp, "HEAD"), rd_oid, "AC5 HEAD == rd");
    }

    // AC3: untracked file inside `destdir/` fails with LBR-CONFLICT-002
    {
        let (libra_repo, _gr) = csr20_setup_pair(true);
        let lp = libra_repo.path();
        let before = csr_libra_snapshot(lp);
        let out = run_libra_command(&["checkout", "-q", "rd^0"], lp);
        assert!(!out.status.success(), "AC3 untracked in destdir/ must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC3 expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert_eq!(csr_libra_snapshot(lp), before, "AC3 state unchanged");
        assert_eq!(
            fs::read_to_string(lp.join("destdir/u.txt")).expect("read destdir/u.txt"),
            "U\n",
            "AC3 destdir/u.txt preserved"
        );
    }
}

/// CSR-30 (V1 / AC1–AC2, AC5): `checkout --force rd^0` replaces non-empty
/// `destdir/` containing untracked `destdir/u.txt` with file `destdir`, matches
/// Git worktree & index, and detaches HEAD at `rd`.
#[test]
fn force_replace_non_empty_dir_with_file() {
    let (libra_repo, git_repo) = csr20_setup_pair(true);
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let rd_oid = csr_libra_rev_parse(lp, "rd");

    let git_out = csr_run_git_bytes(gp, &["checkout", "--force", "rd^0"], None);
    assert!(
        git_out.status.success(),
        "git checkout --force rd^0 failed: {}",
        String::from_utf8_lossy(&git_out.stderr)
    );
    let libra_out = run_libra_command(&["checkout", "--force", "rd^0"], lp);
    assert_cli_success(&libra_out, "AC1 libra checkout --force rd^0");

    assert!(lp.join("destdir").is_file(), "AC1 destdir must be a file");
    assert_eq!(
        fs::read_to_string(lp.join("destdir")).expect("read destdir"),
        "stuff\n",
        "AC1 destdir content must be stuff\\n"
    );
    assert_eq!(
        csr_worktree_snapshot(lp),
        csr_worktree_snapshot(gp),
        "AC2 worktree must match Git"
    );
    assert_eq!(
        csr03_libra_index_snapshot(lp),
        csr03_git_index_snapshot(gp),
        "AC2 index must match Git"
    );
    assert_eq!(csr_libra_head_sym(lp), None, "AC5 HEAD must be detached");
    assert_eq!(csr_libra_rev_parse(lp, "HEAD"), rd_oid, "AC5 HEAD == rd");
}

/// Wave-V Finding #4: `checkout -m` refuses FIFO local files, symlink ancestors,
/// and swapped symlink leaves fail-closed without hanging, reading external
/// secrets, or writing outside the worktree.
#[cfg(unix)]
#[test]
fn checkout_merge_refuses_fifo_and_symlink_escape_fail_closed() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    // Sub-test A: FIFO replacing a tracked local file must fail closed promptly (no hang).
    {
        let repo = tempdir().expect("fifo repo tempdir");
        let lp = repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("f.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
            "commit C0",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "other"], lp),
            "checkout -b other",
        );
        fs::write(lp.join("f.txt"), "other\n").expect("write other");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add other");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], lp),
            "back to main",
        );

        fs::remove_file(lp.join("f.txt")).expect("remove f.txt");
        let c_fifo = CString::new(lp.join("f.txt").as_os_str().as_bytes()).expect("fifo CString");
        // SAFETY: `c_fifo` is a valid NUL-terminated path in our test tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let head_before = csr_libra_head_sym(lp);
        let index_before = csr03_libra_index_snapshot(lp);
        let out = run_libra_command(&["checkout", "-m", "other"], lp);
        assert!(
            !out.status.success(),
            "checkout -m on FIFO must fail closed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("non-regular"),
            "expected non-regular refusal, got:\n{stderr}"
        );
        assert_eq!(
            csr_libra_head_sym(lp),
            head_before,
            "HEAD must remain on main"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            index_before,
            "index must remain unchanged"
        );
    }

    // Sub-test B: Symlink ancestor pointing outside the worktree must fail closed
    // without reading or writing files in the external target directory.
    {
        let repo = tempdir().expect("symlink ancestor repo tempdir");
        let outside = tempdir().expect("outside tempdir");
        let lp = repo.path();
        let ext = outside.path();
        fs::write(ext.join("f.txt"), "EXTERNAL_SECRET\n").expect("write ext f.txt");

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::create_dir_all(lp.join("sub")).expect("mkdir sub");
        fs::write(lp.join("sub/f.txt"), "line1\nline2\n").expect("write base sub/f.txt");
        assert_cli_success(&run_libra_command(&["add", "sub/f.txt"], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
            "commit C0",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "other"], lp),
            "checkout -b other",
        );
        fs::write(lp.join("sub/f.txt"), "line1-other\nline2\n").expect("write other sub/f.txt");
        fs::write(lp.join("sub/new.txt"), "created-on-other\n").expect("write sub/new.txt");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "add other");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], lp),
            "back to main",
        );

        fs::remove_dir_all(lp.join("sub")).expect("remove sub dir");
        std::os::unix::fs::symlink(ext, lp.join("sub")).expect("symlink sub -> ext");

        let head_before = csr_libra_head_sym(lp);
        let index_before = csr03_libra_index_snapshot(lp);
        let out = run_libra_command(&["checkout", "-m", "other"], lp);
        assert!(
            !out.status.success(),
            "checkout -m through symlink ancestor must fail closed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("symbolic link ancestor")
                || stderr.contains("would be overwritten by checkout"),
            "expected symlink ancestor / overwrite refusal, got:\n{stderr}"
        );
        assert_eq!(
            fs::read_to_string(ext.join("f.txt")).expect("read ext f.txt"),
            "EXTERNAL_SECRET\n",
            "external file must not be modified"
        );
        assert!(
            !ext.join("new.txt").exists(),
            "checkout -m must never create files outside the worktree"
        );
        assert_eq!(
            csr_libra_head_sym(lp),
            head_before,
            "HEAD must remain on main"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            index_before,
            "index must remain unchanged"
        );
    }

    // Sub-test C: Swapped symlink leaf replacing a tracked regular file must fail
    // closed without importing external file content into the merge or object store.
    {
        let repo = tempdir().expect("symlink leaf repo tempdir");
        let outside = tempdir().expect("outside leaf tempdir");
        let lp = repo.path();
        let secret_file = outside.path().join("secret.txt");
        fs::write(&secret_file, "TOP_SECRET_DATA\n").expect("write secret");

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("f.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
            "commit C0",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "other"], lp),
            "checkout -b other",
        );
        fs::write(lp.join("f.txt"), "other\n").expect("write other");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], lp), "add other");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "commit C1",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], lp),
            "back to main",
        );

        fs::remove_file(lp.join("f.txt")).expect("remove f.txt");
        std::os::unix::fs::symlink(&secret_file, lp.join("f.txt")).expect("symlink f.txt");

        let head_before = csr_libra_head_sym(lp);
        let index_before = csr03_libra_index_snapshot(lp);
        let out = run_libra_command(&["checkout", "-m", "other"], lp);
        assert!(
            !out.status.success(),
            "checkout -m on swapped symlink leaf must fail closed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("symbolic link"),
            "expected symbolic link refusal, got:\n{stderr}"
        );
        assert_eq!(
            fs::read_to_string(&secret_file).expect("read secret"),
            "TOP_SECRET_DATA\n"
        );
        assert_eq!(
            csr_libra_head_sym(lp),
            head_before,
            "HEAD must remain on main"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            index_before,
            "index must remain unchanged"
        );
    }
}

/// Wave-V Finding #14: `checkout -m` enforces per-file and aggregate byte limits
/// fail-closed before mutating HEAD/index/worktree, and spools payloads above the
/// in-memory threshold into `.libra/tmp` with RAII cleanup.
#[test]
fn checkout_merge_enforces_byte_budget_and_spools_cleanly() {
    let repo = tempdir().expect("budget repo tempdir");
    let lp = repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    let line_base = format!("{}\n", "a".repeat(80));
    let line_other = format!("other-{}\n", "a".repeat(74));
    let line_local = format!("local-{}\n{}\n", "b".repeat(74), "a".repeat(80));

    for name in ["f1.txt", "f2.txt", "f3.txt"] {
        fs::write(lp.join(name), format!("{line_base}middle\nend\n")).expect("write base");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
        "commit C0",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "other"], lp),
        "checkout -b other",
    );
    for name in ["f1.txt", "f2.txt", "f3.txt"] {
        fs::write(lp.join(name), format!("{line_base}middle\n{line_other}")).expect("write other");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "back to main",
    );
    for name in ["f1.txt", "f2.txt", "f3.txt"] {
        fs::write(lp.join(name), format!("{line_local}middle\nend\n")).expect("write local");
    }

    let before = csr_libra_snapshot(lp);

    // 1. Per-file byte limit exceeded -> fail closed, HEAD/index/worktree untouched.
    let per_file_out = run_libra_command_with_env(
        &["checkout", "-m", "other"],
        lp,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHECKOUT_MERGE_MAX_FILE_BYTES", "64"),
        ],
    );
    assert!(
        !per_file_out.status.success(),
        "exceeding per-file byte limit must fail"
    );
    let per_file_stderr = String::from_utf8_lossy(&per_file_out.stderr);
    assert!(
        per_file_stderr.contains("per-file limit"),
        "expected per-file limit message, got:\n{per_file_stderr}"
    );
    assert_eq!(
        csr_libra_snapshot(lp),
        before,
        "per-file refusal must leave HEAD/index/worktree untouched"
    );

    // 2. Aggregate byte limit exceeded across multiple files -> fail closed, untouched.
    let agg_out = run_libra_command_with_env(
        &["checkout", "-m", "other"],
        lp,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHECKOUT_MERGE_MAX_FILE_BYTES", "512"),
            ("LIBRA_TEST_CHECKOUT_MERGE_MAX_TOTAL_BYTES", "300"),
        ],
    );
    assert!(
        !agg_out.status.success(),
        "exceeding aggregate byte limit must fail"
    );
    let agg_stderr = String::from_utf8_lossy(&agg_out.stderr);
    assert!(
        agg_stderr.contains("aggregate byte limit"),
        "expected aggregate byte limit message, got:\n{agg_stderr}"
    );
    assert_eq!(
        csr_libra_snapshot(lp),
        before,
        "aggregate refusal must leave HEAD/index/worktree untouched"
    );

    // 3. Low in-memory threshold forces spooling to `.libra/tmp`, merges cleanly,
    //    and RAII drop removes the spool directory after completion.
    let spool_out = run_libra_command_with_env(
        &["checkout", "-m", "other"],
        lp,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHECKOUT_MERGE_IN_MEMORY_BYTES", "16"),
        ],
    );
    assert_cli_success(&spool_out, "spooled checkout -m must succeed");
    assert_eq!(
        csr_libra_head_sym(lp).as_deref(),
        Some("refs/heads/other"),
        "HEAD must switch to other"
    );
    let expected_merged = format!("{line_local}middle\n{line_other}");
    for name in ["f1.txt", "f2.txt", "f3.txt"] {
        assert_eq!(
            fs::read_to_string(lp.join(name)).expect("read merged file"),
            expected_merged,
            "spooled merge output for {name} must be exact"
        );
    }
    let tmp_dir = lp.join(".libra/tmp");
    if tmp_dir.exists() {
        let leftover: Vec<_> = fs::read_dir(&tmp_dir)
            .expect("read .libra/tmp")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("checkout-merge-spool-")
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "RAII Drop must clean up spool dirs, found: {leftover:?}"
        );
    }
}

/// Wave-V Codex R2 Finding #4: `checkout -m` must charge base/target/index blob
/// reads against the aggregate byte budget so multiple dirty paths with tiny
/// local files and tiny merged outputs cannot bypass `max_total_bytes`.
#[test]
fn checkout_merge_blob_reads_enforce_aggregate_budget_with_tiny_local_files() {
    let repo = tempdir().expect("blob budget repo tempdir");
    let lp = repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    let big_line = "x".repeat(76);
    for name in ["d1.txt", "d2.txt", "d3.txt", "d4.txt"] {
        fs::write(lp.join(name), format!("a\n{big_line}\n")).expect("write base");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C0", "--no-verify"], lp),
        "commit C0",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "other"], lp),
        "checkout -b other",
    );
    for name in ["d1.txt", "d2.txt", "d3.txt", "d4.txt"] {
        fs::write(lp.join(name), format!("b\n{big_line}\n")).expect("write other");
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "commit C1",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "back to main",
    );
    // Delete the large line locally so every local file is only 2 bytes (`a\n`)
    // and every clean 3-way merge output would also be only 2 bytes (`b\n`) —
    // 16 bytes combined across all 4 files, while base+target blobs total 632 bytes.
    for name in ["d1.txt", "d2.txt", "d3.txt", "d4.txt"] {
        fs::write(lp.join(name), "a\n").expect("write tiny local");
    }

    let before = csr_libra_snapshot(lp);

    let out = run_libra_command_with_env(
        &["checkout", "-m", "other"],
        lp,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHECKOUT_MERGE_MAX_FILE_BYTES", "256"),
            ("LIBRA_TEST_CHECKOUT_MERGE_MAX_TOTAL_BYTES", "200"),
        ],
    );
    assert!(
        !out.status.success(),
        "cumulative base/target blob reads exceeding aggregate budget must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("aggregate byte limit"),
        "expected aggregate byte limit diagnostic, got:\n{stderr}"
    );
    assert_eq!(
        csr_libra_snapshot(lp),
        before,
        "aggregate blob budget refusal must leave HEAD/index/worktree untouched"
    );
}

/// CSR2-05 (#704 / TC-2130 / `t/t5150-request-pull.sh#3-#4`):
/// `libra checkout <annotated-tag>` from a detached HEAD (without `--no-overlay`)
/// peels the annotated tag to its target commit, exits 0, detaches HEAD at the
/// peeled commit, and restores worktree & index matching Git 2.56.0. Also covers
/// lightweight tags, nested annotated tags (tag -> tag -> commit), and tags
/// sharing a prefix with existing tracked files.
#[test]
fn checkout_annotated_tag_from_detached_head_tc2130() {
    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    assert!(
        csr_run_git_bytes(gp, &["init", "-b", "main"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["config", "user.name", "Test User"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["config", "user.email", "test@example.com"], None)
            .status
            .success()
    );

    // Commit 1 (C1) with a file sharing the prefix of tag `initial`.
    for root in [lp, gp] {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("file.txt"), "v1\n").unwrap();
        fs::write(root.join("initial.txt"), "prefix-file\n").unwrap();
        fs::write(root.join("sub/only-v1.txt"), "only-v1\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    assert!(csr_run_git_bytes(gp, &["add", "."], None).status.success());
    assert!(
        csr_run_git_bytes(gp, &["commit", "-m", "C1"], None)
            .status
            .success()
    );

    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    let g_c1 = String::from_utf8_lossy(&csr_run_git_bytes(gp, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    // Create lightweight tag `lt-initial`, annotated tag `initial`, and nested
    // annotated tag `nested-initial` pointing to `initial`.
    assert_cli_success(
        &run_libra_command(&["tag", "lt-initial"], lp),
        "libra tag lt-initial",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "initial tag", "initial"], lp),
        "libra tag -a initial",
    );
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "nested tag", "nested-initial", "initial"],
            lp,
        ),
        "libra tag -a nested-initial",
    );
    assert!(
        csr_run_git_bytes(gp, &["tag", "lt-initial"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["tag", "-a", "-m", "initial tag", "initial"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(
            gp,
            &["tag", "-a", "-m", "nested tag", "nested-initial", "initial"],
            None,
        )
        .status
        .success()
    );

    // Confirm annotated and nested tag object OIDs differ from C1 commit OID.
    let l_initial_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "initial"], lp).stdout)
            .trim()
            .to_string();
    let l_nested_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "nested-initial"], lp).stdout)
            .trim()
            .to_string();
    assert_ne!(
        l_initial_oid, l_c1,
        "annotated tag 'initial' OID must differ from C1"
    );
    assert_ne!(
        l_nested_oid, l_initial_oid,
        "nested tag 'nested-initial' OID must differ from 'initial'"
    );
    assert_ne!(
        l_nested_oid, l_c1,
        "nested tag 'nested-initial' OID must differ from C1"
    );

    // Commit 2 (C2) and Commit 3 (C3).
    for root in [lp, gp] {
        fs::write(root.join("file.txt"), "v2\n").unwrap();
        fs::remove_file(root.join("sub/only-v1.txt")).unwrap();
        fs::write(root.join("extra.txt"), "v2-extra\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );
    assert!(csr_run_git_bytes(gp, &["add", "-A"], None).status.success());
    assert!(
        csr_run_git_bytes(gp, &["commit", "-m", "C2"], None)
            .status
            .success()
    );

    for root in [lp, gp] {
        fs::write(root.join("file.txt"), "v3\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add C3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C3", "--no-verify"], lp),
        "libra commit C3",
    );
    assert!(csr_run_git_bytes(gp, &["add", "-A"], None).status.success());
    assert!(
        csr_run_git_bytes(gp, &["commit", "-m", "C3"], None)
            .status
            .success()
    );

    for (label, detach_from, tag_name) in [
        ("annotated tag (TC-2130 / t5150#4)", "HEAD^", "initial"),
        ("lightweight tag from detached HEAD", "main", "lt-initial"),
        (
            "nested annotated tag from detached HEAD",
            "main",
            "nested-initial",
        ),
    ] {
        // First detach HEAD (mirroring t5150#3 before #4).
        assert_cli_success(
            &run_libra_command(&["checkout", "--detach", detach_from], lp),
            &format!("{label}: libra detach"),
        );
        assert!(
            csr_run_git_bytes(gp, &["checkout", "--detach", detach_from], None)
                .status
                .success(),
            "{label}: git detach"
        );

        let l_out = run_libra_command(&["checkout", tag_name], lp);
        assert_cli_success(&l_out, &format!("{label}: libra checkout {tag_name}"));
        let g_out = csr_run_git_bytes(gp, &["checkout", tag_name], None);
        assert!(g_out.status.success(), "{label}: git checkout {tag_name}");

        // HEAD must remain detached and resolve to peeled commit C1.
        let l_sym = run_libra_command(&["symbolic-ref", "HEAD"], lp);
        assert!(
            !l_sym.status.success(),
            "{label}: HEAD must be detached after checking out tag"
        );
        let l_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        let g_head =
            String::from_utf8_lossy(&csr_run_git_bytes(gp, &["rev-parse", "HEAD"], None).stdout)
                .trim()
                .to_string();
        assert_eq!(l_head, l_c1, "{label}: libra HEAD must peel to C1");
        assert_eq!(g_head, g_c1, "{label}: git HEAD must peel to C1");

        assert_eq!(
            csr_worktree_snapshot(lp),
            csr_worktree_snapshot(gp),
            "{label}: worktree snapshot must match Git 2.56"
        );
        assert_eq!(
            csr03_libra_index_snapshot(lp),
            csr03_git_index_snapshot(gp),
            "{label}: index snapshot must match Git 2.56"
        );

        // Return to `main` so next sub-case starts from a clean known state.
        assert_cli_success(&run_libra_command(&["checkout", "main"], lp), "return main");
        assert!(
            csr_run_git_bytes(gp, &["checkout", "main"], None)
                .status
                .success()
        );
    }
}

/// GIC-08 (#717 / TC-0357 / `t/t2017-checkout-orphan.sh#6`):
/// verifies `config --default ""` implicit get AND confirms that
/// `checkout --orphan gamma` and `checkout --orphan eta <start-point>` ignore
/// `branch.autosetupmerge=always`, point `symbolic-ref HEAD` to the new orphan
/// ref, and leave `HEAD^` unresolvable on both SQLite and pure-Redb.
#[test]
fn issue_717_checkout_orphan_ignores_autosetupmerge_and_config_default() {
    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        csr_run_git_bytes(gp, &["init", "-b", "main"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["config", "user.name", "Test User"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["config", "user.email", "test@example.com"], None)
            .status
            .success()
    );

    // Commit 1 on `main`, Commit 2 on `alpha`, then return to `main`.
    for root in [lp, gp] {
        fs::write(root.join("a.txt"), "c1\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    assert!(
        csr_run_git_bytes(gp, &["add", "a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(gp, &["commit", "-m", "c1"], None)
            .status
            .success()
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "alpha"], lp),
        "libra branch alpha",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-b", "alpha"], None)
            .status
            .success()
    );
    for root in [lp, gp] {
        fs::write(root.join("a.txt"), "c2\n").unwrap();
        fs::write(root.join("b.txt"), "alpha\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    assert!(csr_run_git_bytes(gp, &["add", "."], None).status.success());
    assert!(
        csr_run_git_bytes(gp, &["commit", "-m", "c2"], None)
            .status
            .success()
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], lp),
        "libra back to main",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "main"], None)
            .status
            .success()
    );

    // Enable `branch.autoSetupMerge=always` (and also verify lowercase
    // `branch.autosetupmerge` lookup via `config --default ""`).
    assert_cli_success(
        &run_libra_command(&["config", "branch.autoSetupMerge", "always"], lp),
        "libra set branch.autoSetupMerge",
    );
    assert!(
        csr_run_git_bytes(gp, &["config", "branch.autosetupmerge", "always"], None)
            .status
            .success()
    );

    // AC1 positive control: `config --default ""` returns existing value when present.
    let l_asm = run_libra_command(&["config", "--default", "", "branch.autoSetupMerge"], lp);
    assert_cli_success(&l_asm, "libra config --default existing key");
    assert_eq!(String::from_utf8_lossy(&l_asm.stdout), "always\n");

    let assert_orphan_state = |branch: &str| {
        for key in [
            format!("branch.{branch}.merge"),
            format!("branch.{branch}.remote"),
        ] {
            let l_cfg = run_libra_command(&["config", "--default", "", &key], lp);
            assert_cli_success(&l_cfg, &format!("libra config --default '' {key}"));
            let g_cfg = csr_run_git_bytes(gp, &["config", "--default", "", &key], None);
            assert!(g_cfg.status.success(), "git config --default '' {key}");
            assert_eq!(
                String::from_utf8_lossy(&l_cfg.stdout),
                "\n",
                "libra {key} must default to empty line"
            );
            assert_eq!(
                l_cfg.stdout, g_cfg.stdout,
                "libra config --default '' {key} must match Git"
            );
        }

        let l_sym = run_libra_command(&["symbolic-ref", "HEAD"], lp);
        assert_cli_success(&l_sym, &format!("libra symbolic-ref HEAD ({branch})"));
        let g_sym = csr_run_git_bytes(gp, &["symbolic-ref", "HEAD"], None);
        assert!(g_sym.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_sym.stdout).trim(),
            format!("refs/heads/{branch}")
        );
        assert_eq!(l_sym.stdout, g_sym.stdout);

        let l_parent = run_libra_command(&["rev-parse", "--verify", "HEAD^"], lp);
        let g_parent = csr_run_git_bytes(gp, &["rev-parse", "--verify", "HEAD^"], None);
        assert!(
            !l_parent.status.success(),
            "libra rev-parse --verify HEAD^ must fail on unborn {branch}"
        );
        assert!(
            !g_parent.status.success(),
            "git rev-parse --verify HEAD^ must fail on unborn {branch}"
        );
    };

    // AC2/AC3 step 1: `checkout --orphan gamma` (no start-point).
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "gamma"], lp),
        "libra checkout --orphan gamma",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "--orphan", "gamma"], None)
            .status
            .success(),
        "git checkout --orphan gamma"
    );
    assert_orphan_state("gamma");

    // AC2/AC3 step 2: return to `main`, then `checkout --orphan eta alpha` (with start-point).
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "main"], lp),
        "libra checkout -f main",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-f", "main"], None)
            .status
            .success(),
        "git checkout -f main"
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "eta", "alpha"], lp),
        "libra checkout --orphan eta alpha",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "--orphan", "eta", "alpha"], None)
            .status
            .success(),
        "git checkout --orphan eta alpha"
    );
    assert_orphan_state("eta");
    assert_eq!(
        csr_worktree_snapshot(lp),
        csr_worktree_snapshot(gp),
        "checkout --orphan eta alpha worktree must match Git"
    );

    // Positive control: `checkout -b tracked-control alpha` DOES record tracking
    // under `branch.autosetupmerge=always`, proving only `--orphan` skips it.
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "main"], lp),
        "libra checkout -f main before positive control",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-f", "main"], None)
            .status
            .success()
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "tracked-control", "alpha"], lp),
        "libra checkout -b tracked-control alpha",
    );
    assert!(
        csr_run_git_bytes(gp, &["checkout", "-b", "tracked-control", "alpha"], None)
            .status
            .success()
    );
    for (key, expected) in [
        ("branch.tracked-control.merge", "refs/heads/alpha\n"),
        ("branch.tracked-control.remote", ".\n"),
    ] {
        let l_cfg = run_libra_command(&["config", "--default", "", key], lp);
        assert_cli_success(&l_cfg, &format!("libra config --default '' {key}"));
        let g_cfg = csr_run_git_bytes(gp, &["config", "--default", "", key], None);
        assert!(g_cfg.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_cfg.stdout),
            expected,
            "positive control {key} must be set by branch.autosetupmerge=always"
        );
        assert_eq!(l_cfg.stdout, g_cfg.stdout);
    }
}

/// CSR2-04 (#702 / TC-0408 / `t/t2024-checkout-dwim.sh#6`): `checkout -p foo`
/// with multiple remotes carrying `foo` must skip remote-tracking DWIM,
/// emit zero `^hint: ` lines on stderr, exit 0, and leave `status -uno` clean.
#[test]
fn checkout_patch_multiple_remotes_no_dwim_advice_tc0408() {
    let root = tempdir().expect("csr2-04 root tempdir");
    let repo_a = root.path().join("repo_a");
    let repo_b = root.path().join("repo_b");
    let libra_dir = root.path().join("libra_work");
    let git_dir = root.path().join("git_work");
    for d in [&repo_a, &repo_b, &libra_dir, &git_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }

    // Remote repo_a: main + branch `foo`
    csr_init_git_repo(&repo_a);
    fs::write(repo_a.join("file.txt"), "base\n").expect("write base");
    assert!(
        csr_run_git_bytes(&repo_a, &["add", "file.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_a, &["commit", "-q", "-m", "base"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_a, &["checkout", "-q", "-b", "foo"], None)
            .status
            .success()
    );
    fs::write(repo_a.join("foo_a.txt"), "a\n").expect("write foo_a");
    assert!(
        csr_run_git_bytes(&repo_a, &["add", "foo_a.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_a, &["commit", "-q", "-m", "foo_a"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_a, &["checkout", "-q", "main"], None)
            .status
            .success()
    );

    // Remote repo_b: main + divergent branch `foo`
    csr_init_git_repo(&repo_b);
    fs::write(repo_b.join("file.txt"), "base\n").expect("write base b");
    assert!(
        csr_run_git_bytes(&repo_b, &["add", "file.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_b, &["commit", "-q", "-m", "base_b"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_b, &["checkout", "-q", "-b", "foo"], None)
            .status
            .success()
    );
    fs::write(repo_b.join("foo_b.txt"), "b\n").expect("write foo_b");
    assert!(
        csr_run_git_bytes(&repo_b, &["add", "foo_b.txt"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_b, &["commit", "-q", "-m", "foo_b"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&repo_b, &["checkout", "-q", "main"], None)
            .status
            .success()
    );

    // Set up Libra working repo with both remotes fetched and `main` checked out.
    init_repo_via_cli(&libra_dir);
    configure_identity_via_cli(&libra_dir);
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "repo_a", &repo_a.to_string_lossy()],
            &libra_dir,
        ),
        "remote add repo_a",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "repo_b", &repo_b.to_string_lossy()],
            &libra_dir,
        ),
        "remote add repo_b",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "repo_a"], &libra_dir),
        "fetch repo_a",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "repo_b"], &libra_dir),
        "fetch repo_b",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "main", "repo_a/main"], &libra_dir),
        "checkout -b main repo_a/main",
    );

    // Set up matching Git 2.56.0 repo for parity comparison.
    csr_init_git_repo(&git_dir);
    assert!(
        csr_run_git_bytes(
            &git_dir,
            &["remote", "add", "repo_a", &repo_a.to_string_lossy()],
            None
        )
        .status
        .success()
    );
    assert!(
        csr_run_git_bytes(
            &git_dir,
            &["remote", "add", "repo_b", &repo_b.to_string_lossy()],
            None
        )
        .status
        .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["fetch", "repo_a"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(&git_dir, &["fetch", "repo_b"], None)
            .status
            .success()
    );
    assert!(
        csr_run_git_bytes(
            &git_dir,
            &["checkout", "-q", "-b", "main", "repo_a/main"],
            None
        )
        .status
        .success()
    );

    // Case 1: `foo` absent from index (exact t2024#6 scenario).
    let g_out = csr_run_git_bytes(&git_dir, &["checkout", "-p", "foo"], Some(b""));
    let l_out = run_libra_command_with_stdin(&["checkout", "-p", "foo"], &libra_dir, "");
    assert_eq!(
        l_out.status.code(),
        g_out.status.code(),
        "exit code must match Git (0)"
    );
    assert_cli_success(&l_out, "libra checkout -p foo must exit 0");
    let l_stderr = String::from_utf8_lossy(&l_out.stderr);
    assert!(
        !l_stderr
            .lines()
            .any(|line| line.starts_with("hint: ") || line.starts_with("Hint:")),
        "checkout -p foo must emit zero hint lines, got:\n{l_stderr}"
    );
    assert_eq!(
        csr_libra_head_sym(&libra_dir).as_deref(),
        Some("refs/heads/main"),
        "HEAD must stay on main"
    );
    let status = run_libra_command(&["status", "-uno", "--porcelain"], &libra_dir);
    assert_cli_success(&status, "status -uno --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "status -uno must remain clean, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    // Case 2: `foo` present as a tracked file in index -> still skips DWIM cleanly.
    fs::write(libra_dir.join("foo"), "local-foo\n").expect("write foo");
    assert_cli_success(&run_libra_command(&["add", "foo"], &libra_dir), "add foo");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "track foo", "--no-verify"], &libra_dir),
        "commit foo",
    );
    let l_out_tracked = run_libra_command_with_stdin(&["checkout", "-p", "foo"], &libra_dir, "");
    assert_cli_success(&l_out_tracked, "checkout -p foo when tracked must exit 0");
    let stderr_tracked = String::from_utf8_lossy(&l_out_tracked.stderr);
    assert!(
        !stderr_tracked
            .lines()
            .any(|line| line.starts_with("hint: ") || line.starts_with("Hint:")),
        "checkout -p foo (tracked) must emit zero hint lines, got:\n{stderr_tracked}"
    );
}

/// CSR2-11 (#721 / TC-0407 / `t/t2024-checkout-dwim.sh#5`): multi-remote DWIM
/// emits lowercase `^hint: ` advice by default (referencing `checkout --track`),
/// suppresses all hint lines when `advice.checkoutAmbiguousRemoteBranchName=false`
/// (via `-c` or persistent config), and keeps `--json` clean.
#[test]
fn dwim_ambiguous_remote_advice_config_tc0407() {
    let root = tempdir().expect("csr2-11 root tempdir");
    let o1_dir = root.path().join("repo_a");
    let o2_dir = root.path().join("repo_b");
    let r_dir = root.path().join("repo");
    for d in [&o1_dir, &o2_dir, &r_dir] {
        fs::create_dir_all(d).expect("mkdir");
    }

    for (dir, content) in [(&o1_dir, "a\n"), (&o2_dir, "b\n")] {
        csr_init_git_repo(dir);
        fs::write(dir.join("base.txt"), "base\n").expect("write base");
        assert!(
            csr_run_git_bytes(dir, &["add", "base.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(dir, &["commit", "-q", "-m", "base"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(dir, &["checkout", "-q", "-b", "foo"], None)
                .status
                .success()
        );
        fs::write(dir.join("foo.txt"), content).expect("write foo");
        assert!(
            csr_run_git_bytes(dir, &["add", "foo.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(dir, &["commit", "-q", "-m", "foo"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(dir, &["checkout", "-q", "main"], None)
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

    let before = csr_libra_snapshot(&r_dir);

    // AC1: default (unset) emits error + lowercase `^hint: ` advice mentioning `checkout --track`.
    let out_default = run_libra_command(&["checkout", "foo"], &r_dir);
    assert!(
        !out_default.status.success(),
        "AC1 default checkout foo must fail"
    );
    let stderr_default = String::from_utf8_lossy(&out_default.stderr);
    assert!(
        stderr_default.contains("'foo' matched multiple (2) remote tracking branches"),
        "AC1 missing count wording:\n{stderr_default}"
    );
    assert!(
        stderr_default
            .lines()
            .any(|line| line.starts_with("hint: ")),
        "AC1 must emit lowercase '^hint: ' line:\n{stderr_default}"
    );
    assert!(
        stderr_default
            .lines()
            .any(|line| line.starts_with("hint: ") && line.contains("checkout --track")),
        "AC1 hint must mention 'checkout --track':\n{stderr_default}"
    );
    assert_eq!(csr_libra_snapshot(&r_dir), before, "AC1 repo unchanged");

    // AC2a: `-c advice.checkoutAmbiguousRemoteBranchName=false` suppresses all hint lines.
    let out_cli_false = run_libra_command(
        &[
            "-c",
            "advice.checkoutAmbiguousRemoteBranchName=false",
            "checkout",
            "foo",
        ],
        &r_dir,
    );
    assert!(!out_cli_false.status.success(), "AC2a must still fail");
    let stderr_cli_false = String::from_utf8_lossy(&out_cli_false.stderr);
    assert!(
        stderr_cli_false.contains("'foo' matched multiple (2) remote tracking branches"),
        "AC2a must still emit ambiguity error:\n{stderr_cli_false}"
    );
    assert!(
        !stderr_cli_false
            .lines()
            .any(|line| line.starts_with("hint: ") || line.starts_with("Hint:")),
        "AC2a must emit zero hint lines:\n{stderr_cli_false}"
    );
    assert_eq!(csr_libra_snapshot(&r_dir), before, "AC2a repo unchanged");

    // AC3: `--json` stays valid JSON with no stray `hint:` text leaking into stdout/stderr.
    let out_json = run_libra_command(&["--json", "checkout", "foo"], &r_dir);
    assert!(!out_json.status.success(), "AC3 --json must fail");
    assert!(
        out_json.stdout.is_empty(),
        "AC3 --json stdout must stay empty on error"
    );
    let json_stderr = String::from_utf8_lossy(&out_json.stderr);
    let parsed: serde_json::Value = serde_json::from_str(json_stderr.trim())
        .unwrap_or_else(|e| panic!("AC3 stderr must be valid JSON, got:\n{json_stderr}\nerr={e}"));
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error_code"], "LBR-CONFLICT-002");

    // AC2b: persistent config `advice.checkoutAmbiguousRemoteBranchName=false` suppresses hints
    // in both human and JSON modes.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "advice.checkoutAmbiguousRemoteBranchName",
                "false",
            ],
            &r_dir,
        ),
        "set advice config false",
    );
    let out_cfg_false = run_libra_command(&["checkout", "foo"], &r_dir);
    assert!(!out_cfg_false.status.success(), "AC2b must still fail");
    let stderr_cfg_false = String::from_utf8_lossy(&out_cfg_false.stderr);
    assert!(
        stderr_cfg_false.contains("'foo' matched multiple (2) remote tracking branches"),
        "AC2b must emit error:\n{stderr_cfg_false}"
    );
    assert!(
        !stderr_cfg_false
            .lines()
            .any(|line| line.starts_with("hint: ") || line.starts_with("Hint:")),
        "AC2b must emit zero hint lines:\n{stderr_cfg_false}"
    );
    let out_json_false = run_libra_command(&["--json", "checkout", "foo"], &r_dir);
    let json_false_stderr = String::from_utf8_lossy(&out_json_false.stderr);
    let parsed_false: serde_json::Value = serde_json::from_str(json_false_stderr.trim())
        .unwrap_or_else(|e| panic!("AC3 false JSON parse failed:\n{json_false_stderr}\nerr={e}"));
    assert!(
        parsed_false.get("hints").is_none()
            || parsed_false["hints"]
                .as_array()
                .is_some_and(|arr| arr.is_empty()),
        "JSON hints must be omitted when advice=false, got: {parsed_false}"
    );

    // Invalid boolean config value fails closed with exit 128.
    let out_bad = run_libra_command(
        &[
            "-c",
            "advice.checkoutAmbiguousRemoteBranchName=bogus",
            "checkout",
            "foo",
        ],
        &r_dir,
    );
    assert_eq!(out_bad.status.code(), Some(128));
}

/// CFP-05 (#719 / TC-0389 / `t/t2015-checkout-unborn.sh#4`): from an unborn
/// HEAD, `checkout -b/-B <new> <start-point>` succeeds when staged entries
/// match `<start-point>` identically, and fails closed (`LBR-CONFLICT-002`)
/// when staged entries differ or an untracked file collides.
#[test]
fn checkout_unborn_create_branch_matching_index_tc0389() {
    let root = tempdir().expect("cfp-05 root tempdir");
    let parent = root.path().join("parent");
    fs::create_dir_all(&parent).expect("mkdir parent");
    init_repo_via_cli(&parent);
    configure_identity_via_cli(&parent);
    fs::write(parent.join("file"), "content\n").expect("write file");
    assert_cli_success(
        &run_libra_command(&["add", "file"], &parent),
        "parent add file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &parent),
        "parent commit",
    );
    let parent_oid = csr_libra_rev_parse(&parent, "HEAD");

    let make_unborn_child = |name: &str| {
        let dir = root.path().join(name);
        fs::create_dir_all(&dir).expect("mkdir child");
        init_repo_via_cli(&dir);
        configure_identity_via_cli(&dir);
        assert_cli_success(
            &run_libra_command(&["fetch", &parent.to_string_lossy(), "main:origin"], &dir),
            "fetch parent main:origin",
        );
        dir
    };

    // AC1 & AC3: `checkout -b new origin` with identical staged file succeeds.
    {
        let child = make_unborn_child("child_b");
        fs::write(child.join("file"), "content\n").expect("write matching file");
        assert_cli_success(
            &run_libra_command(&["add", "file"], &child),
            "stage matching file",
        );

        let out = run_libra_command(&["checkout", "-b", "new", "origin"], &child);
        assert_cli_success(&out, "AC1 checkout -b new origin");
        assert_eq!(
            csr_libra_head_sym(&child).as_deref(),
            Some("refs/heads/new")
        );
        assert_eq!(csr_libra_rev_parse(&child, "HEAD"), parent_oid);
        assert_eq!(
            fs::read_to_string(child.join("file")).expect("read file"),
            "content\n"
        );
        let status = run_libra_command(&["status", "--porcelain"], &child);
        assert_cli_success(&status, "status clean after checkout -b");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "status must be clean, got: {}",
            String::from_utf8_lossy(&status.stdout)
        );
    }

    // AC1 (-B variant): `checkout -B new origin` with identical staged file succeeds.
    {
        let child = make_unborn_child("child_big_b");
        fs::write(child.join("file"), "content\n").expect("write matching file");
        assert_cli_success(
            &run_libra_command(&["add", "file"], &child),
            "stage matching file",
        );

        let out = run_libra_command(&["checkout", "-B", "new", "origin"], &child);
        assert_cli_success(&out, "AC1 checkout -B new origin");
        assert_eq!(
            csr_libra_head_sym(&child).as_deref(),
            Some("refs/heads/new")
        );
        assert_eq!(csr_libra_rev_parse(&child, "HEAD"), parent_oid);
    }

    // AC2a: differing staged file fails closed with LBR-CONFLICT-002 and leaves HEAD unborn.
    {
        let child = make_unborn_child("child_diff");
        fs::write(child.join("file"), "different\n").expect("write differing file");
        assert_cli_success(
            &run_libra_command(&["add", "file"], &child),
            "stage differing file",
        );

        let out = run_libra_command(&["checkout", "-b", "new", "origin"], &child);
        assert!(
            !out.status.success(),
            "AC2a differing staged entry must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC2a expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/new"], &child)
                .status
                .success(),
            "AC2a must not create branch new"
        );
        assert_eq!(
            fs::read_to_string(child.join("file")).expect("read file"),
            "different\n"
        );
        assert!(
            !run_libra_command(&["rev-parse", "--verify", "HEAD"], &child)
                .status
                .success(),
            "AC2a HEAD must remain unborn"
        );
    }

    // AC2b: untracked file colliding with start-point fails closed with LBR-CONFLICT-002.
    {
        let child = make_unborn_child("child_untracked");
        fs::write(child.join("file"), "content\n").expect("write untracked file");

        let out = run_libra_command(&["checkout", "-b", "new", "origin"], &child);
        assert!(!out.status.success(), "AC2b untracked overwrite must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CONFLICT-002"),
            "AC2b expected LBR-CONFLICT-002, got:\n{stderr}"
        );
        assert!(
            !run_libra_command(&["show-ref", "--verify", "refs/heads/new"], &child)
                .status
                .success(),
            "AC2b must not create branch new"
        );
        assert_eq!(
            fs::read_to_string(child.join("file")).expect("read untracked file"),
            "content\n"
        );
    }
}

/// CSR2-12 (#723 / AC1, AC3): same-commit `checkout -B`, `checkout --detach`,
/// and `checkout -b` preserve staged additions, staged modifications, staged
/// deletions (including `rm --cached`), unstaged edits, and staged D/F
/// replacements, while still rejecting unmerged index stages 1..=3.
#[test]
fn checkout_same_commit_preserves_staged_and_unstaged() {
    let repo = tempdir().expect("csr2-12 same-commit tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::create_dir_all(p.join("dir")).expect("mkdir dir");
    fs::write(p.join("a.txt"), "a0\n").expect("write a");
    fs::write(p.join("b.txt"), "b0\n").expect("write b");
    fs::write(p.join("c.txt"), "c0\n").expect("write c");
    fs::write(p.join("dir/f.txt"), "f0\n").expect("write dir/f");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add initial");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c0", "--no-verify"], p),
        "commit c0",
    );
    let c0 = csr_libra_rev_parse(p, "HEAD");

    // Stage add, modify, delete, cached-delete, plus an unstaged modification.
    fs::write(p.join("added.txt"), "new\n").expect("write added");
    assert_cli_success(&run_libra_command(&["add", "added.txt"], p), "stage added");
    fs::write(p.join("a.txt"), "a1\n").expect("modify a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage a");
    assert_cli_success(&run_libra_command(&["rm", "b.txt"], p), "rm b");
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "c.txt"], p),
        "rm --cached c",
    );
    fs::write(p.join("dir/f.txt"), "f-unstaged\n").expect("dirty dir/f");

    // 1. Same-commit `checkout -B testing main`
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "testing", "main"], p),
        "same-commit checkout -B testing main",
    );
    assert_eq!(csr_libra_head_sym(p).as_deref(), Some("refs/heads/testing"));
    assert_eq!(csr_libra_rev_parse(p, "HEAD"), c0);

    // 2. Same-commit `checkout --detach HEAD`
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "HEAD"], p),
        "same-commit checkout --detach HEAD",
    );
    assert_eq!(csr_libra_head_sym(p), None);
    assert_eq!(csr_libra_rev_parse(p, "HEAD"), c0);

    // 3. Same-commit `checkout -b fresh HEAD`
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "fresh", "HEAD"], p),
        "same-commit checkout -b fresh HEAD",
    );
    assert_eq!(csr_libra_head_sym(p).as_deref(), Some("refs/heads/fresh"));

    // All staged and unstaged edits must survive intact.
    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status after same-commit transitions");
    let st = String::from_utf8_lossy(&status.stdout);
    assert!(st.contains("M  a.txt"), "staged mod a.txt lost:\n{st}");
    assert!(
        st.contains("A  added.txt"),
        "staged add added.txt lost:\n{st}"
    );
    assert!(st.contains("D  b.txt"), "staged del b.txt lost:\n{st}");
    assert!(st.contains("?? c.txt"), "cached del c.txt lost:\n{st}");
    assert!(
        st.contains(" M dir/f.txt"),
        "unstaged dir/f.txt lost:\n{st}"
    );
    let cached_diff = run_libra_command(&["diff", "--cached", "--name-status"], p);
    assert_cli_success(&cached_diff, "diff --cached --name-status");
    let cached_str = String::from_utf8_lossy(&cached_diff.stdout);
    assert!(
        cached_str.contains("D\tc.txt"),
        "cached del c.txt must remain staged deleted in index:\n{cached_str}"
    );
    assert_eq!(fs::read_to_string(p.join("c.txt")).expect("read c"), "c0\n");

    // 4. Staged D/F replacement on same-commit `checkout -B`
    assert_cli_success(&run_libra_command(&["reset", "--hard", &c0], p), "reset c0");
    assert_cli_success(&run_libra_command(&["rm", "-r", "dir"], p), "rm -r dir");
    fs::write(p.join("dir"), "now-a-file\n").expect("write file dir");
    assert_cli_success(&run_libra_command(&["add", "dir"], p), "stage file dir");
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "df-test", &c0], p),
        "same-commit checkout -B with staged D/F",
    );
    assert_eq!(
        fs::read_to_string(p.join("dir")).expect("read dir file"),
        "now-a-file\n"
    );

    // 5. Unmerged stages 1..=3 are STILL rejected even on same-commit `checkout --detach`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c0], p),
        "reset for unmerged",
    );
    let blob_id = String::from_utf8_lossy(
        &run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, "conflict\n").stdout,
    )
    .trim()
    .to_string();
    let idx_spec = format!(
        "100644 {blob_id} 1\ta.txt\n100644 {blob_id} 2\ta.txt\n100644 {blob_id} 3\ta.txt\n"
    );
    assert_cli_success(
        &run_libra_command_with_stdin(&["update-index", "--index-info"], p, &idx_spec),
        "inject unmerged stages",
    );
    let unmerged_out = run_libra_command(&["checkout", "--detach", &c0], p);
    assert!(
        !unmerged_out.status.success(),
        "unmerged stages must still block same-commit checkout --detach"
    );
}

/// CSR2-12 (#723 / AC2): `t/t6433-merge-toplevel.sh#13-#15` (`TC-2023`/`2024`/`2026`)
/// and `t/t3420-rebase-autostash.sh#51` (`TC-2506`): unrelated unstaged edits on
/// files identical between HEAD and target are preserved by `checkout -B`/`-b`,
/// while conflicting unstaged edits are refused.
#[test]
fn checkout_b_preserves_unrelated_unstaged_t6433_t3420() {
    let repo = tempdir().expect("csr2-12 t6433/t3420 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("file0"), "base0\n").expect("write file0");
    fs::write(p.join("other.txt"), "other0\n").expect("write other0");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Branch `two` changes only `other.txt`, leaving `file0` identical.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "two"], p),
        "checkout -b two",
    );
    fs::write(p.join("other.txt"), "other-two\n").expect("write other-two");
    assert_cli_success(
        &run_libra_command(&["add", "other.txt"], p),
        "add other-two",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], p),
        "commit two",
    );
    let two_oid = csr_libra_rev_parse(p, "HEAD");

    // Switch back to `main` and advance with an unrelated file.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    fs::write(p.join("main_only.txt"), "m\n").expect("write main_only");
    assert_cli_success(
        &run_libra_command(&["add", "main_only.txt"], p),
        "add main_only",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main1", "--no-verify"], p),
        "commit main1",
    );

    // Unstaged edit to `file0` (identical in main & two).
    fs::write(p.join("file0"), "local-edit\n").expect("dirty file0");

    // t3420#51 (`TC-2506`): `checkout -b not-the-feature-branch two` preserves `file0`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "not-the-feature-branch", "two"], p),
        "checkout -b preserves unrelated unstaged file0",
    );
    assert_eq!(csr_libra_rev_parse(p, "HEAD"), two_oid);
    assert_eq!(
        fs::read_to_string(p.join("file0")).expect("read file0"),
        "local-edit\n"
    );
    let st1 =
        String::from_utf8_lossy(&run_libra_command(&["status", "--short"], p).stdout).into_owned();
    assert!(st1.contains(" M file0"), "expected ' M file0', got:\n{st1}");

    // t6433#13-#15 (`TC-2023`/`2024`/`2026`): `checkout -B main two` preserves `file0`.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "switch back to main preserving file0",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "main", "two"], p),
        "checkout -B main two preserves unrelated unstaged file0",
    );
    assert_eq!(csr_libra_rev_parse(p, "refs/heads/main"), two_oid);
    assert_eq!(
        fs::read_to_string(p.join("file0")).expect("read file0"),
        "local-edit\n"
    );

    // Genuinely conflicting unstaged edit (`other.txt` differs between commits) is STILL refused.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "three"], p),
        "checkout -b three",
    );
    fs::write(p.join("other.txt"), "other-three\n").expect("write other-three");
    assert_cli_success(
        &run_libra_command(&["add", "other.txt"], p),
        "add other-three",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "three", "--no-verify"], p),
        "commit three",
    );
    fs::write(p.join("other.txt"), "conflicting-local\n").expect("dirty other.txt");
    let bad = run_libra_command(&["checkout", "-B", "main", "two"], p);
    assert!(
        !bad.status.success(),
        "conflicting unstaged edit must be refused"
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("Error-Code: LBR-CONFLICT-002"),
        "expected LBR-CONFLICT-002, got:\n{}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

/// CSR2-10 (#720 / AC2): `TC-0403` (`checkout -B <branch> <rev>...`),
/// `TC-2284`/`2416` (`checkout -b <branch> <rev>^`), and `TC-2318..2320`
/// (`checkout -b/-B <branch> <tag>` after deleting branch `<branch>` while tag
/// `<branch>` remains), verified against Git 2.56.0.
#[test]
fn checkout_b_threedot_caret_and_tag_startpoints_tc0403_tc2284_tc2318() {
    let root = tempdir().expect("csr2-10 checkout startpoints tempdir");
    let lp = root.path().join("libra");
    let gp = root.path().join("git");
    fs::create_dir_all(&lp).expect("mkdir lp");
    fs::create_dir_all(&gp).expect("mkdir gp");

    init_repo_via_cli(&lp);
    configure_identity_via_cli(&lp);
    csr_init_git_repo(&gp);

    // Build identical Y-history + tag in both Libra and Git.
    let commit_both = |file: &str, content: &str, msg: &str| {
        fs::write(lp.join(file), content).expect("write l");
        assert_cli_success(&run_libra_command(&["add", file], &lp), "l add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], &lp),
            "l commit",
        );
        fs::write(gp.join(file), content).expect("write g");
        assert!(
            csr_run_git_bytes(&gp, &["add", file], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&gp, &["commit", "-q", "-m", msg], None)
                .status
                .success()
        );
    };

    commit_both("a.txt", "c0\n", "C0");
    let l_c0 = csr_libra_rev_parse(&lp, "HEAD");
    let g_c0 = csr_git_rev_parse(&gp, "HEAD");

    commit_both("a.txt", "c1\n", "C1");
    let l_c1 = csr_libra_rev_parse(&lp, "HEAD");
    let g_c1 = csr_git_rev_parse(&gp, "HEAD");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], &lp),
        "l branch topic",
    );
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-q", "-b", "topic"], None)
            .status
            .success()
    );
    commit_both("t.txt", "t1\n", "T1");
    let l_t1 = csr_libra_rev_parse(&lp, "HEAD");
    let g_t1 = csr_git_rev_parse(&gp, "HEAD");

    assert_cli_success(&run_libra_command(&["checkout", "main"], &lp), "l main");
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-q", "main"], None)
            .status
            .success()
    );
    commit_both("m.txt", "m1\n", "M1");

    // 1. TC-0403 (`t2018#13`): `checkout -B reset-base topic...` lands on merge-base C1.
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "reset-base", "topic..."], &lp),
        "l checkout -B reset-base topic...",
    );
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-B", "reset-base", "topic..."], None)
            .status
            .success(),
        "g checkout -B reset-base topic..."
    );
    assert_eq!(csr_libra_rev_parse(&lp, "HEAD"), l_c1);
    assert_eq!(csr_git_rev_parse(&gp, "HEAD"), g_c1);
    assert_eq!(csr_worktree_snapshot(&lp), csr_worktree_snapshot(&gp));

    // 2. TC-2284/2416 (`t3400#6/#14`): `checkout -b parent-branch main^` lands on C1;
    //    `checkout -b grand-branch main~2` / `C1^` lands on C0.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "parent-branch", "main^"], &lp),
        "l checkout -b parent-branch main^",
    );
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-b", "parent-branch", "main^"], None)
            .status
            .success()
    );
    assert_eq!(csr_libra_rev_parse(&lp, "HEAD"), l_c1);
    assert_eq!(csr_git_rev_parse(&gp, "HEAD"), g_c1);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "root-branch", "parent-branch^"], &lp),
        "l checkout -b root-branch parent-branch^",
    );
    assert!(
        csr_run_git_bytes(
            &gp,
            &["checkout", "-b", "root-branch", "parent-branch^"],
            None
        )
        .status
        .success()
    );
    assert_eq!(csr_libra_rev_parse(&lp, "HEAD"), l_c0);
    assert_eq!(csr_git_rev_parse(&gp, "HEAD"), g_c0);

    // 3. TC-2318..2320 (`t3400#22/#23/#24`): create tag `topic`, delete branch `topic`,
    //    then `checkout -b topic topic` and `checkout -B topic topic` resolve the tag.
    assert_cli_success(
        &run_libra_command(&["tag", "topic", "topic"], &lp),
        "l tag topic",
    );
    assert!(
        csr_run_git_bytes(&gp, &["tag", "topic", "topic"], None)
            .status
            .success()
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "topic"], &lp),
        "l branch -D topic",
    );
    assert!(
        csr_run_git_bytes(&gp, &["branch", "-D", "topic"], None)
            .status
            .success()
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic", "topic"], &lp),
        "l checkout -b topic topic (from tag)",
    );
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-b", "topic", "topic"], None)
            .status
            .success()
    );
    assert_eq!(csr_libra_rev_parse(&lp, "HEAD"), l_t1);
    assert_eq!(csr_git_rev_parse(&gp, "HEAD"), g_t1);

    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "topic", "refs/tags/topic"], &lp),
        "l checkout -B topic refs/tags/topic",
    );
    assert!(
        csr_run_git_bytes(&gp, &["checkout", "-B", "topic", "refs/tags/topic"], None)
            .status
            .success()
    );
    assert_eq!(csr_libra_rev_parse(&lp, "HEAD"), l_t1);
    assert_eq!(csr_git_rev_parse(&gp, "HEAD"), g_t1);
}

#[test]
fn rbt04_checkout_without_refs_heads_prefix_tc0347() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "branch1"], root),
        "checkout -b branch1",
    );
    std::fs::write(root.join("b1.txt"), "branch1\n").expect("write b1");
    assert_cli_success(&run_libra_command(&["add", "b1.txt"], root), "add b1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "branch1 commit", "--no-verify"], root),
        "commit b1",
    );
    let b1_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/remotes/origin/branch1", &b1_oid],
            root,
        ),
        "seed origin/branch1",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/custom_branch", &b1_oid], root),
        "seed refs/custom_branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // 1. t2018#2: `refs/heads/a-branch -> refs/remotes/origin/branch1`, repeated `checkout -f a-branch`.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/a-branch",
                "refs/remotes/origin/branch1",
            ],
            root,
        ),
        "symbolic-ref a-branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "a-branch"], root),
        "1st checkout -f a-branch",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "a-branch"], root),
        "2nd checkout -f a-branch",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );

    // 2. Multi-hop symbolic branch chain: `refs/heads/chained -> refs/heads/a-branch -> refs/remotes/origin/branch1`.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "back to main",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/chained", "refs/heads/a-branch"],
            root,
        ),
        "symbolic-ref chained",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "chained"], root),
        "checkout -f chained",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );

    // 3. Direct ref without `refs/heads/` prefix: `checkout custom_branch` and `checkout refs/custom_branch`.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "custom_branch"], root),
        "checkout custom_branch (refs/custom_branch)",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "return to main before refs/custom_branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "refs/custom_branch"], root),
        "checkout refs/custom_branch",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );

    // 4. Non-`refs/heads/*` HEAD (`symbolic-ref HEAD refs/custom_branch`), then `checkout main` and `checkout -b from-nonheads`.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/custom_branch"], root),
        "symbolic-ref HEAD refs/custom_branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "from-nonheads"], root),
        "checkout -b from-nonheads from non-heads HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        b1_oid
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/custom_branch"], root),
        "re-point HEAD to refs/custom_branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main from non-heads HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        main_oid
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout).trim(),
        "refs/heads/main"
    );

    // 5. Unborn non-`refs/heads/*` HEAD (`symbolic-ref HEAD refs/missing`), then `checkout -f main`.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/missing"], root),
        "symbolic-ref HEAD refs/missing",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "main"], root),
        "checkout -f main from unborn non-heads HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout).trim(),
        "refs/heads/main"
    );
}

#[test]
fn rbt08_checkout_b_and_big_b_expand_prior_tc0391() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Switch main -> branch1 -> branch2 so @{-1} == branch1.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "branch1"], root),
        "checkout -b branch1",
    );
    std::fs::write(root.join("f1.txt"), "1\n").expect("write f1");
    assert_cli_success(&run_libra_command(&["add", "f1.txt"], root), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "branch2"], root),
        "checkout -b branch2",
    );
    std::fs::write(root.join("f2.txt"), "2\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], root), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    let c2_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // 1. TC-0391 (t2018#11): `checkout -b @{-1}` expands `@{-1}` to `branch1`
    // and fails with exit 128 + `a branch named 'branch1' already exists`.
    let dup = run_libra_command(&["checkout", "-b", "@{-1}"], root);
    assert_eq!(
        dup.status.code(),
        Some(128),
        "expected exit 128, stderr={}",
        String::from_utf8_lossy(&dup.stderr)
    );
    let dup_stderr = String::from_utf8_lossy(&dup.stderr);
    assert!(
        dup_stderr.contains("a branch named 'branch1' already exists"),
        "expected already-exists for branch1, got: {dup_stderr}"
    );

    // 2. `checkout -B @{-1}` resets `branch1` to HEAD (c2) and switches to it.
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "@{-1}"], root),
        "checkout -B @{-1}",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout
        )
        .trim(),
        "branch1"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "branch1"], root).stdout).trim(),
        c2_oid
    );

    // 3. Delete prior branch `branch2` (now @{-1}) and recreate via `checkout -b @{-1}`.
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "branch2"], root),
        "delete branch2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "@{-1}"], root),
        "checkout -b @{-1} recreates deleted branch2",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout
        )
        .trim(),
        "branch2"
    );

    // 4. Unresolvable `@{-99}` fails with invalid branch name diagnostic.
    let bad = run_libra_command(&["checkout", "-b", "@{-99}"], root);
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("'@{-99}' is not a valid branch name"),
        "stderr={}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

/// CSR2-13 (#724 / TC-0411 / TC-0416 / TC-0417): custom `remote.<name>.fetch`
/// DWIM refspecs resolve `baz` (`refs/remotes/other_b/*`), `spam`
/// (`refs/remotes/extra_dir/repo_c/extra_dir/*`), and `eggs` (`refs/repo_d/*`)
/// and record `branch.<name>.remote` + `branch.<name>.merge = refs/heads/<name>`.
#[test]
fn checkout_dwim_custom_refspec_tc0411_tc0416_tc0417() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    for (remote, refspec, tracking_ref) in [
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
            "set custom fetch refspec",
        );
        assert_cli_success(
            &run_libra_command(&["update-ref", tracking_ref, &oid], root),
            "seed custom tracking ref",
        );
    }

    for (branch_name, expected_remote) in
        [("baz", "repo_b"), ("spam", "repo_c"), ("eggs", "repo_d")]
    {
        assert_cli_success(
            &run_libra_command(&["checkout", branch_name], root),
            &format!("checkout {branch_name}"),
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout
            )
            .trim(),
            branch_name
        );
        assert_eq!(
            csr_libra_config_get(root, &format!("branch.{branch_name}.remote")).as_deref(),
            Some(expected_remote),
            "branch.{branch_name}.remote mismatch"
        );
        assert_eq!(
            csr_libra_config_get(root, &format!("branch.{branch_name}.merge")).as_deref(),
            Some(format!("refs/heads/{branch_name}").as_str()),
            "branch.{branch_name}.merge mismatch"
        );
    }
}

/// CSR2-13 (#724 / TC-0420): when a same-named file `spam` exists alongside a
/// custom-refspec tracking branch `spam`, `checkout spam` (without `--`) fails
/// with exit 128 disambiguation error, whereas `checkout spam --` (via the
/// explicit double-dash sentinel) creates the tracking branch `spam`.
#[test]
fn checkout_branch_double_dash_tc0420() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "repo_c", "/nonexistent"], root),
        "remote add repo_c",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.repo_c.fetch",
                "+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*",
            ],
            root,
        ),
        "set repo_c fetch refspec",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-ref",
                "refs/remotes/extra_dir/repo_c/extra_dir/spam",
                &oid,
            ],
            root,
        ),
        "seed custom spam tracking ref",
    );

    // Create untracked local file `spam` colliding with tracking branch `spam`.
    fs::write(root.join("spam"), "local-file-content\n").expect("write spam file");

    let ambig = run_libra_command(&["checkout", "spam"], root);
    assert_eq!(
        ambig.status.code(),
        Some(128),
        "checkout spam without -- must fail with exit 128, stderr={}",
        String::from_utf8_lossy(&ambig.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ambig.stderr)
            .contains("'spam' could be both a local file and a tracking branch"),
        "expected ambiguity diagnostic, got:\n{}",
        String::from_utf8_lossy(&ambig.stderr)
    );

    // Explicit `--` disambiguates `spam` as a branch via `src/cli.rs`'s
    // `rewrite_checkout_pathspec_separator_args` hook.
    assert_cli_success(
        &run_libra_command(&["checkout", "spam", "--"], root),
        "checkout spam --",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "--short", "HEAD"], root).stdout
        )
        .trim(),
        "spam"
    );
    assert_eq!(
        csr_libra_config_get(root, "branch.spam.remote").as_deref(),
        Some("repo_c")
    );
    assert_eq!(
        csr_libra_config_get(root, "branch.spam.merge").as_deref(),
        Some("refs/heads/spam")
    );
    assert_eq!(
        fs::read_to_string(root.join("spam")).expect("read local spam file"),
        "local-file-content\n",
        "untracked local file must remain intact"
    );
}

/// CFP-04 AC1 (`TC-0334` / `t/t2027-checkout-track.sh#5`):
/// When two remotes both advertise `trunk`, `libra checkout trunk` must fail
/// with Git's ambiguous remote-tracking branch diagnostic and emit
/// `hint: .*checkout --track` (not `switch --track`).
#[test]
fn cfp04_checkout_ambiguous_remote_branch_hint_uses_checkout() {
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
        &run_libra_command(&["config", "user.name", "Checkout Test"], &seed),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "checkout@example.com"], &seed),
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

    let out = run_libra_command(&["checkout", "trunk"], &work);
    assert!(!out.status.success(), "ambiguous checkout trunk must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("matched multiple") && stderr.contains("checkout --track"),
        "expected ambiguous checkout --track hint, got:\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("hint:") && line.contains("checkout --track")),
        "expected 'hint: .*checkout --track' line, got:\n{stderr}"
    );
    assert!(
        !stderr.contains("switch --track"),
        "checkout must not suggest 'switch --track':\n{stderr}"
    );
}

/// CSR2-03 AC2 (`TC-0321` / `t/t2011-checkout-invalid-head.sh#7`):
/// `checkout --detach main` from an unborn D/F-colliding HEAD
/// (`symbolic-ref HEAD refs/heads/outer` while `refs/heads/outer/inner` exists)
/// with staged `world` (and empty/non-conflicting index) exits 0, detaches at
/// `main`, restores `main`'s tree, and keeps `world` staged.
#[test]
fn checkout_unborn_df_head_detach_preserves_staged_world_tc0321() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "from-main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main commit", "--no-verify"], p),
        "commit main",
    );
    let main_oid = csr_libra_rev_parse(p, "main");

    // Create `outer/inner` branch and point HEAD to unborn D/F name `refs/heads/outer`.
    assert_cli_success(
        &run_libra_command(&["branch", "outer/inner", "main"], p),
        "branch outer/inner",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/outer"], p),
        "symbolic-ref HEAD refs/heads/outer",
    );
    // Clear tracked file from index/worktree and stage unrelated `world`.
    assert_cli_success(
        &run_libra_command(&["rm", "-f", "tracked.txt"], p),
        "rm tracked.txt",
    );
    fs::write(p.join("world"), "hello world\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "world"], p), "add world");

    let detach = run_libra_command(&["checkout", "--detach", "main"], p);
    assert_cli_success(&detach, "checkout --detach main from D/F unborn HEAD");

    assert_eq!(csr_libra_rev_parse(p, "HEAD"), main_oid);
    assert_eq!(
        fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "from-main\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("world")).unwrap(),
        "hello world\n"
    );
    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status --porcelain");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_text.contains("A  world"),
        "expected world to remain staged, got:\n{status_text}"
    );
}

/// CSR2-03 AC3 (`TC-0389` / `t/t2015-checkout-unborn.sh#4`):
/// `checkout -b new origin` from unborn HEAD preserves non-conflicting
/// staged-only entries in addition to absorbing index entries matching `origin`.
#[test]
fn checkout_unborn_create_branch_preserves_extra_staged_tc0389() {
    let root = tempdir().expect("root tempdir");
    let parent = root.path().join("parent");
    let child = root.path().join("child");
    fs::create_dir_all(&parent).unwrap();
    fs::create_dir_all(&child).unwrap();
    init_repo_via_cli(&parent);
    configure_identity_via_cli(&parent);
    fs::write(parent.join("file"), "content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file"], &parent), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &parent),
        "commit initial",
    );
    let parent_oid = csr_libra_rev_parse(&parent, "HEAD");

    init_repo_via_cli(&child);
    configure_identity_via_cli(&child);
    assert_cli_success(
        &run_libra_command(&["fetch", &parent.to_string_lossy(), "main:origin"], &child),
        "fetch main:origin",
    );
    fs::write(child.join("file"), "content\n").unwrap();
    fs::write(child.join("staged_extra"), "keep-me\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file", "staged_extra"], &child),
        "stage matching file and extra file",
    );

    let out = run_libra_command(&["checkout", "-b", "new", "origin"], &child);
    assert_cli_success(&out, "checkout -b new origin preserving staged_extra");
    assert_eq!(
        csr_libra_head_sym(&child).as_deref(),
        Some("refs/heads/new")
    );
    assert_eq!(csr_libra_rev_parse(&child, "HEAD"), parent_oid);
    let status = run_libra_command(&["status", "--porcelain"], &child);
    assert_cli_success(&status, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("A  staged_extra"),
        "expected staged_extra preserved, got:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// CSR2-03 AC5 (`TC-1787` / `t/t4211-line-log.sh#88` + unborn `branch` listing
/// + `#676` orphan-checkout cascade checks).
#[test]
fn checkout_unborn_branch_listing_and_line_log_tc1787() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Unborn orphan branch: `libra branch` only lists committed refs/heads/*,
    // while `libra branch --show-current` reports the unborn branch name.
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "parent-oids"], p),
        "checkout --orphan parent-oids",
    );
    let branch_list = run_libra_command(&["branch"], p);
    assert_cli_success(&branch_list, "branch on unborn orphan");
    let list_out = String::from_utf8_lossy(&branch_list.stdout);
    assert!(
        list_out.contains("main") && !list_out.contains("parent-oids"),
        "unborn branch must not be listed by `libra branch`, got:\n{list_out}"
    );
    let show_cur = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&show_cur, "branch --show-current on unborn orphan");
    assert_eq!(
        String::from_utf8_lossy(&show_cur.stdout).trim(),
        "parent-oids"
    );

    // Unborn reset --hard + commits on orphan branch + `log -L ... --format=` (`t4211#88`).
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], p),
        "unborn reset --hard",
    );
    // Unborn `reset --hard` clears the index while keeping worktree files untouched (ADR-I670-01);
    // remove `tracked.txt` from the orphan worktree so switching back to `main` later stays clean.
    let _ = fs::remove_file(p.join("tracked.txt"));
    fs::write(p.join("file.c"), "line1\nline2\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.c"], p), "add file.c");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root-c1", "--no-verify"], p),
        "commit root-c1",
    );
    fs::write(p.join("file.c"), "line1\nline2-mod\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.c"], p), "add file.c v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "child-c2", "--no-verify"], p),
        "commit child-c2",
    );

    let log_out = run_libra_command(
        &[
            "log",
            "-L",
            "2,2:file.c",
            "-s",
            "--format=%s",
            "parent-oids",
        ],
        p,
    );
    assert_cli_success(&log_out, "log -L 2,2:file.c --format=%s");
    let log_stdout = String::from_utf8_lossy(&log_out.stdout);
    assert!(
        log_stdout.contains("child-c2") && log_stdout.contains("root-c1"),
        "expected line-log commits, got:\n{log_stdout}"
    );

    // Cascade verification: switch back to `main`, copy branch, delete symref,
    // and switch to another orphan and back (`#676` comment TCs).
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--copy", "parent-oids", "parent-copy"], p),
        "branch --copy",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "parent-copy"], p),
        "branch -D parent-copy",
    );
}

/// Helper to count Git-compatible `checkout--worker` child_start events in a
/// `GIT_TRACE2_EVENT` JSONL log (`CSR2-07` / `CSR2-08`).
fn count_checkout_worker_starts(trace_path: &std::path::Path) -> usize {
    let content = fs::read_to_string(trace_path).expect("read GIT_TRACE2_EVENT file");
    let mut starts = 0usize;
    let mut started_ids = std::collections::HashSet::new();
    let mut exited_ids = std::collections::HashSet::new();
    for line in content.lines() {
        let val: serde_json::Value =
            serde_json::from_str(line).expect("each trace2 event line must be valid JSON");
        if val["event"] == "child_start"
            && val["argv"] == serde_json::json!(["git", "checkout--worker"])
        {
            starts += 1;
            if let Some(id) = val["child_id"].as_u64() {
                started_ids.insert(id);
            }
        } else if val["event"] == "child_exit"
            && let Some(id) = val["child_id"].as_u64()
            && started_ids.contains(&id)
        {
            assert_eq!(val["code"], 0, "checkout--worker must exit 0: {line}");
            exited_ids.insert(id);
        }
    }
    assert_eq!(
        started_ids, exited_ids,
        "every checkout--worker child_start must have a matching child_exit"
    );
    starts
}

/// CSR2-06 (`TC-0314` / `t/t0021-conversion.sh#38` / `#705`):
/// Long-running `filter.<driver>.process` delayed checkout restores deleted
/// tracked filtered files while preserving untracked files, omits
/// `Filtering content` under `--no-progress`, emits `Filtering content` under
/// `--quiet --progress`, and fails closed when a required filter crashes.
#[cfg(unix)]
#[test]
fn checkout_delayed_filter_progress_tc0314() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let script_dir = tempdir().expect("filter script tempdir");
        let delay_script = script_dir.path().join("delay-filter.py");
        fs::write(
            &delay_script,
            r#"#!/usr/bin/env python3
import sys

def read_pkt():
    hdr = sys.stdin.buffer.read(4)
    if not hdr or len(hdr) < 4:
        return None
    n = int(hdr, 16)
    if n == 0:
        return b""
    return sys.stdin.buffer.read(n - 4)

def write_pkt(data):
    sys.stdout.buffer.write(f"{len(data) + 4:04x}".encode() + data)

def flush():
    sys.stdout.buffer.write(b"0000")
    sys.stdout.buffer.flush()

def read_headers():
    h = {}
    while True:
        pkt = read_pkt()
        if pkt is None:
            return None
        if pkt == b"":
            return h
        line = pkt.decode().rstrip("\n")
        if "=" in line:
            k, v = line.split("=", 1)
            h[k] = v
        else:
            h[line] = ""

def read_body():
    out = bytearray()
    while True:
        pkt = read_pkt()
        if pkt is None or pkt == b"":
            break
        out.extend(pkt)
    return bytes(out)

read_headers()
write_pkt(b"git-filter-server\n")
write_pkt(b"version=2\n")
flush()
read_headers()
write_pkt(b"capability=clean\n")
write_pkt(b"capability=smudge\n")
write_pkt(b"capability=delay\n")
flush()

delayed = {}
while True:
    hdr = read_headers()
    if hdr is None:
        break
    cmd = hdr.get("command")
    if cmd == "smudge":
        body = read_body()
        path = hdr["pathname"]
        if hdr.get("can-delay") == "1" and path not in delayed:
            delayed[path] = b"SMUDGED:" + body
            write_pkt(b"status=delayed\n")
            flush()
        else:
            payload = delayed.pop(path, b"SMUDGED:" + body)
            write_pkt(b"status=success\n")
            flush()
            if payload:
                write_pkt(payload)
            flush()
            flush()
    elif cmd == "list_available_blobs":
        for p in sorted(delayed.keys()):
            write_pkt(f"pathname={p}\n".encode())
        flush()
        write_pkt(b"status=success\n")
        flush()
"#,
        )
        .expect("write delay script");
        let mut perms = fs::metadata(&delay_script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&delay_script, perms).unwrap();

        let repo = tempdir().expect("tc0314 repo tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "filter.delay.process",
                    &delay_script.to_string_lossy(),
                ],
                p,
            ),
            "config filter.delay.process",
        );
        assert_cli_success(
            &run_libra_command(&["config", "filter.delay.required", "true"], p),
            "config filter.delay.required",
        );
        fs::write(p.join(".gitattributes"), "*.r filter=delay\n").unwrap();
        fs::write(p.join("test-delay10.r"), "raw payload\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", ".gitattributes", "test-delay10.r"], p),
            "add filtered files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit init",
        );

        // Delete tracked filtered file with an untracked file present.
        fs::remove_file(p.join("test-delay10.r")).unwrap();
        fs::write(p.join("untracked"), "keep untracked\n").unwrap();

        // 1. `checkout --no-progress .`: restores filtered file, omits `Filtering content`.
        let no_prog = run_libra_command(&["checkout", "--no-progress", "."], p);
        assert_cli_success(&no_prog, "checkout --no-progress .");
        assert_eq!(
            fs::read_to_string(p.join("test-delay10.r")).unwrap(),
            "SMUDGED:raw payload\n"
        );
        assert_eq!(
            fs::read_to_string(p.join("untracked")).unwrap(),
            "keep untracked\n"
        );
        let no_prog_err = String::from_utf8_lossy(&no_prog.stderr);
        assert!(
            !no_prog_err.contains("Filtering content"),
            "--no-progress must suppress Filtering content, got:\n{no_prog_err}"
        );

        // 2. `checkout --quiet --progress .`: restores filtered file, emits `Filtering content`.
        fs::remove_file(p.join("test-delay10.r")).unwrap();
        let quiet_prog = run_libra_command(&["checkout", "--quiet", "--progress", "."], p);
        assert_cli_success(&quiet_prog, "checkout --quiet --progress .");
        assert_eq!(
            fs::read_to_string(p.join("test-delay10.r")).unwrap(),
            "SMUDGED:raw payload\n"
        );
        assert_eq!(
            fs::read_to_string(p.join("untracked")).unwrap(),
            "keep untracked\n"
        );
        let quiet_prog_err = String::from_utf8_lossy(&quiet_prog.stderr);
        assert!(
            quiet_prog_err.contains("Filtering content:"),
            "--quiet --progress must emit Filtering content, got:\n{quiet_prog_err}"
        );

        // 3. Malformed/crashing required filter fails closed without corrupting worktree.
        let crash_script = script_dir.path().join("crash-filter.sh");
        fs::write(&crash_script, "#!/bin/sh\nexit 1\n").unwrap();
        let mut cperms = fs::metadata(&crash_script).unwrap().permissions();
        cperms.set_mode(0o755);
        fs::set_permissions(&crash_script, cperms).unwrap();

        fs::remove_file(p.join("test-delay10.r")).unwrap();
        let fail_out = run_libra_command(
            &[
                "-c",
                &format!("filter.delay.process={}", crash_script.display()),
                "-c",
                "filter.delay.required=true",
                "checkout",
                "--no-progress",
                ".",
            ],
            p,
        );
        assert!(
            !fail_out.status.success(),
            "required crashing filter must fail closed"
        );
        assert!(
            !p.join("test-delay10.r").exists(),
            "failed required filter must not write corrupt output"
        );
        assert_eq!(
            fs::read_to_string(p.join("untracked")).unwrap(),
            "keep untracked\n"
        );
    }
}

/// CSR2-07 (`TC-0352` / `t/t2080-parallel-checkout-basics.sh#9` / `#714`):
/// With `checkout.workers=2` and `checkout.thresholdForParallelism=0`,
/// `checkout HEAD` (no-op when tracked dir `D` is replaced by file `D` and
/// `F.t` is modified) dispatches 0 workers, while `checkout --force HEAD`
/// removes blocking file `D`, restores `D/A.t`, `D/B.t`, and `F.t`, and
/// dispatches 2 parallel checkout workers recorded in `GIT_TRACE2_EVENT`.
#[test]
fn checkout_parallel_workers_tc0352() {
    let repo = tempdir().expect("tc0352 repo tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("D")).unwrap();
    fs::write(p.join("D/A.t"), "A\n").unwrap();
    fs::write(p.join("D/B.t"), "B\n").unwrap();
    fs::write(p.join("F.t"), "F\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add D and F.t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // Replace tracked dir `D/` with regular file `D` and modify `F.t`.
    fs::remove_dir_all(p.join("D")).unwrap();
    fs::write(p.join("D"), "blocking file\n").unwrap();
    fs::write(p.join("F.t"), "modified\n").unwrap();

    let trace_dir = tempdir().expect("trace2 tempdir");
    let trace_noop = trace_dir.path().join("noop.jsonl");
    let noop_out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_TRACE2_EVENT", &trace_noop)
        .args([
            "-c",
            "checkout.workers=2",
            "-c",
            "checkout.thresholdForParallelism=0",
            "checkout",
            "HEAD",
        ])
        .output()
        .expect("run checkout HEAD");
    assert_cli_success(&noop_out, "checkout HEAD noop");
    assert_eq!(
        count_checkout_worker_starts(&trace_noop),
        0,
        "no-op checkout HEAD must dispatch 0 parallel workers"
    );
    assert!(
        p.join("D").is_file(),
        "blocking file D stays untouched on noop"
    );

    let trace_force = trace_dir.path().join("force.jsonl");
    let force_out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_TRACE2_EVENT", &trace_force)
        .args([
            "-c",
            "checkout.workers=2",
            "-c",
            "checkout.thresholdForParallelism=0",
            "checkout",
            "--force",
            "HEAD",
        ])
        .output()
        .expect("run checkout --force HEAD");
    assert_cli_success(&force_out, "checkout --force HEAD");
    assert_eq!(
        count_checkout_worker_starts(&trace_force),
        2,
        "checkout --force HEAD must dispatch 2 parallel workers"
    );
    assert!(p.join("D").is_dir(), "D must be restored as directory");
    assert_eq!(fs::read_to_string(p.join("D/A.t")).unwrap(), "A\n");
    assert_eq!(fs::read_to_string(p.join("D/B.t")).unwrap(), "B\n");
    assert_eq!(fs::read_to_string(p.join("F.t")).unwrap(), "F\n");
}

/// CSR2-07 AC3 (`TC-1901` / `t/t6402-merge-rename.sh#16` / `#714`):
/// Reverse file->directory typechange (`checkout -q <c1>` where HEAD tracks
/// regular file `dir` and `<c1>` tracks directory `dir/f`) removes `dir`,
/// creates `dir/f`, keeps unrelated files intact, never emits `LBR-IO-001`,
/// and enables subsequent `reset --hard` and D/F merge steps.
#[test]
fn checkout_file_to_dir_typechange_tc1901() {
    let repo = tempdir().expect("tc1901 repo tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // c1: tracked directory `dir/f` + unrelated `u`.
    fs::create_dir_all(p.join("dir")).unwrap();
    fs::write(p.join("dir/f"), "inside dir\n").unwrap();
    fs::write(p.join("u"), "unrelated\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1 dir/f", "--no-verify"], p),
        "commit c1",
    );
    let c1 = csr_libra_rev_parse(p, "HEAD");

    // Branch `side` from c1 adding `side.txt`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], p),
        "checkout -b side",
    );
    fs::write(p.join("side.txt"), "side change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "side.txt"], p), "add side.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );

    // Return to `main` and replace `dir/f` with regular file `dir` (c2).
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(&run_libra_command(&["rm", "dir/f"], p), "rm dir/f");
    if p.join("dir").exists() {
        fs::remove_dir_all(p.join("dir")).unwrap();
    }
    fs::write(p.join("dir"), "now a regular file\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dir"], p), "add file dir");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2 file dir", "--no-verify"], p),
        "commit c2",
    );
    let c2 = csr_libra_rev_parse(p, "HEAD");

    // Reverse typechange: `checkout -q <c1>` replaces file `dir` with `dir/f`.
    let out = run_libra_command(&["checkout", "-q", &c1], p);
    assert_cli_success(&out, "checkout -q c1 (file -> dir typechange)");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("LBR-IO-001"),
        "reverse typechange must not emit LBR-IO-001:\n{stderr}"
    );
    assert!(p.join("dir").is_dir(), "dir must become a directory");
    assert_eq!(fs::read_to_string(p.join("dir/f")).unwrap(), "inside dir\n");
    assert_eq!(fs::read_to_string(p.join("u")).unwrap(), "unrelated\n");

    // Verify `reset --hard <c2>` and `reset --hard <c1>` and subsequent merge.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c2], p),
        "reset --hard c2",
    );
    assert!(p.join("dir").is_file());
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c1], p),
        "reset --hard c1",
    );
    assert_eq!(fs::read_to_string(p.join("dir/f")).unwrap(), "inside dir\n");
    assert_cli_success(
        &run_libra_command(&["merge", "side"], p),
        "merge side after file->dir checkout",
    );
    assert_eq!(
        fs::read_to_string(p.join("side.txt")).unwrap(),
        "side change\n"
    );
}

/// CSR2-08 (`TC-0353` / `t/t2080-parallel-checkout-basics.sh#10` / `#715`):
/// Under `checkout.workers=2` and `checkout.thresholdForParallelism=0`,
/// `checkout --force HEAD` replaces a leading-directory symlink `D -> untracked`
/// with a real directory `D/`, restores `D/A.t` and `D/B.t` via 2 parallel
/// checkout workers (recorded in `GIT_TRACE2_EVENT`), and never touches
/// `untracked/`; non-force checkout fails closed with 0 workers.
#[cfg(unix)]
#[test]
fn checkout_force_leading_dir_symlink_parallel_workers_tc0353() {
    #[cfg(not(unix))]
    {
        return;
    }
    #[cfg(unix)]
    {
        let repo = tempdir().expect("tc0353 repo tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);

        fs::create_dir_all(p.join("D")).unwrap();
        fs::write(p.join("D/A.t"), "A1\n").unwrap();
        fs::write(p.join("D/B.t"), "B1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "."], p), "add D/A.t D/B.t");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
            "commit main",
        );

        // Create branch `other` modifying D/A.t so non-force checkout has work to do.
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "other"], p),
            "checkout -b other",
        );
        fs::write(p.join("D/A.t"), "A2\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "D/A.t"], p), "add A2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "other", "--no-verify"], p),
            "commit other",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], p),
            "checkout main",
        );

        // Replace directory `D` with symlink `D -> untracked`.
        fs::create_dir_all(p.join("untracked")).unwrap();
        fs::write(p.join("untracked/keep.txt"), "precious\n").unwrap();
        fs::remove_dir_all(p.join("D")).unwrap();
        std::os::unix::fs::symlink("untracked", p.join("D")).unwrap();

        let trace_dir = tempdir().expect("tc0353 trace2 tempdir");

        // 1. Non-force checkout fails closed with 0 workers and untouched `untracked/`.
        let trace_nonforce = trace_dir.path().join("nonforce.jsonl");
        let nonforce_out = Command::new(env!("CARGO_BIN_EXE_libra"))
            .env("HOME", crate::command::test_home_dir(p))
            .current_dir(p)
            .env("GIT_TRACE2_EVENT", &trace_nonforce)
            .args([
                "-c",
                "checkout.workers=2",
                "-c",
                "checkout.thresholdForParallelism=0",
                "checkout",
                "other",
            ])
            .output()
            .expect("run non-force checkout");
        assert!(
            !nonforce_out.status.success(),
            "non-force checkout with leading dir symlink must fail closed"
        );
        assert_eq!(
            count_checkout_worker_starts(&trace_nonforce),
            0,
            "refused non-force checkout must dispatch 0 workers"
        );
        assert!(
            fs::symlink_metadata(p.join("D"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "D must remain a symlink after failed non-force checkout"
        );
        assert!(!p.join("untracked/A.t").exists());
        assert_eq!(
            fs::read_to_string(p.join("untracked/keep.txt")).unwrap(),
            "precious\n"
        );

        // 2. Force checkout replaces symlink `D` with real dir, restores `D/A.t`
        //    & `D/B.t` via 2 parallel workers, and leaves `untracked/` untouched.
        let trace_force = trace_dir.path().join("force.jsonl");
        let force_out = Command::new(env!("CARGO_BIN_EXE_libra"))
            .env("HOME", crate::command::test_home_dir(p))
            .current_dir(p)
            .env("GIT_TRACE2_EVENT", &trace_force)
            .args([
                "-c",
                "checkout.workers=2",
                "-c",
                "checkout.thresholdForParallelism=0",
                "checkout",
                "--force",
                "HEAD",
            ])
            .output()
            .expect("run force checkout");
        assert_cli_success(&force_out, "checkout --force HEAD (leading dir symlink)");
        assert_eq!(
            count_checkout_worker_starts(&trace_force),
            2,
            "checkout --force HEAD with leading dir symlink must dispatch 2 parallel workers"
        );
        let d_meta = fs::symlink_metadata(p.join("D")).unwrap();
        assert!(
            !d_meta.file_type().is_symlink(),
            "D must no longer be a symlink"
        );
        assert!(d_meta.is_dir(), "D must be a real directory");
        assert_eq!(fs::read_to_string(p.join("D/A.t")).unwrap(), "A1\n");
        assert_eq!(fs::read_to_string(p.join("D/B.t")).unwrap(), "B1\n");
        assert!(!p.join("untracked/A.t").exists());
        assert!(!p.join("untracked/B.t").exists());
        assert_eq!(
            fs::read_to_string(p.join("untracked/keep.txt")).unwrap(),
            "precious\n"
        );
    }
}

/// GIC-09 AC2 & AC3 (`TC-1065`, `TC-1308`, `TC-2239`, `TC-2537`, `TC-3398`):
/// Verify `checkout -B <branch>` never misparses `<branch>` as a pathspec
/// (unborn HEAD, existing branch, detached HEAD, file colliding with branch
/// name), and verify `--git-dir` / `--work-tree` flows for `add .`, `config`,
/// `reset`, and `core.worktree`.
#[test]
fn gic09_tc1065_checkout_b_and_git_dir_flows() {
    let root = tempdir().expect("tempdir");

    // 1. `checkout -B master` on unborn HEAD, with a file named `master`,
    //    from detached HEAD, and resetting an existing branch.
    let repo = root.path().join("co-repo");
    fs::create_dir_all(&repo).expect("mkdir co-repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let unborn_b = run_libra_command(&["checkout", "-B", "master"], &repo);
    assert_cli_success(&unborn_b, "checkout -B master on unborn HEAD");
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], &repo);
    assert_cli_success(&sym, "symbolic-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&sym.stdout).trim(),
        "refs/heads/master"
    );

    fs::write(repo.join("master"), "file named master\n").expect("write master file");
    assert_cli_success(&run_libra_command(&["add", "master"], &repo), "add master");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "HEAD"], &repo),
        "detach HEAD",
    );
    // Even with a tracked file named `master` and detached HEAD, `-B master`
    // must switch/reset branch `master`, never failing with LBR-CLI-003.
    let reset_b = run_libra_command(&["checkout", "-B", "master"], &repo);
    assert_cli_success(&reset_b, "checkout -B master with file named master");
    let sym2 = run_libra_command(&["symbolic-ref", "HEAD"], &repo);
    assert_cli_success(&sym2, "symbolic-ref HEAD after -B");
    assert_eq!(
        String::from_utf8_lossy(&sym2.stdout).trim(),
        "refs/heads/master"
    );

    // 2. TC-1065 / TC-1308 (`t4018#88`): `libra --git-dir=<dir> add .` from an
    //    external fixture directory (cwd = external worktree).
    let ext_wt = root.path().join("external-wt");
    fs::create_dir_all(&ext_wt).expect("mkdir external-wt");
    fs::write(ext_wt.join("fixture.c"), "int main() { return 0; }\n").expect("write fixture.c");
    let ext_git = root.path().join("ext-repo");
    fs::create_dir_all(&ext_git).expect("mkdir ext-repo");
    init_repo_via_cli(&ext_git);
    configure_identity_via_cli(&ext_git);
    let ext_git_dir = ext_git.join(".libra");
    let add_ext = run_libra_command(
        &[
            "--git-dir",
            ext_git_dir.to_str().unwrap(),
            "--work-tree",
            ext_wt.to_str().unwrap(),
            "add",
            ".",
        ],
        &ext_wt,
    );
    assert_cli_success(&add_ext, "TC-1065/1308 --git-dir --work-tree add .");
    let ls_ext = run_libra_command(
        &[
            "--git-dir",
            ext_git_dir.to_str().unwrap(),
            "--work-tree",
            ext_wt.to_str().unwrap(),
            "ls-files",
        ],
        &ext_wt,
    );
    assert_cli_success(&ls_ext, "ls-files after external add .");
    assert_eq!(String::from_utf8_lossy(&ls_ext.stdout).trim(), "fixture.c");

    // 3. TC-2239: `--git-dir=no-thin/.libra config receive.unpacklimit 0`
    let no_thin = root.path().join("no-thin");
    fs::create_dir_all(&no_thin).expect("mkdir no-thin");
    init_repo_via_cli(&no_thin);
    let no_thin_dir = no_thin.join(".libra");
    assert_cli_success(
        &run_libra_command(
            &[
                "--git-dir",
                no_thin_dir.to_str().unwrap(),
                "config",
                "receive.unpacklimit",
                "0",
            ],
            root.path(),
        ),
        "TC-2239 --git-dir config receive.unpacklimit 0",
    );
    let get_unpack = run_libra_command(
        &[
            "--git-dir",
            no_thin_dir.to_str().unwrap(),
            "config",
            "--get",
            "receive.unpacklimit",
        ],
        root.path(),
    );
    assert_cli_success(&get_unpack, "get receive.unpacklimit");
    assert_eq!(String::from_utf8_lossy(&get_unpack.stdout).trim(), "0");

    // 4. TC-2537: `--git-dir` + `--work-tree` `reset` from outside worktree
    let outside = root.path().join("outside");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(repo.join("staged.txt"), "staged\n").expect("write staged.txt");
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], &repo),
        "add staged",
    );
    let reset_out = run_libra_command(
        &[
            "--git-dir",
            repo.join(".libra").to_str().unwrap(),
            "--work-tree",
            repo.to_str().unwrap(),
            "reset",
            "HEAD",
        ],
        &outside,
    );
    assert_cli_success(&reset_out, "TC-2537 --git-dir --work-tree reset HEAD");

    // 5. TC-3398: `--git-dir=repo.git config core.worktree ...`
    let bare = root.path().join("repo.git");
    fs::create_dir_all(&bare).expect("mkdir repo.git");
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], &bare),
        "init --bare",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "core.worktree",
                ext_wt.to_str().unwrap(),
            ],
            root.path(),
        ),
        "TC-3398 --git-dir config core.worktree",
    );
    let get_wt = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "config",
            "--get",
            "core.worktree",
        ],
        root.path(),
    );
    assert_cli_success(&get_wt, "get core.worktree");
    assert_eq!(
        String::from_utf8_lossy(&get_wt.stdout).trim(),
        ext_wt.to_str().unwrap()
    );
}

/// CSR2-09 AC1 (#718 / TC-0398 / `t2080#1`): `checkout --recurse-submodules`,
/// `--no-recurse-submodules`, `submodule.recurse`, `--force` override on dirty
/// submodule, and `.git`-backed submodule interop.
#[test]
fn checkout_recurse_submodules_tc0398() {
    let root = tempdir().expect("tempdir");
    let sup = root.path().join("super");
    let sub = sup.join("sub");
    fs::create_dir_all(&sub).expect("mkdir super/sub");

    // Initialize superproject and Libra submodule.
    init_repo_via_cli(&sup);
    configure_identity_via_cli(&sup);
    init_repo_via_cli(&sub);
    configure_identity_via_cli(&sub);

    // Commit S1 inside `sub`.
    fs::write(sub.join("sub.txt"), "sub-v1\n").expect("write sub v1");
    assert_cli_success(&run_libra_command(&["add", "sub.txt"], &sub), "sub add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S1", "--no-verify"], &sub),
        "sub commit S1",
    );
    let s1 = csr_libra_rev_parse(&sub, "HEAD");

    // Record S1 gitlink on superproject branch B1.
    fs::write(sup.join("root.txt"), "B1\n").expect("write root B1");
    assert_cli_success(
        &run_libra_command(&["add", "root.txt"], &sup),
        "add root B1",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{s1},sub"),
            ],
            &sup,
        ),
        "stage gitlink S1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B1", "--no-verify"], &sup),
        "commit B1",
    );
    assert_cli_success(&run_libra_command(&["branch", "B1"], &sup), "branch B1");

    // Advance `sub` to S2 and record gitlink S2 on superproject branch B2.
    fs::write(sub.join("sub.txt"), "sub-v2\n").expect("write sub v2");
    assert_cli_success(&run_libra_command(&["add", "sub.txt"], &sub), "sub add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S2", "--no-verify"], &sub),
        "sub commit S2",
    );
    let s2 = csr_libra_rev_parse(&sub, "HEAD");
    assert_ne!(s1, s2);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "B2"], &sup),
        "checkout -b B2",
    );
    fs::write(sup.join("root.txt"), "B2\n").expect("write root B2");
    assert_cli_success(
        &run_libra_command(&["add", "root.txt"], &sup),
        "add root B2",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-index", "--cacheinfo", &format!("160000,{s2},sub")],
            &sup,
        ),
        "stage gitlink S2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B2", "--no-verify"], &sup),
        "commit B2",
    );

    // 1. Explicit `--recurse-submodules` moves `sub` back to S1.
    let co_b1 = run_libra_command(&["checkout", "--recurse-submodules", "B1"], &sup);
    assert_cli_success(&co_b1, "checkout --recurse-submodules B1");
    assert_eq!(fs::read_to_string(sup.join("root.txt")).unwrap(), "B1\n");
    assert_eq!(csr_libra_rev_parse(&sub, "HEAD"), s1);
    assert_eq!(fs::read_to_string(sub.join("sub.txt")).unwrap(), "sub-v1\n");

    // 2. `submodule.recurse=true` automatically updates `sub` to S2.
    assert_cli_success(
        &run_libra_command(&["config", "set", "submodule.recurse", "true"], &sup),
        "set submodule.recurse=true",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "B2"], &sup),
        "checkout B2 with submodule.recurse=true",
    );
    assert_eq!(csr_libra_rev_parse(&sub, "HEAD"), s2);
    assert_eq!(fs::read_to_string(sub.join("sub.txt")).unwrap(), "sub-v2\n");

    // 3. `--no-recurse-submodules` overrides `submodule.recurse=true`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--no-recurse-submodules", "B1"], &sup),
        "checkout --no-recurse-submodules B1",
    );
    assert_eq!(fs::read_to_string(sup.join("root.txt")).unwrap(), "B1\n");
    assert_eq!(
        csr_libra_rev_parse(&sub, "HEAD"),
        s2,
        "--no-recurse-submodules must leave submodule at S2"
    );

    // 4. Dirty submodule refuses without `--force` when target gitlink differs (S2 -> S1),
    //    and succeeds with `--force`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--no-recurse-submodules", "B2"], &sup),
        "switch superproject back to B2 while sub stays at S2",
    );
    fs::write(sub.join("sub.txt"), "dirty-sub\n").expect("dirty sub");
    let dirty_co = run_libra_command(&["checkout", "--recurse-submodules", "B1"], &sup);
    assert!(
        !dirty_co.status.success(),
        "dirty submodule must block non-force checkout --recurse-submodules"
    );
    let force_co = run_libra_command(&["checkout", "--force", "--recurse-submodules", "B1"], &sup);
    assert_cli_success(&force_co, "checkout --force --recurse-submodules B1");
    assert_eq!(csr_libra_rev_parse(&sub, "HEAD"), s1);
    assert_eq!(fs::read_to_string(sub.join("sub.txt")).unwrap(), "sub-v1\n");

    // 5. `.git`-backed submodule interop when `/usr/bin/git` is available.
    if std::path::Path::new("/usr/bin/git").is_file() {
        let sup_git = root.path().join("super_with_git_sub");
        let sub_git = sup_git.join("gsub");
        fs::create_dir_all(&sub_git).expect("mkdir gsub");
        init_repo_via_cli(&sup_git);
        configure_identity_via_cli(&sup_git);
        csr_init_git_repo(&sub_git);

        fs::write(sub_git.join("g.txt"), "g1\n").expect("write g1");
        assert!(
            csr_run_git_bytes(&sub_git, &["add", "g.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&sub_git, &["commit", "-q", "-m", "G1"], None)
                .status
                .success()
        );
        let g1 = csr_git_rev_parse(&sub_git, "HEAD");

        assert_cli_success(
            &run_libra_command(
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{g1},gsub"),
                ],
                &sup_git,
            ),
            "stage gsub G1",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "G1-sup", "--no-verify"], &sup_git),
            "commit G1-sup",
        );
        assert_cli_success(
            &run_libra_command(&["branch", "GB1"], &sup_git),
            "branch GB1",
        );

        fs::write(sub_git.join("g.txt"), "g2\n").expect("write g2");
        assert!(
            csr_run_git_bytes(&sub_git, &["add", "g.txt"], None)
                .status
                .success()
        );
        assert!(
            csr_run_git_bytes(&sub_git, &["commit", "-q", "-m", "G2"], None)
                .status
                .success()
        );
        let g2 = csr_git_rev_parse(&sub_git, "HEAD");

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "GB2"], &sup_git),
            "checkout -b GB2",
        );
        assert_cli_success(
            &run_libra_command(
                &["update-index", "--cacheinfo", &format!("160000,{g2},gsub")],
                &sup_git,
            ),
            "stage gsub G2",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "G2-sup", "--no-verify"], &sup_git),
            "commit G2-sup",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "--recurse-submodules", "GB1"], &sup_git),
            "checkout --recurse-submodules GB1 (.git sub)",
        );
        assert_eq!(csr_git_rev_parse(&sub_git, "HEAD"), g1);
        assert_eq!(fs::read_to_string(sub_git.join("g.txt")).unwrap(), "g1\n");
    }
}

/// CSR2-09 AC2 (#718 / TC-0399 / `t5403#3`): `post-checkout` hook invocation on
/// unborn `checkout -b`, normal branch checkout, file checkout (`flag=0`),
/// `GIT_DIR` env propagation, and `core.hooksPath`.
#[cfg(unix)]
#[test]
fn checkout_b_post_checkout_hook_tc0399() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    let log_file = p.join("post-checkout.log");
    let hook_path = p.join(".libra/hooks/post-checkout");
    fs::create_dir_all(hook_path.parent().unwrap()).expect("mkdir hooks");
    fs::write(
        &hook_path,
        format!(
            "#!/bin/sh\necho \"$1 $2 $3|$GIT_DIR\" >> \"{}\"\n",
            log_file.display()
        ),
    )
    .expect("write post-checkout hook");
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod hook");

    // 1. Unborn `checkout -b new1` -> old=0000..., new=0000..., flag=1, GIT_DIR set.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "new1"], p),
        "unborn checkout -b new1",
    );
    let zero_oid = "0".repeat(40);
    let log1 = fs::read_to_string(&log_file).expect("read hook log after unborn checkout -b");
    let lines1: Vec<&str> = log1.lines().collect();
    assert_eq!(lines1.len(), 1, "expected 1 hook line: {log1}");
    let (args1, git_dir1) = lines1[0].split_once('|').expect("pipe separator");
    assert_eq!(args1, format!("{zero_oid} {zero_oid} 1"));
    assert!(
        git_dir1.ends_with(".libra"),
        "expected GIT_DIR to point to .libra, got: {git_dir1}"
    );

    // 2. Commit C1, then `checkout -b new2` -> old=C1, new=C1, flag=1.
    fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], p),
        "commit C1",
    );
    let c1 = csr_libra_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "new2"], p),
        "committed checkout -b new2",
    );
    let log2 = fs::read_to_string(&log_file).expect("read hook log after committed checkout -b");
    let lines2: Vec<&str> = log2.lines().collect();
    assert_eq!(lines2.len(), 2, "expected 2 hook lines: {log2}");
    let (args2, _) = lines2[1].split_once('|').expect("pipe separator");
    assert_eq!(args2, format!("{c1} {c1} 1"));

    // 3. File checkout `checkout -- a.txt` -> old=C1, new=C1, flag=0.
    fs::write(p.join("a.txt"), "modified\n").expect("edit a.txt");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "a.txt"], p),
        "file checkout -- a.txt",
    );
    let log3 = fs::read_to_string(&log_file).expect("read hook log after file checkout");
    let lines3: Vec<&str> = log3.lines().collect();
    assert_eq!(lines3.len(), 3, "expected 3 hook lines: {log3}");
    let (args3, _) = lines3[2].split_once('|').expect("pipe separator");
    assert_eq!(args3, format!("{c1} {c1} 0"));

    // 4. Custom `core.hooksPath` overrides `.libra/hooks`.
    let custom_hooks = tempdir().expect("custom hooks dir");
    let custom_log = p.join("custom-hook.log");
    let custom_hook = custom_hooks.path().join("post-checkout");
    fs::write(
        &custom_hook,
        format!(
            "#!/bin/sh\necho \"custom:$1:$2:$3\" >> \"{}\"\n",
            custom_log.display()
        ),
    )
    .expect("write custom hook");
    fs::set_permissions(&custom_hook, fs::Permissions::from_mode(0o755)).expect("chmod custom");
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "core.hooksPath",
                custom_hooks.path().to_str().unwrap(),
            ],
            p,
        ),
        "set core.hooksPath",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "new1"], p),
        "checkout new1 with core.hooksPath",
    );
    let custom_text = fs::read_to_string(&custom_log).expect("read custom hook log");
    assert_eq!(custom_text.trim(), format!("custom:{c1}:{c1}:1"));
}

/// CSR2-09 Comment #3 cascades: unborn `checkout -b` (`t3436#10/#3` TC-2384/2453)
/// and `checkout --orphan` + `update-ref` (`t1400#12/#13` TC-3171/3172).
#[test]
fn checkout_unborn_cascades_t3436_and_t1400() {
    // 1. t3436#10/#3 shape: unborn `checkout -b topic` -> commit -> branch -> rebase.
    let repo1 = tempdir().expect("tempdir 1");
    let p1 = repo1.path();
    init_repo_via_cli(p1);
    configure_identity_via_cli(p1);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], p1),
        "unborn checkout -b topic",
    );
    assert_eq!(
        csr_libra_head_sym(p1).as_deref(),
        Some("refs/heads/topic"),
        "HEAD must be attached to refs/heads/topic"
    );
    fs::write(p1.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p1), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p1),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "upstream"], p1),
        "branch upstream",
    );
    fs::write(p1.join("topic.txt"), "topic\n").expect("write topic");
    assert_cli_success(&run_libra_command(&["add", "topic.txt"], p1), "add topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p1),
        "commit topic",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "upstream"], p1),
        "checkout upstream",
    );
    fs::write(p1.join("up.txt"), "up\n").expect("write up");
    assert_cli_success(&run_libra_command(&["add", "up.txt"], p1), "add up");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "up", "--no-verify"], p1),
        "commit up",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "topic"], p1),
        "checkout topic",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "upstream"], p1),
        "rebase topic onto upstream",
    );
    assert!(p1.join("up.txt").exists() && p1.join("topic.txt").exists());

    // 2. t1400#12/#13 shape: `checkout --orphan orphan-main` -> `update-ref`.
    let repo2 = tempdir().expect("tempdir 2");
    let p2 = repo2.path();
    init_repo_via_cli(p2);
    configure_identity_via_cli(p2);
    fs::write(p2.join("init.txt"), "init\n").expect("write init");
    assert_cli_success(&run_libra_command(&["add", "init.txt"], p2), "add init");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p2),
        "commit init",
    );
    let init_oid = csr_libra_rev_parse(p2, "HEAD");

    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan-main"], p2),
        "checkout --orphan orphan-main",
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "HEAD"], p2)
            .status
            .success(),
        "orphan-main starts unborn"
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/orphan-main", &init_oid], p2),
        "update-ref refs/heads/orphan-main",
    );
    assert_eq!(csr_libra_rev_parse(p2, "HEAD"), init_oid);
}

fn run_libra_command_isolated_with_nofile(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
    max_nofile: Option<u64>,
) -> std::process::Output {
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    fs::create_dir_all(&config_home).expect("failed to create isolated config directory");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command.args(args).current_dir(cwd).env_clear();
    super::apply_windows_runtime_env(&mut command);
    #[cfg(not(windows))]
    command.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    command
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1")
        .env(libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, "1");
    if let Some(llvm_profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", llvm_profile_file);
    }
    if let Some(storage) = std::env::var_os("LIBRA_PROTECTED_REPO_STORAGE") {
        command.env("LIBRA_PROTECTED_REPO_STORAGE", storage);
    }
    for (key, value) in extra_env {
        command.env(key, value);
    }
    // Private HOME must be restored after any dynamic `extra_env` key.
    command.env("HOME", home).env("USERPROFILE", home);
    #[cfg(unix)]
    if let Some(limit) = max_nofile {
        use std::os::unix::process::CommandExt;
        // SAFETY: `getrlimit` and `setrlimit` are async-signal-safe and run in the
        // pre-exec child before `exec` without touching shared Rust heap state.
        unsafe {
            command.pre_exec(move || {
                let mut rlim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let target = (limit as libc::rlim_t).min(rlim.rlim_max);
                if rlim.rlim_cur > target {
                    let updated = libc::rlimit {
                        rlim_cur: target,
                        rlim_max: rlim.rlim_max,
                    };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &updated) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = max_nofile;

    LimitedCommand {
        inner: command,
        identity: None,
    }
    .output()
    .expect("failed to execute libra binary")
}

/// Regression test for unbounded directory-FD accumulation (`EMFILE`) during
/// working tree checkout: cloning and checking out >256 files under a 256-FD
/// `RLIMIT_NOFILE` ceiling must succeed in both serial (`checkout.workers=1`)
/// and parallel (`checkout.workers=2`) modes.
#[test]
fn clone_and_checkout_many_files_under_low_nofile_limit() {
    const DIR_COUNT: usize = 16;
    const FILES_PER_DIR: usize = 20;
    const NOFILE_CAP: u64 = 256;

    let root = tempdir().expect("many-files root tempdir");
    let home = root.path().join("home");
    let src = root.path().join("src");
    let dst = root.path().join("dst");
    fs::create_dir_all(&src).expect("mkdir src");

    assert_cli_success(
        &run_libra_command_isolated_with_nofile(&["init"], &src, &home, &[], None),
        "init src",
    );
    assert_cli_success(
        &run_libra_command_isolated_with_nofile(
            &["config", "user.name", "Test User"],
            &src,
            &home,
            &[],
            None,
        ),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_isolated_with_nofile(
            &["config", "user.email", "test@example.com"],
            &src,
            &home,
            &[],
            None,
        ),
        "config user.email",
    );

    for dir_idx in 0..DIR_COUNT {
        let dir_path = src.join(format!("dir_{dir_idx:02}"));
        fs::create_dir_all(&dir_path).expect("mkdir src subdir");
        for file_idx in 0..FILES_PER_DIR {
            let file_path = dir_path.join(format!("file_{file_idx:02}.txt"));
            fs::write(&file_path, format!("payload {dir_idx:02}/{file_idx:02}\n"))
                .expect("write fixture file");
        }
    }

    assert_cli_success(
        &run_libra_command_isolated_with_nofile(&["add", "."], &src, &home, &[], None),
        "add 320 fixture files",
    );
    assert_cli_success(
        &run_libra_command_isolated_with_nofile(
            &["commit", "-m", "seed 320 files", "--no-verify"],
            &src,
            &home,
            &[],
            None,
        ),
        "commit 320 fixture files",
    );

    let verify_worktree = |repo_dir: &Path, label: &str| {
        for dir_idx in 0..DIR_COUNT {
            for file_idx in 0..FILES_PER_DIR {
                let rel = format!("dir_{dir_idx:02}/file_{file_idx:02}.txt");
                let actual = fs::read_to_string(repo_dir.join(&rel))
                    .unwrap_or_else(|e| panic!("{label}: missing '{rel}': {e}"));
                assert_eq!(
                    actual,
                    format!("payload {dir_idx:02}/{file_idx:02}\n"),
                    "{label}: content mismatch for '{rel}'"
                );
            }
        }
    };

    // 1. `libra clone` (default checkout.workers=1) under 256-FD limit.
    let src_arg = src.to_str().expect("utf8 src path");
    let dst_arg = dst.to_str().expect("utf8 dst path");
    let clone_out = run_libra_command_isolated_with_nofile(
        &["clone", src_arg, dst_arg],
        root.path(),
        &home,
        &[],
        Some(NOFILE_CAP),
    );
    assert_cli_success(&clone_out, "clone 320 files under RLIMIT_NOFILE=256");
    verify_worktree(&dst, "clone");

    let status_out =
        run_libra_command_isolated_with_nofile(&["status", "--porcelain"], &dst, &home, &[], None);
    assert_cli_success(&status_out, "status --porcelain after clone");
    assert_eq!(
        String::from_utf8_lossy(&status_out.stdout).trim(),
        "",
        "freshly cloned worktree must be clean"
    );

    // 2. Serial `checkout --force HEAD` (`checkout.workers=1`) under 256-FD limit.
    for dir_idx in 0..DIR_COUNT {
        fs::remove_dir_all(dst.join(format!("dir_{dir_idx:02}")))
            .expect("remove dir before serial checkout");
    }
    let serial_out = run_libra_command_isolated_with_nofile(
        &["-c", "checkout.workers=1", "checkout", "--force", "HEAD"],
        &dst,
        &home,
        &[],
        Some(NOFILE_CAP),
    );
    assert_cli_success(&serial_out, "serial checkout --force HEAD under NOFILE=256");
    verify_worktree(&dst, "serial checkout");

    // 3. Parallel `checkout --force HEAD` (`checkout.workers=2`) under 256-FD limit.
    for dir_idx in 0..DIR_COUNT {
        fs::remove_dir_all(dst.join(format!("dir_{dir_idx:02}")))
            .expect("remove dir before parallel checkout");
    }
    let trace_path = root.path().join("parallel-nofile.jsonl");
    let trace_str = trace_path.to_str().expect("utf8 trace path");
    let parallel_out = run_libra_command_isolated_with_nofile(
        &[
            "-c",
            "checkout.workers=2",
            "-c",
            "checkout.thresholdForParallelism=0",
            "checkout",
            "--force",
            "HEAD",
        ],
        &dst,
        &home,
        &[("GIT_TRACE2_EVENT", trace_str)],
        Some(NOFILE_CAP),
    );
    assert_cli_success(
        &parallel_out,
        "parallel checkout --force HEAD under NOFILE=256",
    );
    assert_eq!(
        count_checkout_worker_starts(&trace_path),
        2,
        "parallel checkout must dispatch 2 checkout--worker entries"
    );
    verify_worktree(&dst, "parallel checkout");
}
