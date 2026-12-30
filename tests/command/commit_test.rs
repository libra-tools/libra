//! Integration tests for the commit command covering staged changes, message handling, and tree/hash updates.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(feature = "storage-sqlite")]
use std::path::Path;

use libra::{
    command::commit::CleanupMode,
    utils::{object_ext::TreeExt, output::OutputConfig},
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ConnectionTrait, Database, Statement};
use serial_test::serial;
use tempfile::tempdir;

use super::*;
mod env_restore_tests;

mod unmerged;

#[cfg(feature = "storage-sqlite")]
const OBJECT_INDEX_REJECTION_TRIGGER: &str = "test_reject_object_index_write";

#[cfg(feature = "storage-sqlite")]
async fn set_object_index_write_rejection(repo: &Path, enabled: bool) {
    let db_path = repo.join(".libra/libra.db");
    let conn = Database::connect(format!("sqlite://{}", db_path.display()))
        .await
        .expect("open repository database for object-index fixture");
    let sql = if enabled {
        format!(
            "CREATE TRIGGER {OBJECT_INDEX_REJECTION_TRIGGER} \
             BEFORE INSERT ON object_index BEGIN \
             SELECT RAISE(ABORT, 'test object-index write rejection'); END"
        )
    } else {
        format!("DROP TRIGGER IF EXISTS {OBJECT_INDEX_REJECTION_TRIGGER}")
    };
    conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
        .expect("install object-index rejection fixture");
    conn.close()
        .await
        .expect("close object-index fixture connection");
}

#[tokio::test]
#[serial(cwd)]
/// A commit with no file changes should fail if `allow_empty` is false.
/// This test verifies that the commit command rejects empty changesets
/// when not explicitly permitted.
async fn test_execute_commit_with_empty_index_fail() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let args = CommitArgs {
        message: Some("init".to_string()),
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
    };
    let result = execute_safe(args, &OutputConfig::default()).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().render().contains("nothing to commit"));
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_commit_requires_configured_identity_in_strict_mode() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Isolate global/system config so that the host machine's real
    // ~/.libra/config.db (which may contain user.name / user.email) does not
    // leak into the cascade lookup and make the test pass incorrectly.
    let fake_global = temp_path.path().join("fake_global.db");
    let fake_system = temp_path.path().join("fake_system.db");
    let _global_config = test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &fake_global);
    let _system_config = test::ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &fake_system);

    use libra::internal::config::ConfigKv;
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();
    ConfigKv::set("user.useConfigOnly", "true", false)
        .await
        .unwrap();

    test::ensure_file("identity.txt", Some("identity"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["identity.txt".into()],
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
    })
    .await;

    let result = execute_safe(
        CommitArgs {
            message: Some("should fail without identity".to_string()),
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
    .await;
    assert!(result.is_err());
    let rendered = result.unwrap_err().render();
    assert!(rendered.contains("fatal: author identity unknown"));
    assert!(rendered.contains("Hint:"));
}

#[test]
fn test_commit_cli_without_identity_returns_auth_exit_code() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    std::fs::write(repo.path().join("identity.txt"), "identity\n").unwrap();

    let output = run_libra_command(&["add", "identity.txt"], repo.path());
    assert_cli_success(&output, "failed to stage identity fixture");

    let output = run_libra_command(&["commit", "-m", "missing identity"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stderr.contains("fatal: author identity unknown"));
    assert!(stderr.contains("Error-Code: LBR-AUTH-001"));
    assert!(stderr.contains("Hint: run 'libra config --global user.name"));
}

#[test]
fn test_commit_cli_use_config_only_returns_auth_exit_code() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["config", "user.useConfigOnly", "true"], repo.path());
    assert_cli_success(&output, "failed to enable useConfigOnly");

    std::fs::write(repo.path().join("identity.txt"), "identity\n").unwrap();

    let output = run_libra_command(&["add", "identity.txt"], repo.path());
    assert_cli_success(&output, "failed to stage identity fixture");

    let output = run_libra_command(&["commit", "-m", "missing identity"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stderr.contains("fatal: author identity unknown"));
    assert!(stderr.contains("Error-Code: LBR-AUTH-001"));
    assert!(stderr.contains("Hint: run 'libra config --global user.name"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests normal commit functionality with both `--amend` and `--allow_empty` flags.
/// Verifies that:
/// 1. Amending works correctly when allowed
/// 2. Empty commits are permitted when explicitly enabled
async fn test_execute_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    // create first empty commit
    {
        let args = CommitArgs {
            message: Some("init".to_string()),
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

        // check head branch exists
        let head = Head::current().await;
        let branch_name = match head {
            Head::Branch(name) => name,
            _ => panic!("head not in branch"),
        };
        // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
        let branch = Branch::find_branch_result(&branch_name, None)
            .await
            .expect("failed to query branch")
            .expect("branch should exist");
        let commit: Commit = load_object(&branch.commit).unwrap();

        assert_eq!(commit.message.trim(), "init");
        // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
        let branch = Branch::find_branch_result(&branch_name, None)
            .await
            .expect("failed to query branch")
            .expect("branch should exist");
        assert_eq!(branch.commit, commit.id);
    }

    // modify first empty commit
    {
        let args = CommitArgs {
            message: Some("init commit".to_string()),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: true,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;

        // check head branch exists
        let head = Head::current().await;
        let branch_name = match head {
            Head::Branch(name) => name,
            _ => panic!("head not in branch"),
        };
        // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
        let branch = Branch::find_branch_result(&branch_name, None)
            .await
            .expect("failed to query branch")
            .expect("branch should exist");
        let commit: Commit = load_object(&branch.commit).unwrap();

        assert_eq!(commit.message.trim(), "init commit");
        // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
        let branch = Branch::find_branch_result(&branch_name, None)
            .await
            .expect("failed to query branch")
            .expect("branch should exist");
        assert_eq!(branch.commit, commit.id);
    }

    // create a new commit
    {
        // create `a.txt` `bb/b.txt` `bb/c.txt`
        test::ensure_file("a.txt", Some("a"));
        test::ensure_file("bb/b.txt", Some("b"));
        test::ensure_file("bb/c.txt", Some("c"));
        let args = AddArgs {
            intent_to_add: false,
            sparse: false,
            all: true,
            update: false,
            verbose: false,
            pathspec: vec![],
            dry_run: false,
            ignore_errors: false,
            refresh: false,
            force: false,

            pathspec_from_file: None,
            pathspec_file_nul: false,
            chmod: None,
            renormalize: false,
            ignore_missing: false,
            resolved: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
        };
        add::execute(args).await;
    }

    {
        let args = CommitArgs {
            message: Some("add some files".to_string()),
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
        };
        commit::execute(args).await;

        let commit_id = Head::current_commit().await.unwrap();
        let commit: Commit = load_object(&commit_id).unwrap();
        assert_eq!(
            commit.message.trim(),
            "add some files",
            "{}",
            commit.message
        );

        let pre_commit_id = commit.parent_commit_ids[0];
        let pre_commit: Commit = load_object(&pre_commit_id).unwrap();
        assert_eq!(pre_commit.message.trim(), "init commit");

        let tree_id = commit.tree_id;
        let tree: Tree = load_object(&tree_id).unwrap();
        assert_eq!(tree.tree_items.len(), 2); // a.txt and bb/
    }
    //modify new commit
    {
        let args = CommitArgs {
            message: Some("add some txt files".to_string()),
            file: None,
            allow_empty: true,
            conventional: false,
            no_edit: false,
            amend: true,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(args).await;

        let commit_id = Head::current_commit().await.unwrap();
        let commit: Commit = load_object(&commit_id).unwrap();
        assert_eq!(
            commit.message.trim(),
            "add some txt files",
            "{}",
            commit.message
        );

        let pre_commit_id = commit.parent_commit_ids[0];
        let pre_commit: Commit = load_object(&pre_commit_id).unwrap();
        assert_eq!(pre_commit.message.trim(), "init commit");

        let tree_id = commit.tree_id;
        let tree: Tree = load_object(&tree_id).unwrap();
        assert_eq!(tree.tree_items.len(), 2); // a.txt and bb/
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_with_all_flag_stages_tracked_changes() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("tracked.txt", Some("v1"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".into()],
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("initial".to_string()),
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
    })
    .await;

    test::ensure_file("tracked.txt", Some("updated"));
    test::ensure_file("new.txt", Some("untracked"));

    commit::execute(CommitArgs {
        message: Some("with -a".to_string()),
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
    })
    .await;

    let head_id = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head_id).unwrap();
    assert_eq!(commit.message.trim(), "with -a");
    let tree: Tree = load_object(&commit.tree_id).unwrap();
    let entries = tree.get_plain_items().expect("storage");
    let tracked_blob_hash = calc_file_blob_hash("tracked.txt").unwrap();
    let tracked_entry = entries
        .iter()
        .find(|(path, _)| path == &std::path::PathBuf::from("tracked.txt"))
        .expect("tracked file stored in commit");
    assert_eq!(tracked_entry.1, tracked_blob_hash);
    assert!(
        entries
            .iter()
            .all(|(path, _)| path != &std::path::PathBuf::from("new.txt")),
        "untracked files should not be auto-staged by -a"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_with_all_flag_records_deletions() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("keep.txt", Some("keep"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["keep.txt".into()],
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("baseline".to_string()),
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
    })
    .await;

    std::fs::remove_file("keep.txt").unwrap();
    test::ensure_file("new_untracked.txt", Some("left alone"));

    commit::execute(CommitArgs {
        message: Some("remove tracked".to_string()),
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
    })
    .await;

    let head_id = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head_id).unwrap();
    assert_eq!(commit.message.trim(), "remove tracked");
    let tree: Tree = load_object(&commit.tree_id).unwrap();
    let entries = tree.get_plain_items().expect("storage");
    assert!(
        entries
            .iter()
            .all(|(path, _)| path != &std::path::PathBuf::from("keep.txt")),
        "deleted tracked files should be removed from commit"
    );
    assert!(
        entries
            .iter()
            .all(|(path, _)| path != &std::path::PathBuf::from("new_untracked.txt")),
        "new untracked files should still be absent"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Verifies commit and amend operations in a SHA-256 repository.
async fn test_commit_sha256() {
    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Initialize a repository with SHA-256 object format
    init(InitArgs {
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
    use libra::internal::config::ConfigKv;
    ConfigKv::set("user.name", "SHA256 User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "sha256@example.com", false)
        .await
        .unwrap();

    // Create and add a file
    test::ensure_file("a.txt", Some("hello sha256"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".to_string()],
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
    })
    .await;

    // Create the first commit
    commit::execute(CommitArgs {
        message: Some("first sha256 commit".to_string()),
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
    })
    .await;

    // Verify the commit hash is SHA-256 (64 hex characters)
    let head_commit = Head::current_commit().await.expect("HEAD missing");
    assert_eq!(
        head_commit.to_string().len(),
        64,
        "Commit hash should be SHA-256"
    );

    // Amend the commit
    commit::execute(CommitArgs {
        message: Some("amended sha256 commit".to_string()),
        file: None,
        allow_empty: true, // allow_empty is needed for amend if no new changes are staged
        conventional: false,
        no_edit: false,
        amend: true,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Verify the amended commit hash is also SHA-256
    let amended_commit = Head::current_commit().await.expect("Amended HEAD missing");
    assert_eq!(
        amended_commit.to_string().len(),
        64,
        "Amended commit hash should be SHA-256"
    );
    assert_ne!(
        head_commit, amended_commit,
        "Amend should create a new commit"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests that the --author parameter correctly overrides the commit author
async fn test_commit_with_custom_author() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Set default user config using libra's internal config
    use libra::internal::config::ConfigKv;
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();
    ConfigKv::set("user.name", "Default User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "default@example.com", false)
        .await
        .unwrap();

    // Create a file and add it
    test::ensure_file("test.txt", Some("test content"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["test.txt".into()],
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
    })
    .await;

    // Create commit with custom author
    commit::execute(CommitArgs {
        message: Some("commit with custom author".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: Some("Custom Author <custom@example.com>".to_string()),
        ..Default::default()
    })
    .await;

    // Verify the commit was created with the custom author
    let head_commit_id = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head_commit_id).unwrap();

    assert_eq!(commit.author.name, "Custom Author");
    assert_eq!(commit.author.email, "custom@example.com");

    // Committer should still use default user
    assert_eq!(commit.committer.name, "Default User");
    assert_eq!(commit.committer.email, "default@example.com");

    assert_eq!(commit.message.trim(), "commit with custom author");
}

#[tokio::test]
#[serial(cwd)]
/// Tests that the --author parameter works with --amend
async fn test_commit_amend_with_custom_author() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Set default user config
    use libra::internal::config::ConfigKv;
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();
    ConfigKv::set("user.name", "Default User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "default@example.com", false)
        .await
        .unwrap();

    // Create initial commit with default author
    commit::execute(CommitArgs {
        message: Some("initial commit".to_string()),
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
    })
    .await;

    let initial_commit_id = Head::current_commit().await.unwrap();
    let initial_commit: Commit = load_object(&initial_commit_id).unwrap();
    assert_eq!(initial_commit.author.name, "Default User");
    assert_eq!(initial_commit.author.email, "default@example.com");

    // Amend with custom author
    commit::execute(CommitArgs {
        message: Some("amended with custom author".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: true,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: Some("Amend Author <amend@example.com>".to_string()),
        ..Default::default()
    })
    .await;

    // Verify the amended commit has the new custom author
    let amended_commit_id = Head::current_commit().await.unwrap();
    let amended_commit: Commit = load_object(&amended_commit_id).unwrap();

    assert_eq!(amended_commit.author.name, "Amend Author");
    assert_eq!(amended_commit.author.email, "amend@example.com");
    assert_eq!(amended_commit.message.trim(), "amended with custom author");

    // Should be a different commit
    assert_ne!(initial_commit_id, amended_commit_id);
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_commit_amend_preserves_author_unless_reset() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    use libra::internal::config::ConfigKv;

    // Clear identity env vars so the config-driven identity below is authoritative.
    let _identity_env = [
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "EMAIL",
        "LIBRA_COMMITTER_NAME",
        "LIBRA_COMMITTER_EMAIL",
    ]
    .map(test::ScopedEnvVar::unset);

    // Initial commit authored by the original identity.
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();
    ConfigKv::set("user.name", "Original Author", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "original@example.com", false)
        .await
        .unwrap();

    commit::execute(CommitArgs {
        message: Some("initial commit".to_string()),
        allow_empty: true,
        disable_pre: true,
        ..Default::default()
    })
    .await;
    let initial_id = Head::current_commit().await.unwrap();
    let initial: Commit = load_object(&initial_id).unwrap();
    assert_eq!(initial.author.name, "Original Author");

    // Switch identity, then amend WITHOUT --reset-author: the author must be
    // preserved (Git behavior) while the committer reflects the new identity.
    ConfigKv::set("user.name", "New Committer", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "new@example.com", false)
        .await
        .unwrap();

    commit::execute(CommitArgs {
        message: Some("amended, author preserved".to_string()),
        allow_empty: true,
        amend: true,
        disable_pre: true,
        reset_author: false,
        ..Default::default()
    })
    .await;
    let preserved_id = Head::current_commit().await.unwrap();
    let preserved: Commit = load_object(&preserved_id).unwrap();
    assert_eq!(
        preserved.author.name, "Original Author",
        "amend should preserve the original author by default"
    );
    assert_eq!(preserved.author.email, "original@example.com");
    assert_eq!(
        preserved.committer.name, "New Committer",
        "committer should reflect the current identity"
    );

    // Amend again WITH --reset-author: the author now adopts the current identity.
    commit::execute(CommitArgs {
        message: Some("amended, author reset".to_string()),
        allow_empty: true,
        amend: true,
        disable_pre: true,
        reset_author: true,
        ..Default::default()
    })
    .await;
    let reset_id = Head::current_commit().await.unwrap();
    let reset: Commit = load_object(&reset_id).unwrap();
    assert_eq!(
        reset.author.name, "New Committer",
        "--reset-author should adopt the current identity"
    );
    assert_eq!(reset.author.email, "new@example.com");
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_empty_working_tree() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let args = CommitArgs {
        message: Some("empty commit".to_string()),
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
    };

    let result = execute_safe(args, &OutputConfig::default()).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().render().contains("nothing to commit"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_with_actual_changes() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let init_args = CommitArgs {
        message: Some("initial commit".to_string()),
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
    commit::execute(init_args).await;

    let test_file = temp_path.path().join("test.txt");
    std::fs::write(&test_file, "test content").unwrap();

    let add_args = add::AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["test.txt".to_string()],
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
    };
    add::execute(add_args).await;

    let args = CommitArgs {
        message: Some("add test file".to_string()),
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
    };

    commit::execute(args).await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_amend_without_changes() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create an initial commit
    let init_args = CommitArgs {
        message: Some("initial commit".to_string()),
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
    commit::execute(init_args).await;

    // Amend the commit without any staged changes (should work without allow_empty)
    let amend_args = CommitArgs {
        message: Some("amended commit message".to_string()),
        file: None,
        allow_empty: false, // Should not need allow_empty for amend
        conventional: false,
        no_edit: false,
        amend: true,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };

    // This should succeed even without staged changes
    commit::execute(amend_args).await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_signoff_persists_trailer() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("signed.txt", Some("signed content"));
    add::execute(add::AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["signed.txt".into()],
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("signed commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: true,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let head_id = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head_id).unwrap();
    assert!(commit.message.trim_start().starts_with("signed commit"));
    assert!(
        commit
            .message
            .contains("Signed-off-by: Libra Test User <libra-test@example.com>"),
        "signoff trailer missing from commit message: {}",
        commit.message
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_amend_signoff_persists_trailer() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    commit::execute(CommitArgs {
        message: Some("initial commit".to_string()),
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("amended signed commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: true,
        signoff: true,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let head_id = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head_id).unwrap();
    assert!(
        commit
            .message
            .trim_start()
            .starts_with("amended signed commit")
    );
    assert!(
        commit
            .message
            .contains("Signed-off-by: Libra Test User <libra-test@example.com>"),
        "signoff trailer missing from amended commit message: {}",
        commit.message
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_amend_without_existing_commit_returns_repo_state_error() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let result = execute_safe(
        CommitArgs {
            message: Some("amend without head".to_string()),
            file: None,
            allow_empty: false,
            conventional: false,
            no_edit: false,
            amend: true,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await;

    let err = result.expect_err("amending without an existing commit should fail");
    assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    assert!(
        err.message().contains("there is no commit to amend"),
        "unexpected error message: {}",
        err.message()
    );
}

/// Without explicit identity (config/env), commit should fail with the same
/// "author identity unknown" style error as Git.
#[tokio::test]
#[serial(env, cwd)]
async fn test_commit_without_identity_fails_by_default() {
    use libra::internal::config::ConfigKv;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Isolate from host config so no user.name/email leaks in
    let fake_global = temp_path.path().join("fake_global.db");
    let fake_system = temp_path.path().join("fake_system.db");
    let _global_config = test::ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &fake_global);
    let _system_config = test::ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &fake_system);
    let _identity_env = [
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "EMAIL",
        "LIBRA_COMMITTER_NAME",
        "LIBRA_COMMITTER_EMAIL",
    ]
    .map(test::ScopedEnvVar::unset);

    // Ensure useConfigOnly is NOT set (default)
    ConfigKv::unset_all("user.name").await.unwrap();
    ConfigKv::unset_all("user.email").await.unwrap();

    test::ensure_file("autodetect.txt", Some("content"));
    add::execute(add::AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["autodetect.txt".into()],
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
    })
    .await;

    let result = execute_safe(
        CommitArgs {
            message: Some("auto-detect identity test".to_string()),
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
    .await;

    assert!(result.is_err(), "commit should fail without identity");
    let rendered = result.unwrap_err().render();
    assert!(rendered.contains("fatal: author identity unknown"));
    assert!(rendered.contains("Hint:"));
}

/// `libra commit --help` surfaces the EXAMPLES section so users see the
/// nine canonical invocations (`-m`, `-a -m`, `--amend`, `--amend
/// --no-edit`, `-F file`, `-s -m`, `--allow-empty`, `--conventional`,
/// `--json -m`) without having to read the design doc. Companion to the
/// global `--help` EXAMPLES rollout tracked in
/// `docs/development/commands/_general.md` (cross-cutting item B).
#[test]
fn test_commit_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for commit --help");
    let output = run_libra_command(&["commit", "--help"], repo.path());
    assert!(
        output.status.success(),
        "commit --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "commit --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra commit -m",
        "libra commit --amend",
        "libra commit -a -m",
        "libra commit -F message.txt",
        "libra commit -s -m",
        "libra commit --allow-empty",
        "libra commit --json -m",
    ] {
        assert!(
            stdout.contains(invocation),
            "commit --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_cleanup_strips_comments() {
    let temp_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("subject\n\n# this is a comment\nbody".into()),
        cleanup: Some(CleanupMode::Strip),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let commit = Head::current_commit().await.unwrap();
    let commit_obj = load_object::<Commit>(&commit).unwrap();
    assert!(
        !commit_obj.message.contains("# this is a comment"),
        "cleanup=strip should remove comment lines: {}",
        commit_obj.message
    );
    assert!(commit_obj.message.contains("body"));
}

#[test]
fn test_commit_cleanup_nonverbatim_stores_final_newline() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    std::fs::write(root.join("message-newline.txt"), "content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "message-newline.txt"], root),
        "add message newline fixture",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "subject  \n\n\nbody \t\n\n", "--no-verify"],
            root,
        ),
        "commit with default cleanup",
    );

    assert_eq!(cs_head_msg_bytes_exact(root), b"subject\n\nbody\n");

    std::fs::write(root.join("message-signoff.txt"), "content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "message-signoff.txt"], root),
        "add signoff fixture",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-s", "-m", "signed", "--no-verify"], root),
        "commit with signoff",
    );
    assert_eq!(
        cs_head_msg_bytes_exact(root),
        b"signed\n\nSigned-off-by: Test User <test@example.com>\n"
    );
}

#[test]
fn test_commit_honors_cleanup_and_verbose_config() {
    // `commit.cleanup` supplies the default cleanup mode when `--cleanup` is unset,
    // and `commit.verbose` makes `-v` the default — both matching Git.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // commit.cleanup=verbatim keeps a `#` comment line a default Strip would remove.
    assert_cli_success(
        &run_libra_command(&["config", "commit.cleanup", "verbatim"], p),
        "set commit.cleanup",
    );
    std::fs::write(p.join("c.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add c");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "subject\n\n# keep me\nbody", "--no-verify"],
            p,
        ),
        "commit with verbatim cleanup",
    );
    let msg = String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        msg.contains("# keep me"),
        "commit.cleanup=verbatim keeps the comment line:\n{msg}"
    );

    // commit.verbose=true prints the staged diff to stderr on a plain `-m` commit.
    assert_cli_success(
        &run_libra_command(&["config", "commit.verbose", "true"], p),
        "set commit.verbose",
    );
    std::fs::write(p.join("c.txt"), "one\ntwo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add c2");
    let out = run_libra_command(&["commit", "-m", "verbose default", "--no-verify"], p);
    assert_cli_success(&out, "commit with verbose config");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("@@") || stderr.contains("+two"),
        "commit.verbose=true prints the staged diff to stderr:\n{stderr}"
    );
}

#[test]
fn test_commit_cleanup_default_on_non_editor_keeps_comments() {
    // Git's `default` cleanup means strip when the message is edited, otherwise
    // whitespace. On the non-editor `-m` path it must behave like whitespace, so a
    // `#` comment line is kept (it is NOT treated as strip).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("d.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "d.txt"], p), "add d");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=default",
                "-m",
                "subject\n\n# keep on default\nbody",
                "--no-verify",
            ],
            p,
        ),
        "commit --cleanup=default",
    );
    let msg = String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        msg.contains("# keep on default"),
        "--cleanup=default on a non-editor -m commit keeps comment lines (whitespace semantics):\n{msg}"
    );

    // `--cleanup=scissors` likewise behaves like whitespace on the non-editor path:
    // it does NOT truncate at the scissors marker (Git only truncates when edited).
    std::fs::write(p.join("d.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "d.txt"], p), "add d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=scissors",
                "-m",
                "subj2\n# ------------------------ >8 ------------------------\nbelow scissors",
                "--no-verify",
            ],
            p,
        ),
        "commit --cleanup=scissors",
    );
    let scissors_msg =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
            .into_owned();
    assert!(
        scissors_msg.contains("below scissors"),
        "--cleanup=scissors on a non-editor -m commit does not truncate at the marker:\n{scissors_msg}"
    );
}

#[test]
fn test_commit_config_invalid_is_fatal_but_flag_overrides() {
    // An invalid `commit.cleanup` is fatal when no `--cleanup` is given, but an
    // explicit `--cleanup` flag wins and overrides the bad config; `commit.verbose`
    // accepts an integer (Git's bool-or-int).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "commit.cleanup", "bogus"], p),
        "set invalid commit.cleanup",
    );
    std::fs::write(p.join("e.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "e.txt"], p), "add e");

    // No flag: the invalid configured mode is fatal.
    let bad = run_libra_command(&["commit", "-m", "x", "--no-verify"], p);
    assert_ne!(
        bad.status.code(),
        Some(0),
        "invalid commit.cleanup should be fatal: {}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // Explicit `--cleanup` overrides the bad config and succeeds.
    assert_cli_success(
        &run_libra_command(&["commit", "--cleanup=strip", "-m", "x", "--no-verify"], p),
        "explicit --cleanup overrides invalid commit.cleanup",
    );

    // `commit.verbose=2` (integer) is accepted and enables the verbose diff.
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "commit.cleanup"], p),
        "unset commit.cleanup",
    );
    assert_cli_success(
        &run_libra_command(&["config", "commit.verbose", "2"], p),
        "set commit.verbose=2",
    );
    std::fs::write(p.join("e.txt"), "1\n2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "e.txt"], p), "add e2");
    let v = run_libra_command(&["commit", "-m", "v", "--no-verify"], p);
    assert_cli_success(&v, "commit.verbose=2 accepted");
    let stderr = String::from_utf8_lossy(&v.stderr);
    assert!(
        stderr.contains("@@") || stderr.contains("+2"),
        "commit.verbose=2 enables the staged-diff output:\n{stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_trailer_appended() {
    let temp_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
    })
    .await;

    commit::execute(CommitArgs {
        message: Some("subject".into()),
        trailers: vec!["Reviewed-by: Jane".to_string()],
        no_verify: true,
        ..Default::default()
    })
    .await;

    let commit = Head::current_commit().await.unwrap();
    let commit_obj = load_object::<Commit>(&commit).unwrap();
    assert!(commit_obj.message.contains("Reviewed-by: Jane"));
}

#[cfg(feature = "test-live-agent")]
#[tokio::test]
#[ignore = "local-only Codex session association; never run in CI"]
#[serial(cwd)]
async fn agent_trailer_opt_in_links_scoped_codex_session_and_flag_omits_only_trailer() {
    use libra::internal::ai::capture_scope::CaptureScope;

    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "baseline"],
            repo.path(),
        ),
        "create parent commit",
    );
    let parent = Head::current_commit().await.expect("parent commit");
    let conn = Database::connect(format!(
        "sqlite://{}",
        repo.path().join(".libra/libra.db").display()
    ))
    .await
    .expect("open repository catalog");
    let scope = CaptureScope::resolve(&conn, repo.path())
        .await
        .expect("resolve test worktree scope");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, parent_commit, started_at, last_event_at,
             repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
         VALUES (?, 'codex', ?, 'active', ?, ?, 1, 2, ?, ?, ?, ?, 'scoped')",
        [
            "codex__linked".into(),
            "provider-linked".into(),
            repo.path().to_string_lossy().to_string().into(),
            parent.to_string().into(),
            scope.repo_id.into(),
            scope.worktree_id.into(),
            scope.workspace_id.into(),
            scope.workspace_fence.into(),
        ],
    ))
    .await
    .expect("insert scoped Codex session");
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
             parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
         VALUES ('checkpoint-linked', 'codex__linked', 'committed', ?, ?, ?, ?, 2)",
        [
            parent.to_string().into(),
            parent.to_string().into(),
            parent.to_string().into(),
            parent.to_string().into(),
        ],
    ))
    .await
    .expect("insert committed checkpoint");

    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "default-off",
            ],
            repo.path(),
        ),
        "default commit",
    );
    let off_oid = Head::current_commit().await.expect("default commit ID");
    let off_commit: Commit = load_object(&off_oid).expect("default commit object");
    assert!(!off_commit.message.contains("Libra-Agent-Session:"));
    let off_links = libra::internal::ai::history::agent_sessions_for_commit(&conn, off_oid)
        .await
        .expect("read default-off links");
    assert!(off_links.is_empty());
    assert!(
        !libra::internal::ai::commit_journal::journal_path(&repo.path().join(".libra")).exists(),
        "default-off commit must not create recovery evidence"
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, parent_commit, started_at, last_event_at,
             repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
         SELECT 'codex__foreign', agent_kind, 'provider-foreign', state,
                working_dir, parent_commit, started_at, last_event_at,
                repo_id, 'foreign-worktree', workspace_id, workspace_fence, scope_state
         FROM agent_session WHERE session_id = 'codex__linked'"
            .to_string(),
    ))
    .await
    .expect("insert foreign-worktree session");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
             parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
         SELECT 'checkpoint-foreign', 'codex__foreign', scope,
                parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at
         FROM agent_checkpoint WHERE checkpoint_id = 'checkpoint-linked'"
            .to_string(),
    ))
    .await
    .expect("insert foreign-worktree checkpoint");
    // Model a fresh Codex turn after the default-off commit; its captured
    // parent is now the commit about to be advanced by the opt-in call.
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "UPDATE agent_session SET parent_commit = ?
         WHERE session_id IN ('codex__linked', 'codex__foreign')",
        [off_oid.to_string().into()],
    ))
    .await
    .expect("anchor selected session to the current parent");
    for (
        suffix,
        repo_id,
        worktree_id,
        workspace_id,
        workspace_fence,
        scope_state,
        state,
        checkpoint,
    ) in [
        (
            "foreign_repo",
            "'foreign-repository'",
            "worktree_id",
            "workspace_id",
            "workspace_fence",
            "scope_state",
            "state",
            true,
        ),
        (
            "foreign_workspace",
            "repo_id",
            "worktree_id",
            "'foreign-workspace'",
            "1",
            "scope_state",
            "state",
            true,
        ),
        (
            "legacy_scope",
            "repo_id",
            "worktree_id",
            "workspace_id",
            "workspace_fence",
            "'legacy_unknown'",
            "state",
            true,
        ),
        (
            "no_checkpoint",
            "repo_id",
            "worktree_id",
            "workspace_id",
            "workspace_fence",
            "scope_state",
            "state",
            false,
        ),
        (
            "quarantined",
            "repo_id",
            "worktree_id",
            "workspace_id",
            "workspace_fence",
            "scope_state",
            "'quarantined'",
            true,
        ),
    ] {
        let session_id = format!("codex__{suffix}");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
                     state, working_dir, parent_commit, started_at, last_event_at,
                     repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
                 SELECT ?, agent_kind, ?, {state}, working_dir, parent_commit,
                        started_at, last_event_at, {repo_id}, {worktree_id},
                        {workspace_id}, {workspace_fence}, {scope_state}
                 FROM agent_session WHERE session_id = 'codex__linked'"
            ),
            [
                session_id.as_str().into(),
                format!("provider-{suffix}").into(),
            ],
        ))
        .await
        .expect("insert mismatched session fixture");
        if checkpoint {
            conn.execute_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
                     parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
                 SELECT ?, ?, scope, parent_commit, tree_oid,
                        metadata_blob_oid, traces_commit, created_at
                 FROM agent_checkpoint WHERE checkpoint_id = 'checkpoint-linked'",
                [format!("checkpoint-{suffix}").into(), session_id.into()],
            ))
            .await
            .expect("insert mismatched checkpoint fixture");
        }
    }

    assert_cli_success(
        &run_libra_command(&["config", "agent.commit_trailer", "true"], repo.path()),
        "enable agent commit trailer",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "opt-in"],
            repo.path(),
        ),
        "opt-in commit",
    );
    let enabled_oid = Head::current_commit().await.expect("opt-in commit ID");
    let enabled_commit: Commit = load_object(&enabled_oid).expect("opt-in commit object");
    assert!(cs_head_msg_bytes_exact(repo.path()).ends_with(b"\n"));
    assert_eq!(
        enabled_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        1
    );
    assert_eq!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, enabled_oid)
            .await
            .expect("read opt-in links"),
        vec!["codex__linked"]
    );
    assert_cli_success(
        &run_libra_command(&["config", "generate-gpg-key"], repo.path()),
        "create a vault signing key for the signed trailer check",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-S", "-m", "signed-agent"],
            repo.path(),
        ),
        "sign an opt-in agent commit",
    );
    let signed_oid = Head::current_commit()
        .await
        .expect("signed agent commit ID");
    let signed_commit: Commit = load_object(&signed_oid).expect("signed agent commit object");
    assert!(signed_commit.message.contains("gpgsig "));
    assert!(
        signed_commit
            .message
            .contains("Libra-Agent-Session: codex__linked")
    );
    assert_eq!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, signed_oid)
            .await
            .expect("read signed commit links"),
        vec!["codex__linked"]
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "--no-agent-trailer",
                "-m",
                "local-link-only",
            ],
            repo.path(),
        ),
        "commit without automatic trailer",
    );
    let suppressed_oid = Head::current_commit().await.expect("suppressed commit ID");
    let suppressed_commit: Commit = load_object(&suppressed_oid).expect("suppressed commit object");
    assert!(!suppressed_commit.message.contains("Libra-Agent-Session:"));
    assert_eq!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, suppressed_oid)
            .await
            .expect("read suppressed links"),
        vec!["codex__linked"]
    );
    #[cfg(unix)]
    let journal_path =
        libra::internal::ai::commit_journal::journal_path(&repo.path().join(".libra"));
    let (records, bad_tail) =
        libra::internal::ai::commit_journal::read(&repo.path().join(".libra"))
            .expect("read durable trailer-free journal");
    assert!(!bad_tail);
    assert!(records.iter().any(|record| {
        record.commit_oid == suppressed_oid.to_string()
            && record.stage == libra::internal::ai::commit_journal::CommitJournalStage::Prepared
            && record.session_ids.len() == 1
            && record.session_ids[0] == "codex__linked"
    }));
    assert!(records.iter().any(|record| {
        record.commit_oid == suppressed_oid.to_string()
            && record.stage == libra::internal::ai::commit_journal::CommitJournalStage::Linked
    }));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&journal_path)
                .expect("journal metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let saved = repo.path().join(".libra/agent-commit-links.saved");
        std::fs::rename(&journal_path, &saved).expect("hold journal aside for symlink refusal");
        let protected = repo.path().join("protected-journal-target");
        std::fs::write(&protected, b"unchanged").expect("write protected target");
        std::os::unix::fs::symlink(&protected, &journal_path).expect("place journal symlink");
        let refused = run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "--no-agent-trailer",
                "-m",
                "journal-symlink-refusal",
            ],
            repo.path(),
        );
        assert!(
            !refused.status.success(),
            "symlink journal must refuse commit"
        );
        assert_eq!(
            Head::current_commit()
                .await
                .expect("head after journal failure"),
            suppressed_oid
        );
        assert_eq!(
            std::fs::read(&protected).expect("protected target"),
            b"unchanged"
        );
        std::fs::remove_file(&journal_path).expect("remove symlink");
        std::fs::rename(&saved, &journal_path).expect("restore journal");
    }
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TRIGGER test_reject_agent_journal_reflog BEFORE INSERT ON reflog BEGIN SELECT RAISE(ABORT, 'injected reflog failure'); END".to_string(),
    ))
    .await
    .expect("install ref transaction failure");
    let failed_ref = run_libra_command(
        &[
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "--no-agent-trailer",
            "-m",
            "journal-ref-rollback",
        ],
        repo.path(),
    );
    assert!(
        !failed_ref.status.success(),
        "injected reflog failure must abort commit"
    );
    assert_eq!(
        Head::current_commit()
            .await
            .expect("head after ref rollback"),
        suppressed_oid
    );
    let (after_ref_failure, bad_tail) =
        libra::internal::ai::commit_journal::read(&repo.path().join(".libra"))
            .expect("read prepared intent after ref rollback");
    assert!(!bad_tail);
    assert!(after_ref_failure.len() > records.len());
    assert!(after_ref_failure.iter().any(|record| {
        record.stage == libra::internal::ai::commit_journal::CommitJournalStage::Prepared
            && record.commit_oid != suppressed_oid.to_string()
    }));
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DROP TRIGGER test_reject_agent_journal_reflog".to_string(),
    ))
    .await
    .expect("remove ref transaction failure");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let hook_dir = repo.path().join(".libra/hooks");
        std::fs::create_dir_all(&hook_dir).expect("create hook directory");
        let hook = hook_dir.join("commit-msg");
        std::fs::write(&hook, "#!/bin/sh\nprintf '\n\nHook-Ack: yes\n' >> \"$1\"\n")
            .expect("write commit-msg hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("make commit-msg hook executable");
    }
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "user-trailer",
                "--trailer",
                "Libra-Agent-Session: codex__linked",
            ],
            repo.path(),
        ),
        "commit with user-provided session trailer",
    );
    let user_oid = Head::current_commit()
        .await
        .expect("user-trailer commit ID");
    let user_commit: Commit = load_object(&user_oid).expect("user-trailer commit object");
    assert_eq!(
        user_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        1
    );
    #[cfg(unix)]
    assert!(user_commit.message.contains("Hook-Ack: yes"));
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "UPDATE agent_session SET state = 'stopped' WHERE session_id = 'codex__linked'".to_string(),
    ))
    .await
    .expect("stop linked session before amend");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--amend", "--no-edit", "--no-gpg-sign"],
            repo.path(),
        ),
        "amend a commit with an existing session trailer",
    );
    let amended_oid = Head::current_commit().await.expect("amended commit ID");
    let amended_commit: Commit = load_object(&amended_oid).expect("amended commit object");
    assert_eq!(
        amended_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        1
    );
    assert_eq!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, amended_oid)
            .await
            .expect("read amended links"),
        vec!["codex__linked"]
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--amend",
                "--no-gpg-sign",
                "-m",
                "rewritten-amend",
            ],
            repo.path(),
        ),
        "rewrite amend message while preserving stopped session link",
    );
    let rewritten_oid = Head::current_commit().await.expect("rewritten amend ID");
    let rewritten_commit: Commit = load_object(&rewritten_oid).expect("rewritten amend object");
    assert_eq!(
        rewritten_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        1
    );
    assert_eq!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, rewritten_oid)
            .await
            .expect("read rewritten amend links"),
        vec!["codex__linked"]
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "UPDATE agent_session SET state = 'active' WHERE session_id = 'codex__linked'".to_string(),
    ))
    .await
    .expect("resume linked session before normal commit");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "spaced-trailer",
                "--trailer",
                "Libra-Agent-Session : codex__linked",
                "--trailer",
                "Notes: first\n continued",
            ],
            repo.path(),
        ),
        "commit with Git-valid spaced and continuation trailers",
    );
    let spaced_oid = Head::current_commit()
        .await
        .expect("spaced trailer commit ID");
    let spaced_commit: Commit = load_object(&spaced_oid).expect("spaced trailer commit object");
    assert_eq!(
        spaced_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        1
    );
    assert!(
        !spaced_commit
            .message
            .contains("Libra-Agent-Session : codex__linked"),
        "a hook-split user trailer must move to one final parseable location"
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "body-marker\n\nLibra-Agent-Session: codex__linked\n\nBody text",
            ],
            repo.path(),
        ),
        "commit with a trailer-like body line",
    );
    let body_oid = Head::current_commit().await.expect("body-marker commit ID");
    let body_commit: Commit = load_object(&body_oid).expect("body-marker commit object");
    assert_eq!(
        body_commit
            .message
            .matches("Libra-Agent-Session: codex__linked")
            .count(),
        2,
        "a body line must not suppress the actual final trailer"
    );
    assert!(
        libra::internal::log::trailer::parse_trailers(&body_commit.message)
            .iter()
            .any(|trailer| trailer.key_matches("Libra-Agent-Session")
                && trailer.value == "codex__linked")
    );
    assert_cli_success(
        &run_libra_command(&["config", "agent.commit_trailer", "invalid"], repo.path()),
        "set invalid config fixture",
    );
    let rejected = run_libra_command(
        &["commit", "--allow-empty", "--no-gpg-sign", "-m", "rejected"],
        repo.path(),
    );
    assert!(
        !rejected.status.success(),
        "invalid config must reject commit"
    );
    assert_eq!(rejected.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("agent.commit_trailer"));
    let rejected_preview = run_libra_command(
        &[
            "commit",
            "--dry-run",
            "--allow-empty",
            "-m",
            "invalid-preview",
        ],
        repo.path(),
    );
    assert_eq!(rejected_preview.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&rejected_preview.stderr).contains("agent.commit_trailer"),
        "dry-run must reject the invalid value, not an empty index"
    );
    assert_eq!(Head::current_commit().await, Some(body_oid));
    assert_cli_success(
        &run_libra_command(&["config", "agent.commit_trailer", "true"], repo.path()),
        "restore valid agent trailer config",
    );
    let links_before_preview = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS total FROM agent_session_commit".to_string(),
        ))
        .await
        .expect("count links before valid dry run")
        .expect("link count row")
        .try_get::<i64>("", "total")
        .expect("numeric link count");
    let valid_preview = run_libra_command(
        &[
            "--json",
            "commit",
            "--dry-run",
            "--allow-empty",
            "-m",
            "valid-preview",
        ],
        repo.path(),
    );
    assert_cli_success(&valid_preview, "valid opt-in dry run");
    assert!(
        !String::from_utf8_lossy(&valid_preview.stdout).contains("Libra-Agent-Session"),
        "dry run must not preview an automatic trailer"
    );
    assert_eq!(Head::current_commit().await, Some(body_oid));
    let links_after_preview = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS total FROM agent_session_commit".to_string(),
        ))
        .await
        .expect("count links after valid dry run")
        .expect("link count row")
        .try_get::<i64>("", "total")
        .expect("numeric link count");
    assert_eq!(links_after_preview, links_before_preview);
    for number in 0..64 {
        let session_id = format!("codex__overflow_{number}");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
                 state, working_dir, parent_commit, started_at, last_event_at,
                 repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
             SELECT ?, agent_kind, ?, state, working_dir, ?, 1, 2,
                    repo_id, worktree_id, workspace_id, workspace_fence, scope_state
             FROM agent_session WHERE session_id = 'codex__linked'",
            [
                session_id.as_str().into(),
                format!("provider-overflow-{number}").into(),
                body_oid.to_string().into(),
            ],
        ))
        .await
        .expect("insert bounded selection fixture");
        conn.execute_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
                 parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
             SELECT ?, ?, scope, parent_commit, tree_oid,
                    metadata_blob_oid, traces_commit, created_at
             FROM agent_checkpoint WHERE checkpoint_id = 'checkpoint-linked'",
            [
                format!("checkpoint-overflow-{number}").into(),
                session_id.into(),
            ],
        ))
        .await
        .expect("insert bounded checkpoint fixture");
    }
    let over_cap = run_libra_command(
        &["commit", "--allow-empty", "--no-gpg-sign", "-m", "over-cap"],
        repo.path(),
    );
    assert!(
        !over_cap.status.success(),
        "65 sessions must reject before ref update"
    );
    assert!(
        String::from_utf8_lossy(&over_cap.stderr).contains("more than 64 eligible sessions"),
        "selection cap must explain the refusal"
    );
    assert_eq!(Head::current_commit().await, Some(body_oid));
    let current_scope =
        libra::internal::ai::capture_scope::CaptureScope::resolve(&conn, repo.path())
            .await
            .expect("resolve current link scope");
    let cross_scope = libra::internal::ai::history::link_authorized_agent_sessions_to_commit(
        &conn,
        &["codex__linked".to_string(), "codex__foreign".to_string()],
        off_oid,
        &current_scope,
    )
    .await;
    assert!(cross_scope.is_err(), "cross-worktree link must roll back");
    assert!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, off_oid)
            .await
            .expect("read rejected transaction links")
            .is_empty(),
        "a rejected mixed-scope batch must leave zero rows"
    );
    let lease_scope = CaptureScope {
        repo_id: current_scope.repo_id.clone(),
        worktree_id: current_scope.worktree_id.clone(),
        workspace_id: Some("lease-fixture".to_string()),
        workspace_fence: Some(1),
    };
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO workspace_record (workspace_id, repo_id, kind, worktree_id,
             path, owner_kind, state, lease_owner, lease_fence,
             lease_expires_at, created_at, updated_at)
         VALUES ('lease-fixture', ?, 'task_copy', ?, ?, 'agent', 'active',
                 'owner', 1, ?, 1, 1)",
        [
            lease_scope.repo_id.as_str().into(),
            lease_scope.worktree_id.as_str().into(),
            repo.path()
                .join("lease-fixture")
                .to_string_lossy()
                .to_string()
                .into(),
            (chrono::Utc::now().timestamp_millis() + 60_000).into(),
        ],
    ))
    .await
    .expect("insert live workspace lease");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_session (session_id, agent_kind, provider_session_id,
             state, working_dir, parent_commit, started_at, last_event_at,
             repo_id, worktree_id, workspace_id, workspace_fence, scope_state)
         SELECT 'codex__leased', agent_kind, 'provider-leased', state,
                working_dir, parent_commit, started_at, last_event_at,
                repo_id, worktree_id, 'lease-fixture', 1, scope_state
         FROM agent_session WHERE session_id = 'codex__linked'"
            .to_string(),
    ))
    .await
    .expect("insert leased session");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope,
             parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at)
         SELECT 'checkpoint-leased', 'codex__leased', scope,
                parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at
         FROM agent_checkpoint WHERE checkpoint_id = 'checkpoint-linked'"
            .to_string(),
    ))
    .await
    .expect("insert leased checkpoint");
    lease_scope
        .assert_workspace_fence_live(&conn)
        .await
        .expect("lease is live before link attempt");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "UPDATE workspace_record SET lease_expires_at = 1
         WHERE workspace_id = 'lease-fixture'"
            .to_string(),
    ))
    .await
    .expect("expire workspace lease after precheck");
    assert!(
        libra::internal::ai::history::link_authorized_agent_sessions_to_commit(
            &conn,
            &["codex__leased".to_string()],
            off_oid,
            &lease_scope,
        )
        .await
        .is_err(),
        "expired lease must roll back a post-ref link"
    );
    assert!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, off_oid)
            .await
            .expect("read links after expired lease")
            .is_empty()
    );
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "DELETE FROM agent_session WHERE session_id GLOB 'codex__overflow_*'".to_string(),
    ))
    .await
    .expect("remove over-cap fixtures");
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        "CREATE TRIGGER test_agent_link_failure BEFORE INSERT ON agent_session_commit
         BEGIN SELECT RAISE(ABORT, 'secret-link-failure-sentinel'); END"
            .to_string(),
    ))
    .await
    .expect("inject post-ref association failure");
    let warning = run_libra_command(
        &[
            "--json",
            "--exit-code-on-warning",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "--no-agent-trailer",
            "-m",
            "post-ref-warning",
        ],
        repo.path(),
    );
    assert_eq!(
        warning.status.code(),
        Some(9),
        "completed commit warning exit"
    );
    let warning_stderr = String::from_utf8_lossy(&warning.stderr);
    assert!(warning_stderr.contains("local agent session association failed"));
    assert!(!warning_stderr.contains("secret-link-failure-sentinel"));
    let warning_json: serde_json::Value =
        serde_json::from_slice(&warning.stdout).expect("parse successful warning envelope");
    assert_eq!(warning_json["ok"], true);
    let warning_oid = Head::current_commit()
        .await
        .expect("commit advanced before link warning");
    assert_ne!(warning_oid, body_oid);
    assert!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, warning_oid)
            .await
            .expect("read links after injected failure")
            .is_empty()
    );
    let (warning_records, bad_tail) =
        libra::internal::ai::commit_journal::read(&repo.path().join(".libra"))
            .expect("read recovery after post-ref DAO failure");
    assert!(!bad_tail);
    assert!(warning_records.iter().any(|record| {
        record.commit_oid == warning_oid.to_string()
            && record.stage == libra::internal::ai::commit_journal::CommitJournalStage::Prepared
    }));
    assert!(!warning_records.iter().any(|record| {
        record.commit_oid == warning_oid.to_string()
            && record.stage == libra::internal::ai::commit_journal::CommitJournalStage::Linked
    }));
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "agent.commit_trailer"], repo.path()),
        "remove local agent trailer setting before unreadable-global check",
    );
    let unreadable_global = repo.path().join("unreadable-global-config.db");
    std::fs::create_dir(&unreadable_global).expect("create unreadable config-store fixture");
    let unreadable_global_path = unreadable_global
        .to_str()
        .expect("temporary repository path is UTF-8");
    let unreadable = run_libra_command_with_env(
        &[
            "--json",
            "--exit-code-on-warning",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-m",
            "unreadable-global",
        ],
        repo.path(),
        &[("LIBRA_CONFIG_GLOBAL_DB", unreadable_global_path)],
    );
    assert_eq!(unreadable.status.code(), Some(9));
    let unreadable_json: serde_json::Value =
        serde_json::from_slice(&unreadable.stdout).expect("parse config warning envelope");
    assert_eq!(unreadable_json["ok"], true);
    let unreadable_stderr = String::from_utf8_lossy(&unreadable.stderr);
    assert!(unreadable_stderr.contains("agent session association was disabled"));
    assert!(unreadable_stderr.contains("agent.commit_trailer"));
    let unreadable_oid = Head::current_commit()
        .await
        .expect("commit succeeded with unreadable opt-in config");
    let unreadable_commit: Commit = load_object(&unreadable_oid).expect("unreadable config commit");
    assert!(!unreadable_commit.message.contains("Libra-Agent-Session"));
    assert!(
        libra::internal::ai::history::agent_sessions_for_commit(&conn, unreadable_oid)
            .await
            .expect("read links for opt-in config fallback")
            .is_empty()
    );
    conn.close().await.expect("close repository catalog");
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_dry_run_does_not_create_commit() {
    let temp_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
    })
    .await;

    let before = Head::current_commit().await;

    commit::execute(CommitArgs {
        message: Some("dry run subject".into()),
        dry_run: true,
        no_verify: true,
        ..Default::default()
    })
    .await;

    let after = Head::current_commit().await;
    assert_eq!(before, after, "--dry-run should not advance HEAD");
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_reuse_message() {
    let temp_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("original subject".into()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let first = Head::current_commit().await.unwrap();

    test::ensure_file("b.txt", Some("b\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["b.txt".into()],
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
    })
    .await;
    commit::execute(CommitArgs {
        reuse_message: Some("HEAD".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let second = Head::current_commit().await.unwrap();
    let second_obj = load_object::<Commit>(&second).unwrap();
    assert_eq!(
        second_obj.message.trim_start_matches('\n'),
        "original subject\n"
    );
    assert_ne!(first, second);
}

#[tokio::test]
#[serial(cwd)]
async fn test_commit_fixup_sets_subject() {
    let temp_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_dir.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("original subject".into()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    test::ensure_file("b.txt", Some("b\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["b.txt".into()],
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
    })
    .await;
    commit::execute(CommitArgs {
        fixup: Some("HEAD".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let commit = Head::current_commit().await.unwrap();
    let commit_obj = load_object::<Commit>(&commit).unwrap();
    assert_eq!(
        commit_obj.message.trim_start_matches('\n'),
        "fixup! original subject\n"
    );
}

#[cfg(unix)]
#[test]
fn test_commit_porcelain_non_utf8_dir_marker_is_not_corrupted() {
    use std::os::unix::ffi::OsStrExt;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // A collapsed untracked directory with a non-UTF-8 name must keep its
    // bytes through the legacy collapse helper — escaped with the default
    // quotePath, never a U+FFFD replacement character.
    let dir = p.join(std::ffi::OsStr::from_bytes(b"dir-\xff"));
    if let Err(error) = std::fs::create_dir(&dir) {
        // APFS (macOS) refuses non-UTF-8 names with EILSEQ; the byte-level
        // fixture cannot exist there — same skip convention as the wave-0
        // non-UTF-8 tests.
        eprintln!("skipped (filesystem refuses non-UTF-8 file names: {error})");
        return;
    }
    std::fs::write(dir.join("file.txt"), "payload\n").unwrap();
    std::fs::write(p.join("staged.txt"), "s\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], p),
        "add staged.txt",
    );

    let output = run_libra_command(&["commit", "--dry-run", "--porcelain", "-m", "preview"], p);
    assert_cli_success(&output, "commit --dry-run --porcelain");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("dir-\\377/"),
        "the marker keeps its real bytes (octal-escaped): {stdout}"
    );
    assert!(
        !stdout.contains('\u{fffd}'),
        "and never a replacement character: {stdout}"
    );
}

#[test]
fn test_commit_porcelain_outputs_status_format() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("staged.txt"), "s\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], p),
        "add staged.txt",
    );
    std::fs::write(p.join("untracked.txt"), "u\n").unwrap();

    let before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // --dry-run --porcelain: machine status (porcelain v1), no commit.
    let output = run_libra_command(&["commit", "--dry-run", "--porcelain", "-m", "preview"], p);
    assert_cli_success(&output, "commit --dry-run --porcelain");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("A  staged.txt"),
        "staged file should appear in porcelain output: {stdout:?}"
    );
    assert!(
        stdout.contains("?? untracked.txt"),
        "untracked file should appear in porcelain output: {stdout:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        before,
        "--dry-run must not move HEAD"
    );

    // `--porcelain` implies `--dry-run` (Git semantics): it prints the porcelain
    // preview and does NOT create a commit, even without an explicit --dry-run.
    let output = run_libra_command(&["commit", "--porcelain", "-m", "add staged"], p);
    assert_cli_success(&output, "commit --porcelain");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("A  staged.txt"),
        "porcelain output expected: {stdout:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        before,
        "commit --porcelain implies dry-run and must NOT create a commit"
    );
}

#[test]
fn test_commit_all_porcelain_shows_autostaged_as_staged() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // A tracked, committed file, then modified in the worktree (unstaged).
    std::fs::write(p.join("tracked.txt"), "v1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "add tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add tracked", "--no-verify"], p),
        "commit tracked",
    );
    std::fs::write(p.join("tracked.txt"), "v2\n").unwrap();

    // `commit -a --porcelain`: `-a` auto-stages the modification for the
    // preview, so the porcelain must show it as STAGED ("M  tracked.txt"), not
    // unstaged (" M tracked.txt") — the isolated preview is read after auto-staging.
    let output = run_libra_command(&["commit", "-a", "--porcelain", "-m", "x"], p);
    assert_cli_success(&output, "commit -a --porcelain");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("M  tracked.txt"),
        "auto-staged (-a) modification must appear as staged in porcelain: {stdout:?}"
    );
    assert!(
        !stdout.contains(" M tracked.txt"),
        "the -a modification must not appear as unstaged: {stdout:?}"
    );

    // The preview must NOT mutate the index: the modification is still unstaged
    // afterwards (the dry-run `-a` auto-stage used an isolated index).
    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status --porcelain after preview");
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains(" M tracked.txt"),
        "commit -a --porcelain (dry-run) must not persist the auto-stage: {status_out:?}"
    );
    assert!(
        !status_out.contains("M  tracked.txt"),
        "the modification must remain unstaged after the preview: {status_out:?}"
    );
}

#[test]
fn commit_no_status_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("ns.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "ns.txt"], repo.path())
            .status
            .success()
    );
    // `--no-status` is accepted and a no-op: Libra's commit editor template
    // never includes a status section, so the commit proceeds normally.
    let output = run_libra_command(
        &[
            "commit",
            "--no-status",
            "-m",
            "with no-status",
            "--no-verify",
        ],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "commit --no-status succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn commit_no_gpg_sign_produces_unsigned_commit() {
    let repo = create_committed_repo_via_cli();
    // `--no-gpg-sign` skips Libra's vault signing path (`gpg_sig = None`) even
    // with `vault.signing=true`, so the resulting commit carries no `gpgsig`
    // header. (A full signed-vs-unsigned differential would require a vault
    // unseal key, which `libra init` does not load in the test harness — a basic
    // repo's commits are unsigned regardless; this asserts the flag's contract:
    // the commit is created and is not signed.)
    assert!(
        run_libra_command(&["config", "vault.signing", "true"], repo.path())
            .status
            .success()
    );
    std::fs::write(repo.path().join("gs.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "gs.txt"], repo.path())
            .status
            .success()
    );
    let output = run_libra_command(
        &[
            "commit",
            "--no-gpg-sign",
            "-m",
            "with no-gpg-sign",
            "--no-verify",
        ],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "commit --no-gpg-sign succeeds: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let show = run_libra_command(&["cat-file", "-p", "HEAD"], repo.path());
    assert!(
        !String::from_utf8_lossy(&show.stdout).contains("gpgsig"),
        "commit --no-gpg-sign produces an unsigned commit (no gpgsig header)"
    );
}

/// Regression: `--amend --no-edit` on a *signed* parent must reuse the parent's
/// real log message, NOT leak the parent's embedded `gpgsig` signature block.
///
/// Libra stores the PGP signature *inside* the commit object's message field
/// (see `format_commit_msg`), so the amend path has to strip it with
/// `parse_commit_msg` before reusing the parent's message. Before the fix, the
/// amended commit's subject/message became "gpgsig -----BEGIN PGP SIGNATURE-----…"
/// instead of the parent's real subject.
#[test]
fn test_commit_amend_no_edit_signed_parent_does_not_leak_gpgsig() {
    let repo = tempdir().unwrap();
    let p = repo.path();

    // `init --vault false` leaves no signing key; `generate-gpg-key` then both
    // creates the key and turns on `vault.signing`, so the next commit is
    // GPG-signed and its stored body embeds a `gpgsig` block.
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], p),
        "init --vault false",
    );
    configure_identity_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "generate-gpg-key"], p),
        "generate-gpg-key",
    );

    // Signed base commit whose real subject is "original-subject".
    std::fs::write(p.join("f.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base file");
    let base = run_libra_command(
        &["--json", "commit", "-m", "original-subject", "--no-verify"],
        p,
    );
    assert_cli_success(&base, "create signed base commit");
    assert_eq!(
        parse_json_stdout(&base)["data"]["signed"].as_bool(),
        Some(true),
        "base commit must be signed for this regression to be meaningful"
    );

    // Amend with --no-edit: the amended commit must carry the parent's real
    // message, not its signature header.
    std::fs::write(p.join("f.txt"), "ab\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add amended file");
    assert_cli_success(
        &run_libra_command(&["commit", "--amend", "--no-edit", "--no-verify"], p),
        "amend --no-edit",
    );

    // The amended subject must equal the parent's real subject — not a leaked
    // "gpgsig -----BEGIN PGP SIGNATURE-----" header line.
    let subject_out = run_libra_command(&["log", "-1", "--format=%s"], p);
    assert_cli_success(&subject_out, "log amended subject");
    let subject = String::from_utf8_lossy(&subject_out.stdout)
        .trim()
        .to_string();
    assert_eq!(
        subject, "original-subject",
        "amended subject must be the parent's real message, not a leaked gpgsig header"
    );

    // Belt-and-suspenders: Libra's `log` strips a *legitimate* `gpgsig` header
    // from the displayed message, so any signature-block text appearing in the
    // amended commit's log means the parent's signature leaked into the body.
    let log_out = run_libra_command(&["log", "-1"], p);
    assert_cli_success(&log_out, "log amended commit");
    let log = String::from_utf8_lossy(&log_out.stdout);
    assert!(
        !log.contains("gpgsig"),
        "amended message leaked a gpgsig header:\n{log}"
    );
    assert!(
        !log.contains("BEGIN PGP SIGNATURE"),
        "amended message leaked a PGP signature block:\n{log}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn commit_with_terminal_index_failure_is_repaired_without_recommitting() {
    let repo = tempdir().expect("create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("indexed.txt"), "content\n").expect("write fixture");
    assert_cli_success(
        &run_libra_command(&["add", "indexed.txt"], p),
        "stage fixture",
    );

    set_object_index_write_rejection(p, true).await;
    let committed = run_libra_command_with_stdin_and_env(
        &["commit", "-m", "durable index repair", "--no-verify"],
        p,
        "",
        &[("LIBRA_D1_ACCOUNT_ID", "test-account")],
    );
    assert_cli_success(
        &committed,
        "the local commit should complete while cloud-index repair is durable",
    );
    assert!(
        String::from_utf8_lossy(&committed.stderr).contains("durable repair queue"),
        "terminal index failure should be visible: {}",
        String::from_utf8_lossy(&committed.stderr)
    );
    assert!(
        String::from_utf8_lossy(&committed.stdout).contains("durable index repair"),
        "the ref-advancing commit should have completed"
    );

    let marker_dir = p.join(".libra/object-index-repair");
    let pending = std::fs::read_dir(&marker_dir)
        .expect("repair marker directory should exist")
        .count();
    assert!(
        pending >= 2,
        "commit and tree updates should remain repairable"
    );

    set_object_index_write_rejection(p, false).await;

    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "the next command should repair pending index rows");
    assert_eq!(
        std::fs::read_dir(&marker_dir)
            .expect("repair marker directory should remain readable")
            .count(),
        0,
        "repair must not require creating a second commit"
    );
}

fn merge_conflict_repo_for_commit() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("shared.txt"), "top\nl1\nORIG\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base shared", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    std::fs::write(p.join("shared.txt"), "top\nl1\nFEATURE\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add feature");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature edit", "--no-verify"], p),
        "commit feature",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    std::fs::write(p.join("shared.txt"), "top\nl1\nMAIN\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );
    repo
}

fn resolve_merge_conflict(p: &std::path::Path) {
    std::fs::write(p.join("shared.txt"), "top\nl1\nRESOLVED\nl3\nbottom\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "stage resolution",
    );
}

fn head_parent_count(p: &std::path::Path) -> usize {
    let out = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&out, "cat-file HEAD");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("parent "))
        .count()
}

fn head_message_body(p: &std::path::Path) -> String {
    let out = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&out, "cat-file HEAD message");
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_once("\n\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

/// M-MCOMMIT MC1–MC9, MC11 (#477 HF-27): commit finishes an in-progress merge.
#[test]
fn test_commit_concludes_in_progress_merge_matrix() {
    // MC5: unresolved conflicts still refuse.
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1)
    );
    let refused = run_libra_command(&["commit", "-m", "nope", "--no-verify"], p);
    assert_eq!(refused.status.code(), Some(128), "MC5");
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "MC5 keeps state"
    );

    // MC6: --amend during merge refuses and does not move HEAD.
    let before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let amend = run_libra_command(&["commit", "--amend", "--no-edit", "--no-verify"], p);
    assert_eq!(amend.status.code(), Some(128), "MC6");
    assert!(
        String::from_utf8_lossy(&amend.stderr).contains("cannot amend"),
        "MC6: {}",
        String::from_utf8_lossy(&amend.stderr)
    );
    let after = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(before, after, "MC6 HEAD unchanged");
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "MC6 keeps state"
    );

    // MC9: --dry-run writes nothing and does not print a fake hash.
    resolve_merge_conflict(p);
    let dry = run_libra_command(&["commit", "--dry-run", "-m", "preview", "--no-verify"], p);
    assert_cli_success(&dry, "MC9 dry-run");
    let dry_out = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(
        dry_out.contains("Would finish the in-progress merge"),
        "MC9 preview: {dry_out}"
    );
    assert!(
        !dry_out.contains("[main "),
        "MC9 must not print a fake commit: {dry_out}"
    );
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "MC9 keeps state"
    );

    // MC7: partial commit is refused before touching merge state (CS-15d AC6).
    let partial = run_libra_command(&["commit", "shared.txt", "--no-verify"], p);
    assert_eq!(partial.status.code(), Some(128), "MC7 path");
    assert!(
        String::from_utf8_lossy(&partial.stderr)
            .contains("cannot do a partial commit during a merge."),
        "MC7 path stderr: {}",
        String::from_utf8_lossy(&partial.stderr)
    );
    let only = run_libra_command(&["commit", "-o", "shared.txt", "--no-verify"], p);
    assert_eq!(only.status.code(), Some(128), "MC7 -o");
    assert!(
        String::from_utf8_lossy(&only.stderr)
            .contains("cannot do a partial commit during a merge."),
        "MC7 -o stderr: {}",
        String::from_utf8_lossy(&only.stderr)
    );
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "MC7 keeps state"
    );

    // MC2 / MC2b / MC2c: -m creates a two-parent commit and clears merge state.
    let committed = run_libra_command(&["commit", "-m", "finish merge", "--no-verify"], p);
    assert_cli_success(&committed, "MC2");
    assert_eq!(head_parent_count(p), 2, "MC2 two parents");
    assert!(
        head_message_body(p).contains("finish merge"),
        "MC2 message: {}",
        head_message_body(p)
    );
    assert!(!p.join(".libra/merge-state.json").exists(), "MC2 cleared");
    let abort = run_libra_command(&["merge", "--abort"], p);
    assert!(
        String::from_utf8_lossy(&abort.stderr).contains("no merge in progress"),
        "MC2b: {}",
        String::from_utf8_lossy(&abort.stderr)
    );
    let cont = run_libra_command(&["merge", "--continue"], p);
    assert!(
        String::from_utf8_lossy(&cont.stderr).contains("no merge in progress"),
        "MC2c: {}",
        String::from_utf8_lossy(&cont.stderr)
    );
    let after_abort = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let after_commit = String::from_utf8_lossy(&committed.stdout);
    assert!(!after_abort.is_empty(), "MC2b HEAD still exists");
    let _ = after_commit;

    // MC1: editor does not change the seeded merge message (comments stripped).
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1)
    );
    resolve_merge_conflict(p);
    let mc1 = run_libra_command_with_env(&["commit", "--no-verify"], p, &[("GIT_EDITOR", "true")]);
    assert_cli_success(&mc1, "MC1");
    assert_eq!(head_parent_count(p), 2, "MC1 two parents");
    let body = head_message_body(p);
    assert!(
        !body.contains("# Conflicts:"),
        "MC1 editor cleanup strips comments: {body}"
    );
    assert!(!p.join(".libra/merge-state.json").exists(), "MC1 cleared");

    // MC3: --no-edit keeps # Conflicts:.
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1)
    );
    resolve_merge_conflict(p);
    let mc3 = run_libra_command(&["commit", "--no-edit", "--no-verify"], p);
    assert_cli_success(&mc3, "MC3");
    assert_eq!(head_parent_count(p), 2, "MC3 two parents");
    let body = head_message_body(p);
    assert!(body.contains("# Conflicts:"), "MC3 keeps comments: {body}");

    // MC4: -F overrides the message.
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1)
    );
    resolve_merge_conflict(p);
    std::fs::write(p.join("msg.txt"), "from file\n").unwrap();
    let mc4 = run_libra_command(&["commit", "-F", "msg.txt", "--no-verify"], p);
    assert_cli_success(&mc4, "MC4");
    assert_eq!(head_parent_count(p), 2, "MC4 two parents");
    assert!(
        head_message_body(p).contains("from file"),
        "{}",
        head_message_body(p)
    );

    // MC8: commit -a after a resolved worktree edit.
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1)
    );
    resolve_merge_conflict(p);
    std::fs::write(p.join("shared.txt"), "top\nl1\nRESOLVED-A\nl3\nbottom\n").unwrap();
    let mc8 = run_libra_command(&["commit", "-a", "-m", "via -a", "--no-verify"], p);
    assert_cli_success(&mc8, "MC8");
    assert_eq!(head_parent_count(p), 2, "MC8 two parents");
    assert!(!p.join(".libra/merge-state.json").exists(), "MC8 cleared");

    // MC11: clean --no-commit then commit.
    let repo = merge_conflict_repo_for_commit();
    let p = repo.path();
    // Make a non-conflicting extra file merge via --no-commit on a clean-able pair.
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "mc11 feature",
    );
    std::fs::write(p.join("extra.txt"), "only feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "mc11 add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature extra", "--no-verify"], p),
        "mc11 commit extra",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "mc11 main");
    // Use a second repo that's clean: merge --no-commit of a non-conflicting branch.
    let clean = create_committed_repo_via_cli();
    let cp = clean.path();
    std::fs::write(cp.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], cp), "base add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], cp),
        "base commit",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], cp),
        "clean branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], cp),
        "clean feature",
    );
    std::fs::write(cp.join("feat.txt"), "feat\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "feat.txt"], cp), "feat add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat", "--no-verify"], cp),
        "feat commit",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], cp), "clean main");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "--no-commit", "feature"], cp),
        "MC11 no-commit",
    );
    assert!(cp.join(".libra/merge-state.json").exists());
    let mc11 = run_libra_command(&["commit", "--no-edit", "--no-verify"], cp);
    assert_cli_success(&mc11, "MC11 commit");
    assert_eq!(head_parent_count(cp), 2, "MC11 two parents");
    assert!(
        head_message_body(cp).to_ascii_lowercase().contains("merge"),
        "MC11 prefilled merge message: {}",
        head_message_body(cp)
    );
    assert!(!cp.join(".libra/merge-state.json").exists(), "MC11 cleared");
}

fn stage_one(repo: &std::path::Path, name: &str, body: &str) {
    std::fs::write(repo.join(name), body).unwrap();
    assert_cli_success(&run_libra_command(&["add", name], repo), name);
}

/// M-EMPTY E1–E3, E5, E6, E8–E10 (#477 HF-06).
#[test]
fn test_commit_allow_empty_message_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    stage_one(p, "e1.txt", "e1\n");
    let e1 = run_libra_command(&["commit", "-m", "", "--no-verify"], p);
    assert_eq!(e1.status.code(), Some(128), "E1 still aborts");
    assert!(
        String::from_utf8_lossy(&e1.stderr).contains("empty commit message"),
        "E1: {}",
        String::from_utf8_lossy(&e1.stderr)
    );

    let e2 = run_libra_command(
        &["commit", "--allow-empty-message", "-m", "", "--no-verify"],
        p,
    );
    assert_cli_success(&e2, "E2 empty -m");

    stage_one(p, "e3.txt", "e3\n");
    let empty_file = p.join("empty-msg.txt");
    std::fs::write(&empty_file, "").unwrap();
    let e3 = run_libra_command(
        &[
            "commit",
            "--allow-empty-message",
            "-F",
            empty_file.to_str().unwrap(),
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&e3, "E3 empty -F");

    stage_one(p, "e5.txt", "e5\n");
    let e5 = run_libra_command(
        &[
            "commit",
            "--allow-empty-message",
            "-m",
            "   ",
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&e5, "E5 whitespace -m");

    let e6 = run_libra_command(
        &[
            "commit",
            "--amend",
            "--allow-empty-message",
            "-m",
            "",
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&e6, "E6 amend empty");

    // E8: commit-msg hook still rejects an empty message file.
    stage_one(p, "e8.txt", "e8\n");
    let hook_dir = p.join(".libra/hooks");
    std::fs::create_dir_all(&hook_dir).unwrap();
    let hook = hook_dir.join("commit-msg");
    std::fs::write(
        &hook,
        "#!/bin/sh\nif ! grep -q '[^[:space:]]' \"$1\"; then echo hook-empty; exit 1; fi\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook, perms).unwrap();
    }
    let e8 = run_libra_command(&["commit", "--allow-empty-message", "-m", ""], p);
    assert_ne!(e8.status.code(), Some(0), "E8 hook still refuses");
    assert!(
        String::from_utf8_lossy(&e8.stderr).contains("hook")
            || String::from_utf8_lossy(&e8.stderr).contains("commit-msg"),
        "E8: {}",
        String::from_utf8_lossy(&e8.stderr)
    );
    std::fs::remove_file(&hook).unwrap();

    // E9: empty message still signs when vault signing is explicitly enabled
    // (`create_committed_repo_via_cli` uses default `init`, which generates
    // the PGP key without enabling `vault.signing` by default per CS-02).
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], p),
        "enable vault.signing for E9",
    );
    stage_one(p, "e9.txt", "e9\n");
    let e9 = run_libra_command(
        &[
            "--json",
            "commit",
            "--allow-empty-message",
            "-m",
            "",
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&e9, "E9 signed empty");
    assert_eq!(
        parse_json_stdout(&e9)["data"]["signed"].as_bool(),
        Some(true),
        "E9 signed: {}",
        String::from_utf8_lossy(&e9.stdout)
    );

    // E10: log / show / oneline render an empty subject.
    let log = run_libra_command(&["log", "-1"], p);
    assert_cli_success(&log, "E10 log");
    let oneline = run_libra_command(&["log", "-1", "--oneline"], p);
    assert_cli_success(&oneline, "E10 oneline");
    let show = run_libra_command(&["show", "-s", "--oneline"], p);
    assert_cli_success(&show, "E10 show");
}

/// SW-05 (M-HONOR H4, plan issues/490): `commit -a` keeps a skip-worktree
/// entry whose worktree file is absent and preserves its extended bit.
#[test]
fn test_commit_all_keeps_skip_worktree_entry() {
    use git_internal::{
        hash::HashKind,
        internal::index::{Index, IndexEntry},
    };

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("s"), "s\n").expect("write s");
    fs::write(root.join("other"), "other\n").expect("write other");
    assert_cli_success(&run_libra_command(&["add", "s", "other"], root), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    let index_path = root.join(".libra/index");
    {
        let mut index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load");
        let (hash, mode, size) = {
            let entry = index.get("s", 0).expect("tracked");
            (entry.hash, entry.mode, entry.size)
        };
        let mut entry = IndexEntry::new_from_blob("s".to_string(), hash, size);
        entry.mode = mode;
        entry.flags.skip_worktree = true;
        index.update(entry);
        index
            .save_with_hash_kind(HashKind::Sha1, &index_path)
            .expect("save");
    }
    fs::remove_file(root.join("s")).expect("remove s");
    // Give `commit -a` a real change to commit; the skip-worktree deletion
    // alone is correctly "nothing to commit".
    fs::write(root.join("other"), "changed\n").expect("modify other");

    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "h4", "--no-verify"], root),
        "commit -a",
    );
    let index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("reload");
    let entry = index.get("s", 0).expect("s must stay tracked");
    assert!(entry.flags.skip_worktree, "the bit must survive commit -a");
}

/// FM-04 (M-DET D4/D6, plan-20260918): `commit -a` records a mode-only change
/// when `core.fileMode` is enabled and reports nothing to commit when false.
#[cfg(unix)]
#[test]
fn test_commit_all_updates_mode_only_change() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let run = root.join("run.sh");
    fs::write(&run, "#!/bin/sh\n").expect("write");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    assert_cli_success(&run_libra_command(&["add", "run.sh"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // D4: mode-only change is committed.
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "mode", "--no-verify"], root),
        "commit -a",
    );
    let tree = run_libra_command(&["ls-tree", "HEAD", "run.sh"], root);
    assert!(
        String::from_utf8_lossy(&tree.stdout).starts_with("100644"),
        "D4 tree mode: {}",
        String::from_utf8_lossy(&tree.stdout)
    );

    // D6: with fileMode=false a further chmod is not a change to commit.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    let out = run_libra_command(&["commit", "-a", "-m", "ignored", "--no-verify"], root);
    assert_ne!(out.status.code(), Some(0), "D6 must have nothing to commit");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nothing to commit")
            || String::from_utf8_lossy(&out.stderr).contains("nothing added")
            || String::from_utf8_lossy(&out.stderr).contains("no changes added"),
        "D6 message: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn commit_blake3_object_readback() {
    let temp = tempdir().unwrap();
    let repo = temp.path();
    let init = run_libra_command(
        &["init", "--vault", "false", "--object-format", "blake3"],
        repo,
    );
    assert_cli_success(&init, "blake3 init");
    assert_cli_success(
        &run_libra_command(&["config", "--local", "user.name", "Blake3 User"], repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "user.email", "blake3@example.com"],
            repo,
        ),
        "user.email",
    );
    std::fs::write(repo.join("a.txt"), b"hello blake3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "blake3 tip", "--no-verify"], repo),
        "commit",
    );

    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string();
    assert_eq!(head.len(), 64, "commit OID width: {head}");
    let tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], repo).stdout)
            .trim()
            .to_string();
    assert_eq!(tree.len(), 64, "tree OID width: {tree}");

    let blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a.txt"], repo).stdout)
            .trim()
            .to_string();
    assert_eq!(blob.len(), 64, "blob OID width: {blob}");

    // Load objects under the repository kind to assert Blake3.
    let _guard = ChangeDirGuard::new(repo);
    let _hash = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Blake3);
    let head_oid = git_internal::hash::ObjectHash::from_hex_for_kind(
        git_internal::hash::HashKind::Blake3,
        &head,
    )
    .expect("parse head");
    assert_eq!(head_oid.kind(), git_internal::hash::HashKind::Blake3);
    let tree_oid = git_internal::hash::ObjectHash::from_hex_for_kind(
        git_internal::hash::HashKind::Blake3,
        &tree,
    )
    .expect("parse tree");
    assert_eq!(tree_oid.kind(), git_internal::hash::HashKind::Blake3);
    let blob_oid = git_internal::hash::ObjectHash::from_hex_for_kind(
        git_internal::hash::HashKind::Blake3,
        &blob,
    )
    .expect("parse blob");
    assert_eq!(blob_oid.kind(), git_internal::hash::HashKind::Blake3);

    let log = run_libra_command(&["log", "--oneline"], repo);
    assert_cli_success(&log, "log --oneline");
    let log_text = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_text.contains("blake3 tip"),
        "log should show commit: {log_text}"
    );
}

/// Issue #497: deleting the LAST tracked file leaves the index empty, which
/// must still produce a deletion commit rather than being misreported as
/// "nothing to commit". This mirrors the Git upstream scenario
/// `git rm <last-file> && git commit` and covers the `commit -a` path
/// (the `libra rm` empty-index case).
#[test]
fn test_commit_delete_last_tracked_file_via_commit_all() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // Track exactly one file so removing it empties the index (issue #497).
    std::fs::write(root.join("only.txt"), "only\n").expect("write only.txt");
    assert_cli_success(
        &run_libra_command(&["add", "only.txt"], root),
        "add only.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "baseline", "--no-verify"], root),
        "baseline commit",
    );

    // Stage the deletion of the final tracked file; the index is now empty.
    assert_cli_success(&run_libra_command(&["rm", "only.txt"], root), "rm only.txt");

    // `commit -a` must commit the deletion instead of "nothing to commit".
    let commit_all = run_libra_command(&["commit", "-a", "-m", "delete last", "--no-verify"], root);
    assert_cli_success(&commit_all, "commit -a after deleting last tracked file");

    let log = run_libra_command(&["log", "--oneline"], root);
    assert_cli_success(&log, "log --oneline");
    let log_text = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_text.contains("delete last"),
        "commit should land: {log_text}"
    );

    let ls_tree = run_libra_command(&["ls-tree", "HEAD"], root);
    assert_cli_success(&ls_tree, "ls-tree HEAD");
    assert!(
        !String::from_utf8_lossy(&ls_tree.stdout).contains("only.txt"),
        "only.txt must be removed from HEAD tree"
    );
}

/// Issue #497, second path: `libra add -A && libra commit`. Removing the final
/// tracked file and staging everything must produce a deletion commit, not
/// "nothing to commit".
#[test]
fn test_commit_delete_last_tracked_file_via_add_all() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::write(root.join("only.txt"), "only\n").expect("write only.txt");
    assert_cli_success(
        &run_libra_command(&["add", "only.txt"], root),
        "add only.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "baseline", "--no-verify"], root),
        "baseline commit",
    );

    // Remove the only tracked file from the worktree and stage everything.
    std::fs::remove_file(root.join("only.txt")).expect("remove only.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add -A");

    let commit = run_libra_command(&["commit", "-m", "delete last", "--no-verify"], root);
    assert_cli_success(&commit, "commit after add -A deleting last tracked file");

    let log = run_libra_command(&["log", "--oneline"], root);
    assert_cli_success(&log, "log --oneline");
    let log_text = String::from_utf8_lossy(&log.stdout);
    assert!(
        log_text.contains("delete last"),
        "commit should land: {log_text}"
    );
}

/// WT-07 / issue #476 M-ITA-WRITE W2–W4: intent-to-add entries never enter a
/// commit. Only-ITA refuses like Git's "no changes added"; unrelated staged
/// commits leave the placeholder in the index; `commit -a` commits the real
/// content and clears the flag.
#[test]
fn test_commit_intent_to_add_matrix() {
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit init",
    );
    let init_head = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    // W2: only an intent-to-add entry — refuse, keep HEAD and the entry.
    fs::write(root.join("new.txt"), "real content\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );
    let refused = run_libra_command(&["commit", "-m", "nope", "--no-verify"], root);
    assert_eq!(
        refused.status.code(),
        Some(1),
        "W2 exit: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no changes added to commit"),
        "W2 message: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let head_after = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();
    assert_eq!(head_after, init_head, "W2 HEAD must not move");
    let files = libra_stdout(&["ls-files", "-s"], root);
    assert!(
        files.contains(EMPTY_BLOB) && files.contains("new.txt"),
        "W2 placeholder must remain: {files}"
    );

    // W3: an unrelated staged path commits, but the placeholder does not.
    fs::write(root.join("other.txt"), "other\n").expect("write other");
    assert_cli_success(&run_libra_command(&["add", "other.txt"], root), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], root),
        "commit second",
    );
    let tree = libra_stdout(&["ls-tree", "-r", "--name-only", "HEAD"], root);
    assert!(tree.contains("other.txt"), "W3 commit content: {tree}");
    assert!(
        !tree.contains("new.txt"),
        "W3 must not commit the placeholder: {tree}"
    );
    let files = libra_stdout(&["ls-files", "-s"], root);
    assert!(
        files.contains(EMPTY_BLOB) && files.contains("new.txt"),
        "W3 placeholder must survive the unrelated commit: {files}"
    );

    // W4: `commit -a` stages the real content and commits it.
    fs::write(root.join("new.txt"), "updated content\n").expect("rewrite new");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "auto", "--no-verify"], root),
        "commit -a",
    );
    let tree = libra_stdout(&["ls-tree", "-r", "--name-only", "HEAD"], root);
    assert!(tree.contains("new.txt"), "W4 tree: {tree}");
    let blob = run_libra_command(&["show", "HEAD:new.txt"], root);
    assert_cli_success(&blob, "show HEAD:new.txt");
    assert_eq!(
        String::from_utf8_lossy(&blob.stdout),
        "updated content\n",
        "W4 must commit the real worktree content"
    );
    let files = libra_stdout(&["ls-files", "-s"], root);
    assert!(
        !files.contains(EMPTY_BLOB),
        "W4 must clear the intent-to-add flag: {files}"
    );
}

// ---------------------------------------------------------------------------
// issue #525: stdin message, -S/--gpg-sign, --short, -u, and the classified
// partial-commit options.
// ---------------------------------------------------------------------------

fn commit_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    super::init_repo_via_cli(root);
    super::configure_identity_via_cli(root);
    fs::write(root.join("a.txt"), "a\n").expect("write a");
    super::assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage a");
    repo
}

/// `-F -` reads the whole commit message from standard input.
#[test]
fn commit_message_from_stdin() {
    let repo = commit_fixture();
    let root = repo.path();
    let out = run_libra_command_with_stdin(
        &["commit", "-F", "-"],
        root,
        "stdin subject line\n\nbody paragraph\n",
    );
    super::assert_cli_success(&out, "commit -F -");
    let log = run_libra_command(&["log", "-1", "--format=%B"], root);
    super::assert_cli_success(&log, "log after stdin commit");
    let text = String::from_utf8_lossy(&log.stdout);
    assert!(
        text.contains("stdin subject line") && text.contains("body paragraph"),
        "the whole stdin message must be used: {text}"
    );
}

/// An explicit `-S` forces signing even when commit.gpgSign disables the default.
#[test]
fn commit_gpg_sign_flag_is_accepted() {
    let repo = commit_fixture();
    let root = repo.path();
    super::assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "false"], root),
        "disable default signing",
    );
    for (index, flag) in ["-S", "--gpg-sign"].iter().enumerate() {
        // Restage before each iteration: the previous commit consumed the
        // staged change.
        let file = format!("signed{index}.txt");
        fs::write(root.join(&file), "s\n").expect("write staged file");
        super::assert_cli_success(
            &run_libra_command(&["add", &file], root),
            "stage the fixture",
        );
        let out = run_libra_command(&["commit", flag, "-m", "signed"], root);
        super::assert_cli_success(&out, &format!("commit {flag} -m signed"));
        let log = run_libra_command(&["log", "-1", "--format=%s"], root);
        assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "signed");
        let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
        assert!(
            String::from_utf8_lossy(&raw.stdout).contains("gpgsig"),
            "{flag} must force signing despite commit.gpgSign=false"
        );
    }
    // CS-01a: `-S=<keyid>` selects a matching repository GPG key by fingerprint or
    // 16-hex long key id, and fails closed on an unknown keyid.
    let pub_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], root);
    super::assert_cli_success(&pub_out, "read vault.gpg.pubkey");
    let (repo_pub, _) = {
        use pgp::composed::Deserializable;
        pgp::composed::SignedPublicKey::from_armor_single(pub_out.stdout.as_slice())
            .expect("parse vault.gpg.pubkey")
    };
    let repo_fp = {
        use pgp::types::KeyDetails;
        format!("{:X}", repo_pub.primary_key.fingerprint())
    };
    fs::write(root.join("keyed.txt"), "k\n").expect("write keyed file");
    super::assert_cli_success(
        &run_libra_command(&["add", "keyed.txt"], root),
        "stage keyed",
    );
    let unknown_keyed = run_libra_command(&["commit", "-S=DEADBEEF", "-m", "keyed"], root);
    assert!(
        !unknown_keyed.status.success(),
        "unknown -S=<keyid> must fail closed"
    );
    let keyed_flag = format!("-S={repo_fp}");
    let keyed = run_libra_command(&["commit", &keyed_flag, "-m", "keyed"], root);
    super::assert_cli_success(&keyed, "commit -S=<repo_fp>");
    let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
    assert!(String::from_utf8_lossy(&raw.stdout).contains("gpgsig"));

    for (index, (first, last, signed)) in [
        ("-S", "--no-gpg-sign", false),
        ("--no-gpg-sign", "-S", true),
    ]
    .into_iter()
    .enumerate()
    {
        let file = format!("toggle{index}.txt");
        fs::write(root.join(&file), "toggle\n").expect("write toggle file");
        super::assert_cli_success(&run_libra_command(&["add", &file], root), "stage toggle");
        super::assert_cli_success(
            &run_libra_command(&["commit", first, last, "-m", "toggle"], root),
            "commit with signing toggles",
        );
        let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
        assert_eq!(
            String::from_utf8_lossy(&raw.stdout).contains("gpgsig"),
            signed,
            "last signing toggle must win: {first} {last}"
        );
    }
}

#[test]
fn commit_default_unsigned_and_signing_precedence() {
    let repo = tempdir().expect("tempdir for CS-02 signing precedence");
    let root = repo.path();

    // Default `libra init` generates a vault PGP key + unseal key without setting `vault.signing`.
    super::assert_cli_success(&run_libra_command(&["init"], root), "libra init");
    super::configure_identity_via_cli(root);
    super::assert_cli_success(
        &run_libra_command(&["config", "get", "vault.gpg.pubkey"], root),
        "vault key must be present after default init",
    );
    let cfg_list = run_libra_command(&["config", "--list"], root);
    super::assert_cli_success(&cfg_list, "config --list");
    assert!(
        !String::from_utf8_lossy(&cfg_list.stdout)
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "vault.signing must start unset after default init"
    );

    let commit_has_gpgsig = |file: &str, commit_args: &[&str]| -> bool {
        fs::write(root.join(file), format!("{file}\n")).expect("write staged file");
        super::assert_cli_success(&run_libra_command(&["add", file], root), "add file");
        let out = run_libra_command(commit_args, root);
        super::assert_cli_success(&out, &format!("commit {commit_args:?}"));
        let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
        super::assert_cli_success(&raw, "cat-file -p HEAD");
        String::from_utf8_lossy(&raw.stdout).contains("gpgsig ")
    };

    // AC4: no signing config and no CLI signing flag -> unsigned.
    assert!(
        !commit_has_gpgsig("a.txt", &["commit", "-m", "a"]),
        "AC4: default commit without signing config or flags must not include gpgsig"
    );

    // AC5: explicit `vault.signing=true` on same fixture -> signed (proves vault key is usable).
    super::assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], root),
        "set vault.signing=true",
    );
    assert!(
        commit_has_gpgsig("b.txt", &["commit", "-m", "b"]),
        "AC5: explicit vault.signing=true must produce a gpgsig header"
    );

    // AC6: `commit.gpgSign=false` overrides `vault.signing=true` -> unsigned.
    super::assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "false"], root),
        "set commit.gpgSign=false",
    );
    assert!(
        !commit_has_gpgsig("c.txt", &["commit", "-m", "c"]),
        "AC6: commit.gpgSign=false must override vault.signing=true"
    );

    // AC7: with `commit.gpgSign=false`, `--no-gpg-sign -S` (last CLI flag wins) -> signed.
    assert!(
        commit_has_gpgsig("d.txt", &["commit", "--no-gpg-sign", "-S", "-m", "d"]),
        "AC7: --no-gpg-sign -S must sign despite commit.gpgSign=false"
    );

    // AC8: with `commit.gpgSign=true`, `-S --no-gpg-sign` (last CLI flag wins) -> unsigned.
    super::assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], root),
        "set commit.gpgSign=true",
    );
    assert!(
        !commit_has_gpgsig("e.txt", &["commit", "-S", "--no-gpg-sign", "-m", "e"]),
        "AC8: -S --no-gpg-sign must leave commit unsigned despite commit.gpgSign=true"
    );
}

#[test]
fn commit_gpg_sign_config_alone_signs() {
    let repo = tempdir().expect("tempdir for CS-02a AC5");
    let root = repo.path();

    // Fresh `libra init` has a usable vault key and leaves `vault.signing` unset.
    super::assert_cli_success(&run_libra_command(&["init"], root), "libra init");
    super::configure_identity_via_cli(root);
    super::assert_cli_success(
        &run_libra_command(&["config", "get", "vault.gpg.pubkey"], root),
        "vault key must exist after default init",
    );
    let cfg_list = run_libra_command(&["config", "--list"], root);
    super::assert_cli_success(&cfg_list, "config --list");
    assert!(
        !String::from_utf8_lossy(&cfg_list.stdout)
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "CS-02a AC5: vault.signing must remain unset"
    );

    // Set `commit.gpgSign=true` without setting `vault.signing` or passing CLI signing flags.
    super::assert_cli_success(
        &run_libra_command(&["config", "commit.gpgSign", "true"], root),
        "set commit.gpgSign=true",
    );
    fs::write(root.join("f.txt"), "f\n").expect("write f.txt");
    super::assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add f.txt");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "f"], root),
        "commit -m f with commit.gpgSign=true",
    );
    let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
    super::assert_cli_success(&raw, "cat-file -p HEAD");
    assert!(
        String::from_utf8_lossy(&raw.stdout).contains("gpgsig "),
        "CS-02a AC5: commit.gpgSign=true alone must sign commit without vault.signing:\n{}",
        String::from_utf8_lossy(&raw.stdout)
    );
}

#[test]
fn commit_gpg_sign_without_vault_key_fails_closed() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    super::assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], root),
        "init without vault",
    );
    super::configure_identity_via_cli(root);
    fs::write(root.join("unsigned.txt"), "x\n").expect("write file");
    super::assert_cli_success(&run_libra_command(&["add", "unsigned.txt"], root), "stage");
    let index_before = fs::read(root.join(".libra/index")).expect("read index");
    let out = run_libra_command(&["commit", "-S", "-m", "must sign"], root);
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no unseal key found"),
        "missing key must be reported: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let head = run_libra_command(&["rev-parse", "--verify", "HEAD"], root);
    assert!(
        !head.status.success(),
        "failed signing must not create HEAD"
    );
    assert_eq!(index_before, fs::read(root.join(".libra/index")).unwrap());
}

/// `--short` renders the status preview and never creates a commit.
#[test]
fn commit_short_summary_flag() {
    let repo = commit_fixture();
    let root = repo.path();
    fs::write(root.join("b.txt"), "b\n").expect("write b");
    super::assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "stage b");
    let head_before = run_libra_command(&["rev-parse", "--verify", "HEAD"], root);
    let index_before = fs::read(root.join(".libra/index")).expect("read index");

    let dry = run_libra_command(&["commit", "--short", "--dry-run"], root);
    super::assert_cli_success(&dry, "commit --short --dry-run");
    assert!(
        String::from_utf8_lossy(&dry.stdout).contains("A  b.txt"),
        "the short summary lists staged paths: {}",
        String::from_utf8_lossy(&dry.stdout)
    );

    let preview = run_libra_command(&["commit", "--short", "-m", "short"], root);
    super::assert_cli_success(&preview, "commit --short -m");
    assert!(
        String::from_utf8_lossy(&preview.stdout).contains("A  b.txt"),
        "--short prints the preview: {}",
        String::from_utf8_lossy(&preview.stdout)
    );
    let head_after = run_libra_command(&["rev-parse", "--verify", "HEAD"], root);
    assert_eq!(
        head_before.stdout, head_after.stdout,
        "HEAD must not change"
    );
    assert_eq!(index_before, fs::read(root.join(".libra/index")).unwrap());
}

/// `-u[=<mode>]` validates the mode and controls untracked preview paths.
#[test]
fn commit_untracked_files_flag_is_accepted() {
    let repo = commit_fixture();
    let root = repo.path();
    fs::create_dir(root.join("untracked")).expect("create untracked dir");
    fs::write(root.join("untracked/one.txt"), "1\n").expect("write first untracked");
    fs::write(root.join("untracked/two.txt"), "2\n").expect("write second untracked");
    for (flag, contains, excludes) in [
        ("-uno", "A  a.txt", "??"),
        (
            "--untracked-files=normal",
            "?? untracked/",
            "?? untracked/one.txt",
        ),
        ("-uall", "?? untracked/one.txt", "?? untracked/"),
        ("-u", "?? untracked/two.txt", "?? untracked/"),
    ] {
        let out = run_libra_command(&["commit", "--porcelain", flag], root);
        super::assert_cli_success(&out, &format!("commit --porcelain {flag}"));
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&contains),
            "{flag}: missing {contains}: {text}"
        );
        if excludes == "??" {
            assert!(
                !lines.iter().any(|line| line.starts_with("?? ")),
                "{flag}: unexpected untracked path: {text}"
            );
        } else {
            assert!(
                !lines.contains(&excludes),
                "{flag}: unexpected {excludes}: {text}"
            );
        }
    }
    let invalid = run_libra_command(&["commit", "--porcelain", "-ubogus"], root);
    assert!(!invalid.status.success(), "invalid mode must be rejected");
}

/// Partial-commit option errors are classified cleanly (`LBR-CLI-002` for bare
/// `--only` without paths per CS-15f; `LBR-IO-001` for a missing
/// `--pathspec-from-file` target per CS-15g/CS-15e), and nothing is committed.
#[test]
fn commit_partial_commit_options_are_classified() {
    let repo = commit_fixture();
    let root = repo.path();
    let before = run_libra_command(&["rev-parse", "--verify", "HEAD"], root);
    let index_before = fs::read(root.join(".libra/index")).expect("read staged index");

    let only_out = run_libra_command(&["commit", "--only", "-m", "x"], root);
    assert_eq!(
        only_out.status.code(),
        Some(129),
        "bare --only without paths must return exit 129: {}",
        String::from_utf8_lossy(&only_out.stderr)
    );
    let only_stderr = String::from_utf8_lossy(&only_out.stderr);
    assert!(
        only_stderr.contains("LBR-CLI-002")
            && only_stderr.contains("No paths with --include/--only does not make sense."),
        "bare --only stderr mismatch: {only_stderr}"
    );

    let from_file_out =
        run_libra_command(&["commit", "--pathspec-from-file", "list", "-m", "x"], root);
    assert_eq!(
        from_file_out.status.code(),
        Some(128),
        "--pathspec-from-file on missing file must return exit 128: {}",
        String::from_utf8_lossy(&from_file_out.stderr)
    );
    let from_file_stderr = String::from_utf8_lossy(&from_file_out.stderr);
    assert!(
        from_file_stderr.contains("LBR-IO-001")
            && from_file_stderr.contains("cannot read pathspec file 'list'"),
        "--pathspec-from-file missing file stderr mismatch: {from_file_stderr}"
    );

    let after = run_libra_command(&["rev-parse", "--verify", "HEAD"], root);
    assert_eq!(
        before.stdout, after.stdout,
        "a refused partial commit must not create a commit"
    );
    assert_eq!(index_before, fs::read(root.join(".libra/index")).unwrap());
}

#[test]
fn i1062_consumer_commit_all_does_not_create_representation_only_commit() {
    eol_consumer_commit_all_does_not_create_representation_only_commit(false);
}

#[test]
fn i861_consumer_commit_all_does_not_create_representation_only_commit() {
    eol_consumer_commit_all_does_not_create_representation_only_commit(true);
}

fn eol_consumer_commit_all_does_not_create_representation_only_commit(auto: bool) {
    use super::{
        add_test::{i1062_ok, i1062_run},
        status_test::i1062_committed_scripts,
    };
    let temp = if auto {
        super::status_test::i861_committed_scripts("sha1")
    } else {
        i1062_committed_scripts("sha1")
    };
    let repo = temp.path().join("repo");
    let before = i1062_ok(&repo, &["rev-parse", "HEAD"]);
    let output = i1062_run(
        &repo,
        &["commit", "-a", "--no-verify", "-m", "no content change"],
    );
    assert!(
        !output.status.success(),
        "empty commit must still be rejected: {output:?}"
    );
    assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), before);
    assert_eq!(
        std::fs::read(repo.join("probe.ps1")).unwrap(),
        b"one\r\ntwo\r\n"
    );
    std::fs::write(repo.join("probe.ps1"), b"real change\r\n").unwrap();
    i1062_ok(
        &repo,
        &["commit", "-a", "--no-verify", "-m", "real content change"],
    );
    assert_ne!(i1062_ok(&repo, &["rev-parse", "HEAD"]), before);
}

#[test]
fn commit_trailer_only_message_is_empty() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let trailer_only = p.join("trailer-only.txt");
    fs::write(
        &trailer_only,
        "\n\nSigned-off-by: C O <co@example.com>\n  \n",
    )
    .unwrap();
    let with_body = p.join("with-body.txt");
    fs::write(
        &with_body,
        "subject\n\nSigned-off-by: C O <co@example.com>\n",
    )
    .unwrap();

    fs::write(p.join("a.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage one");
    let empty = run_libra_command(
        &[
            "commit",
            "-F",
            trailer_only.to_str().unwrap(),
            "--no-verify",
        ],
        p,
    );
    assert!(!empty.status.success(), "trailer-only message is empty");
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("LBR-REPO-003"),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );

    let allowed = run_libra_command(
        &[
            "commit",
            "-F",
            trailer_only.to_str().unwrap(),
            "--allow-empty-message",
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&allowed, "allow-empty-message");

    fs::write(p.join("a.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage two");
    let body = run_libra_command(
        &["commit", "-F", with_body.to_str().unwrap(), "--no-verify"],
        p,
    );
    assert_cli_success(&body, "message with body");

    fs::write(p.join("a.txt"), "three\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage three");
    let verbatim = run_libra_command(
        &[
            "commit",
            "--cleanup=verbatim",
            "-F",
            trailer_only.to_str().unwrap(),
            "--no-verify",
        ],
        p,
    );
    assert_cli_success(&verbatim, "verbatim trailer-only");
    let object = run_libra_command(&["cat-file", "commit", "HEAD"], p);
    assert_cli_success(&object, "cat-file");
    let object = String::from_utf8_lossy(&object.stdout).into_owned();
    let message = object
        .split_once("\n\n")
        .map(|(_, message)| message.to_string())
        .expect("commit message");
    let raw = fs::read_to_string(&trailer_only).unwrap();
    let without_one = raw.strip_suffix('\n').unwrap_or(&raw);
    assert!(
        message == raw || message == without_one,
        "verbatim message kept byte-for-byte: {message:?}"
    );
}

#[test]
fn commit_signoff_dedup_and_placement() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "C O"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "co@example.com"], p),
        "email",
    );
    let signoff = "Signed-off-by: C O <co@example.com>";
    let cases = [
        (
            format!("subject\n\n{signoff}\n"),
            format!("subject\n\n{signoff}"),
        ),
        (
            "subject\n\nSigned-off-by: X <x@example.com>\n".to_string(),
            format!("subject\n\nSigned-off-by: X <x@example.com>\n{signoff}"),
        ),
        (
            format!("subject\n\n{signoff}\nSigned-off-by: X <x@example.com>\n"),
            format!("subject\n\n{signoff}\nSigned-off-by: X <x@example.com>\n{signoff}"),
        ),
        (
            "subject\n\n---\nbody\n".to_string(),
            format!("subject\n\n---\nbody\n\n{signoff}"),
        ),
        (
            "single paragraph\n".to_string(),
            format!("single paragraph\n\n{signoff}"),
        ),
    ];
    for (index, (input, expected)) in cases.iter().enumerate() {
        let file = format!("case{index}.txt");
        let msg_path = p.join(format!("msg{index}.txt"));
        fs::write(p.join(&file), format!("{index}\n")).unwrap();
        fs::write(&msg_path, input).unwrap();
        assert_cli_success(&run_libra_command(&["add", &file], p), "stage");
        let out = run_libra_command(
            &[
                "commit",
                "-s",
                "-F",
                msg_path.to_str().unwrap(),
                "--no-gpg-sign",
                "--no-verify",
            ],
            p,
        );
        assert_cli_success(&out, &format!("case {index}"));
        let object = run_libra_command(&["cat-file", "commit", "HEAD"], p);
        assert_cli_success(&object, "cat-file");
        let object = String::from_utf8_lossy(&object.stdout).into_owned();
        let actual = object.split_once("\n\n").map(|(_, m)| m).unwrap_or("");
        let expected = format!("{expected}\n");
        assert_eq!(actual, expected.as_str(), "case {index}");
    }
}

/// CS-01 (#787, #1006): `-S<keyid>` attached parsing, `--gpg-sign=<keyid>`,
/// bare `-S`/`--gpg-sign`, and separated-argument guard (`-S file` leaves
/// `file` in `paths`).
#[test]
fn commit_gpg_sign_keyid_parse_forms() {
    use clap::Parser;

    // AC1: `-Skey` -> `Some(Some("key"))`
    let args = CommitArgs::try_parse_from(["commit", "-Skey"]).expect("parse -Skey");
    assert_eq!(args.gpg_sign, Some(Some("key".to_string())));

    // AC3: `-S"ssh-ed25519 AAAA…"` -> `Some(Some("ssh-ed25519 AAAA…"))`
    let ssh_key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIExampleKeyMaterial";
    let attached_ssh = format!("-S{ssh_key}");
    let args = CommitArgs::try_parse_from(["commit", &attached_ssh]).expect("parse -S<ssh>");
    assert_eq!(args.gpg_sign, Some(Some(ssh_key.to_string())));

    // AC4: `--gpg-sign=K2` -> `Some(Some("K2"))`
    let args =
        CommitArgs::try_parse_from(["commit", "--gpg-sign=K2"]).expect("parse --gpg-sign=K2");
    assert_eq!(args.gpg_sign, Some(Some("K2".to_string())));

    // AC5: bare `-S` -> `Some(None)`
    let args = CommitArgs::try_parse_from(["commit", "-S"]).expect("parse bare -S");
    assert_eq!(args.gpg_sign, Some(None));

    // AC6: bare `--gpg-sign` -> `Some(None)`
    let args = CommitArgs::try_parse_from(["commit", "--gpg-sign"]).expect("parse bare --gpg-sign");
    assert_eq!(args.gpg_sign, Some(None));

    // AC7 & AC8: `-S file` does not swallow `file`; `gpg_sign == Some(None)` and `paths == ["file"]`.
    let args = CommitArgs::try_parse_from(["commit", "-S", "file"]).expect("parse -S file");
    assert_eq!(args.gpg_sign, Some(None));
    assert_eq!(args.paths, vec!["file".to_string()]);
}

/// CS-01 AC2 (#787, #1006): `libra commit -S<F> -m e2e` via the `libra` binary
/// where `F` is the full fingerprint of `vault.gpg.pubkey` computed with the
/// `pgp` crate, producing a commit whose `gpgsig` verifies with that pubkey.
#[test]
fn commit_gpg_sign_attached_keyid_e2e() {
    use pgp::{
        composed::{Deserializable, DetachedSignature, SignedPublicKey},
        types::KeyDetails,
    };

    let repo = commit_fixture();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], root),
        "enable vault.signing",
    );

    let pubkey_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], root);
    assert_cli_success(&pubkey_out, "read vault.gpg.pubkey");
    let pubkey_armor = String::from_utf8_lossy(&pubkey_out.stdout).into_owned();
    let (pubkey, _) =
        SignedPublicKey::from_armor_single(pubkey_armor.as_bytes()).expect("parse vault pubkey");
    let fingerprint = format!("{:X}", pubkey.primary_key.fingerprint());
    assert!(
        !fingerprint.is_empty(),
        "vault.gpg.pubkey must yield a non-empty fingerprint"
    );

    fs::write(root.join("e2e_signed.txt"), "signed content\n").expect("write staged file");
    assert_cli_success(
        &run_libra_command(&["add", "e2e_signed.txt"], root),
        "stage e2e_signed.txt",
    );

    let attached_flag = format!("-S{fingerprint}");
    let out = run_libra_command(&["commit", &attached_flag, "-m", "e2e"], root);
    assert_cli_success(&out, "libra commit -S<F> -m e2e");

    let raw_out = run_libra_command(&["cat-file", "commit", "HEAD"], root);
    assert_cli_success(&raw_out, "cat-file commit HEAD");
    let raw_commit = String::from_utf8_lossy(&raw_out.stdout).into_owned();
    let (headers, body) = raw_commit
        .split_once("\n\n")
        .expect("commit object has headers and body");

    let mut unsigned_headers: Vec<&str> = Vec::new();
    let mut armor_lines: Vec<&str> = Vec::new();
    let mut in_gpgsig = false;
    for line in headers.lines() {
        if let Some(first) = line.strip_prefix("gpgsig ") {
            in_gpgsig = true;
            armor_lines.push(first);
        } else if in_gpgsig {
            if let Some(cont) = line.strip_prefix(' ') {
                armor_lines.push(cont);
            } else {
                in_gpgsig = false;
                unsigned_headers.push(line);
            }
        } else {
            unsigned_headers.push(line);
        }
    }
    assert!(
        !armor_lines.is_empty(),
        "commit must contain a gpgsig header:\n{raw_commit}"
    );

    let armor = format!("{}\n", armor_lines.join("\n"));
    let payload = format!("{}\n\n{}", unsigned_headers.join("\n"), body);
    let (sig, _) = DetachedSignature::from_armor_single(armor.as_bytes())
        .expect("parse embedded gpgsig armor");
    let verified = sig.verify(&pubkey, payload.as_bytes()).is_ok()
        || pubkey
            .public_subkeys
            .iter()
            .any(|sub| sig.verify(sub, payload.as_bytes()).is_ok());
    assert!(
        verified,
        "gpgsig must verify against the repository default vault.gpg.pubkey"
    );
}

/// CS-01a AC1–AC6 (#787, #1006): `-S<keyid>` selects among the repository's
/// vault-generated key (G) and ADR-VG-12 imported key (I) by full fingerprint
/// or 16-hex lowercase long key id, and fails closed with `LBR-AUTH-001` (and
/// V-6 SNAP-EQ) on unknown keyid.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn commit_gpg_sign_keyid_selects_key() {
    use pgp::{
        composed::{Deserializable, DetachedSignature, SignedPublicKey},
        types::KeyDetails,
    };

    use super::snapshot::{SnapCompareOptions, assert_snap_eq, capture_snapshot};

    fn verify_commit_with_pubkey(root: &Path, pubkey: &SignedPublicKey) -> bool {
        let raw_out = run_libra_command(&["cat-file", "commit", "HEAD"], root);
        assert_cli_success(&raw_out, "cat-file commit HEAD");
        let raw_commit = String::from_utf8_lossy(&raw_out.stdout).into_owned();
        let (headers, body) = raw_commit
            .split_once("\n\n")
            .expect("commit object has headers and body");

        let mut unsigned_headers: Vec<&str> = Vec::new();
        let mut armor_lines: Vec<&str> = Vec::new();
        let mut in_gpgsig = false;
        for line in headers.lines() {
            if let Some(first) = line.strip_prefix("gpgsig ") {
                in_gpgsig = true;
                armor_lines.push(first);
            } else if in_gpgsig {
                if let Some(cont) = line.strip_prefix(' ') {
                    armor_lines.push(cont);
                } else {
                    in_gpgsig = false;
                    unsigned_headers.push(line);
                }
            } else {
                unsigned_headers.push(line);
            }
        }
        assert!(
            !armor_lines.is_empty(),
            "commit must contain a gpgsig header:\n{raw_commit}"
        );

        let armor = format!("{}\n", armor_lines.join("\n"));
        let payload = format!("{}\n\n{}", unsigned_headers.join("\n"), body);
        let (sig, _) = DetachedSignature::from_armor_single(armor.as_bytes())
            .expect("parse embedded gpgsig armor");
        sig.verify(pubkey, payload.as_bytes()).is_ok()
            || pubkey
                .public_subkeys
                .iter()
                .any(|sub| sig.verify(sub, payload.as_bytes()).is_ok())
    }

    fn setup_dual_key_repo() -> (
        tempfile::TempDir,
        SignedPublicKey,
        String,
        SignedPublicKey,
        String,
    ) {
        let repo = commit_fixture();
        let root = repo.path();

        // Capture vault-generated key G before import.
        let g_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], root);
        assert_cli_success(&g_out, "read generated pubkey G");
        let g_armor = String::from_utf8_lossy(&g_out.stdout).into_owned();
        let (g_pub, _) =
            SignedPublicKey::from_armor_single(g_armor.as_bytes()).expect("parse pubkey G");
        let g_fp = format!("{:X}", g_pub.primary_key.fingerprint());

        // Import key I from CS-01a fixture (`vault.gpg.source=imported`).
        let secret_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/cs-01-signing/imported-secret.asc"
        );
        let import_out = run_libra_command(
            &[
                "config",
                "import-gpg-key",
                "--replace",
                "--file",
                secret_path,
            ],
            root,
        );
        assert_cli_success(&import_out, "import key I");

        let i_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], root);
        assert_cli_success(&i_out, "read imported pubkey I");
        let i_armor = String::from_utf8_lossy(&i_out.stdout).into_owned();
        let (i_pub, _) =
            SignedPublicKey::from_armor_single(i_armor.as_bytes()).expect("parse pubkey I");
        let i_fp = format!("{:X}", i_pub.primary_key.fingerprint());
        assert_ne!(g_fp, i_fp, "G and I must have distinct fingerprints");

        (repo, g_pub, g_fp, i_pub, i_fp)
    }

    // Fixture 1: both G and I exist, `vault.gpg.source=imported` (default signer = I).
    let (repo1, g_pub, g_fp, i_pub, _i_fp) = setup_dual_key_repo();
    let root1 = repo1.path();

    // AC1 & AC5: `-S<G full fingerprint>` signs with G (and fails verification with I).
    fs::write(root1.join("f_ac1.txt"), "ac1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f_ac1.txt"], root1), "add ac1");
    let flag_g_fp = format!("-S{g_fp}");
    let out = run_libra_command(&["commit", &flag_g_fp, "-m", "a"], root1);
    assert_cli_success(&out, "AC1 commit -S<G_fp>");
    assert!(
        verify_commit_with_pubkey(root1, &g_pub),
        "AC1: commit signed with -S<G_fp> must verify with G's pubkey"
    );
    assert!(
        !verify_commit_with_pubkey(root1, &i_pub),
        "AC5: AC1 commit must NOT verify with I's pubkey"
    );

    // AC2: `-S<G 16-char lowercase long key id>` signs with G.
    let g_long_lower = g_fp[g_fp.len() - 16..].to_ascii_lowercase();
    fs::write(root1.join("f_ac2.txt"), "ac2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f_ac2.txt"], root1), "add ac2");
    let flag_g_long = format!("-S{g_long_lower}");
    let out = run_libra_command(&["commit", &flag_g_long, "-m", "b"], root1);
    assert_cli_success(&out, "AC2 commit -S<G_long_lower>");
    assert!(
        verify_commit_with_pubkey(root1, &g_pub),
        "AC2: commit signed with 16-hex lowercase long key id must verify with G's pubkey"
    );

    // AC4: bare `-S` uses default signer (I in fixture 1).
    fs::write(root1.join("f_ac4.txt"), "ac4\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f_ac4.txt"], root1), "add ac4");
    let out = run_libra_command(&["commit", "-S", "-m", "c"], root1);
    assert_cli_success(&out, "AC4 commit -S");
    assert!(
        verify_commit_with_pubkey(root1, &i_pub),
        "AC4: bare -S in fixture 1 must verify with default key I"
    );

    // AC6: unknown keyid fails closed with `LBR-AUTH-001` and V-6 SNAP-EQ.
    fs::write(root1.join("f_ac6.txt"), "ac6\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f_ac6.txt"], root1), "add ac6");
    let snap_before = capture_snapshot(root1).await.expect("snap before AC6");
    let out = run_libra_command_with_env(
        &["commit", "-SDEADBEEF00001111", "-m", "d"],
        root1,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!out.status.success(), "AC6: unknown keyid must fail closed");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        report.error_code, "LBR-AUTH-001",
        "AC6: unknown keyid must fail with LBR-AUTH-001, got: {:?}",
        report
    );
    let snap_after = capture_snapshot(root1).await.expect("snap after AC6");
    assert_snap_eq(
        &snap_before,
        &snap_after,
        &SnapCompareOptions::failed_command("commit"),
    );

    // Fixture 2: both G and I exist, `vault.gpg.source=generated` (default signer = G).
    let (repo2, g_pub2, _g_fp2, i_pub2, i_fp2) = setup_dual_key_repo();
    let root2 = repo2.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.gpg.source", "generated"], root2),
        "switch source to generated",
    );

    // AC3: `-S<I full fingerprint>` signs with I even when default is G.
    fs::write(root2.join("f_ac3.txt"), "ac3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f_ac3.txt"], root2), "add ac3");
    let flag_i_fp = format!("-S{i_fp2}");
    let out = run_libra_command(&["commit", &flag_i_fp, "-m", "e"], root2);
    assert_cli_success(&out, "AC3 commit -S<I_fp>");
    assert!(
        verify_commit_with_pubkey(root2, &i_pub2),
        "AC3: commit signed with -S<I_fp> in fixture 2 must verify with I's pubkey"
    );
    assert!(
        !verify_commit_with_pubkey(root2, &g_pub2),
        "AC3 control: commit signed with -S<I_fp> must NOT verify with G's pubkey"
    );
}

/// CS-19 AC1–AC8 (#777): `libra commit --amend` copies notes according to
/// `notes.rewrite.amend` (default `true`) and `notes.rewriteRef`, rejects refs
/// outside `refs/notes/` with Git's warning, concatenates when the target OID
/// already carries a note, and satisfies SNAP-Δ on every case.
///
/// Expected concatenated note bytes measured with upstream Git 2.56.0
/// (`notes.c:combine_notes_concatenate`) via `git notes add -m t1 <new_oid>` +
/// `git commit --amend -m amended` on a commit bearing note `n1`: `"t1\n\nn1\n"`.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn commit_amend_notes_rewrite() {
    use super::snapshot::{
        NoteRow, RepoSnapshot, SnapCompareOptions, capture_snapshot, diff_snapshots,
    };

    const EXPECTED_CONCATENATED: &str = "t1\n\nn1\n";

    fn run_iso(args: &[&str], cwd: &Path, env_root: &Path) -> std::process::Output {
        let home = env_root.join("home");
        let global_db = env_root.join("global.db");
        let system_db = env_root.join("system.db");
        let _ = fs::create_dir_all(&home);
        let home_s = home.to_string_lossy().into_owned();
        let global_s = global_db.to_string_lossy().into_owned();
        let system_s = system_db.to_string_lossy().into_owned();
        run_libra_command_with_env(
            args,
            cwd,
            &[
                ("HOME", &home_s),
                ("XDG_CONFIG_HOME", &home_s),
                ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
                ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
                ("LIBRA_COMMITTER_NAME", "Notes Tester"),
                ("LIBRA_COMMITTER_EMAIL", "notes@example.com"),
                ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                ("GIT_COMMITTER_DATE", "1700000000 +0000"),
            ],
        )
    }

    /// Build a fixture repo with:
    /// - unrelated commit `c0` carrying note `m1` in `refs/notes/commits`
    /// - HEAD commit `c1` carrying note `n1` in `refs/notes/commits`
    fn make_notes_fixture(env_root: &Path, repo: &Path) -> (String, String) {
        fs::create_dir_all(repo).unwrap();
        assert_cli_success(&run_iso(&["init"], repo, env_root), "init");
        assert_cli_success(
            &run_iso(&["config", "user.name", "Notes Tester"], repo, env_root),
            "user.name",
        );
        assert_cli_success(
            &run_iso(
                &["config", "user.email", "notes@example.com"],
                repo,
                env_root,
            ),
            "user.email",
        );
        fs::write(repo.join("f.txt"), "v0\n").unwrap();
        assert_cli_success(&run_iso(&["add", "f.txt"], repo, env_root), "add v0");
        assert_cli_success(
            &run_iso(&["commit", "--no-gpg-sign", "-m", "base"], repo, env_root),
            "commit c0",
        );
        let c0 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], repo, env_root).stdout)
            .trim()
            .to_string();
        assert_cli_success(
            &run_iso(&["notes", "add", "-m", "m1", &c0], repo, env_root),
            "add note m1 on c0",
        );

        fs::write(repo.join("f.txt"), "v1\n").unwrap();
        assert_cli_success(&run_iso(&["add", "f.txt"], repo, env_root), "add v1");
        assert_cli_success(
            &run_iso(&["commit", "--no-gpg-sign", "-m", "orig"], repo, env_root),
            "commit c1",
        );
        let c1 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], repo, env_root).stdout)
            .trim()
            .to_string();
        assert_cli_success(
            &run_iso(&["notes", "add", "-m", "n1", &c1], repo, env_root),
            "add note n1 on c1",
        );
        (c0, c1)
    }

    /// Collect exact operation-v2 view manifest/facet/snapshot metadata blob OIDs
    /// referenced by newly created `operation` rows (so ⑤/⑧ delta checks remain
    /// airtight against any spurious commit, tree, tag, or note blob).
    fn collect_new_oplog_metadata_oids(
        repo: &Path,
        before: &RepoSnapshot,
        after: &RepoSnapshot,
    ) -> std::collections::BTreeSet<String> {
        use std::str::FromStr;

        use libra::internal::operation::view::{RepoViewV2, WorkspaceSnapshotV2};

        let before_op_ids: std::collections::BTreeSet<&str> = before
            .operation_log
            .operations
            .iter()
            .map(|op| op.op_id.as_str())
            .collect();
        let storage =
            libra::utils::client_storage::ClientStorage::try_init(repo.join(".libra/objects"))
                .expect("open objects for op-log view inspection");
        let mut oids = std::collections::BTreeSet::new();
        for op in &after.operation_log.operations {
            if before_op_ids.contains(op.op_id.as_str()) {
                continue;
            }
            if let Some(pred) = &op.predecessor_map_oid {
                oids.insert(pred.clone());
            }
            for view_oid in [&op.pre_view_oid, &op.post_view_oid] {
                if view_oid.chars().all(|c| c == '0') {
                    continue;
                }
                oids.insert(view_oid.clone());
                let Ok(oid) = git_internal::hash::ObjectHash::from_str(view_oid) else {
                    continue;
                };
                let Ok(bytes) = storage.get(&oid) else {
                    continue;
                };
                let Ok(view) = RepoViewV2::from_canonical_bytes(&bytes) else {
                    continue;
                };
                oids.insert(view.refs_facet_oid.to_string());
                for facet_oid in view.extension_facets.values() {
                    oids.insert(facet_oid.to_string());
                }
                for ws_oid in view.workspaces.values() {
                    oids.insert(ws_oid.to_string());
                    if let Ok(ws_bytes) = storage.get(ws_oid)
                        && let Ok(ws) = WorkspaceSnapshotV2::from_canonical_bytes(&ws_bytes)
                    {
                        oids.insert(ws.raw_index_blob_oid.to_string());
                        oids.insert(ws.untracked_manifest_oid.to_string());
                        if let Some(sparse) = ws.sparse_facet_oid {
                            oids.insert(sparse.to_string());
                        }
                        if let Some(seq) = ws.sequencer_facet_oid {
                            oids.insert(seq.to_string());
                        }
                    }
                }
            }
        }
        oids
    }

    /// Assert SNAP-Δ for an amend that only changes ① main branch ref, ② its
    /// reflog, ⑤ new commit (+ optional extra blob, plus op-log view metadata blobs),
    /// ⑧ corresponding loose files, and ⑨ notes rows as specified by `expected_notes`.
    fn assert_amend_snap_delta(
        repo: &Path,
        before: &RepoSnapshot,
        after: &RepoSnapshot,
        new_commit_oid: &str,
        allowed_extra_blob_oid: Option<&str>,
        expected_notes: &[(&str, &str, &str)], // (notes_ref, object, blob)
        label: &str,
    ) {
        // Check unchanged components: symbolic_refs, ③ index, ④ worktree, ⑥ config, ⑦ op-log (unified)
        let mut normalized_after = after.clone();

        // ① Only the `main` Branch ref commit should move to `new_commit_oid`.
        let mut expected_refs = before.refs.clone();
        let mut moved = false;
        for r in &mut expected_refs {
            if r.kind == "Branch" && r.name.as_deref() == Some("main") && r.remote.is_none() {
                r.commit = Some(new_commit_oid.to_string());
                moved = true;
            }
        }
        assert!(moved, "{label}: main branch row must exist");
        assert_eq!(after.refs, expected_refs, "{label}: ① refs delta mismatch");
        normalized_after.refs = before.refs.clone();

        // ② Only reflog entries pointing to `new_commit_oid` (HEAD / refs/heads/main) may be appended.
        assert!(
            after.reflog.len() > before.reflog.len(),
            "{label}: ② reflog must grow"
        );
        assert_eq!(
            &after.reflog[..before.reflog.len()],
            before.reflog.as_slice(),
            "{label}: ② existing reflog entries must not change"
        );
        for entry in &after.reflog[before.reflog.len()..] {
            assert_eq!(
                entry.new_oid, new_commit_oid,
                "{label}: ② unexpected reflog entry: {entry:?}"
            );
        }
        normalized_after.reflog = before.reflog.clone();

        // ⑤ & ⑧ Only `new_commit_oid` (type commit), optional `allowed_extra_blob_oid` (type blob),
        // and operation-v2 view/facet metadata blobs referenced by the newly added operation row
        // may be added as new loose objects.
        let mut expected_new_oids = std::collections::BTreeSet::new();
        expected_new_oids.insert(new_commit_oid.to_string());
        if let Some(blob_oid) = allowed_extra_blob_oid {
            expected_new_oids.insert(blob_oid.to_string());
        }
        let oplog_meta_oids = collect_new_oplog_metadata_oids(repo, before, after);
        for oid in &oplog_meta_oids {
            if !before.objects.contains_key(oid) {
                assert_eq!(
                    after.objects.get(oid).map(|o| o.obj_type.as_str()),
                    Some("blob"),
                    "{label}: op-log metadata object {oid} must be a blob"
                );
                expected_new_oids.insert(oid.clone());
            }
        }
        for (oid, info) in &before.objects {
            assert_eq!(
                after.objects.get(oid),
                Some(info),
                "{label}: ⑤ existing object {oid} mutated"
            );
        }
        let actual_new_oids: std::collections::BTreeSet<String> = after
            .objects
            .keys()
            .filter(|k| !before.objects.contains_key(*k))
            .cloned()
            .collect();
        assert_eq!(
            actual_new_oids, expected_new_oids,
            "{label}: ⑤ new objects set mismatch"
        );
        assert_eq!(
            after.objects[new_commit_oid].obj_type, "commit",
            "{label}: new commit object type"
        );
        if let Some(blob_oid) = allowed_extra_blob_oid {
            assert_eq!(
                after.objects[blob_oid].obj_type, "blob",
                "{label}: merged note object type"
            );
        }
        assert_eq!(
            after.pack_files, before.pack_files,
            "{label}: ⑧ pack_files must not change"
        );
        for (rel, hash) in &before.loose_files {
            assert_eq!(
                after.loose_files.get(rel),
                Some(hash),
                "{label}: ⑧ existing loose file {rel} mutated"
            );
        }
        let actual_new_loose_oids: std::collections::BTreeSet<String> = after
            .loose_files
            .keys()
            .filter(|k| !before.loose_files.contains_key(*k))
            .map(|k| k.replace('/', ""))
            .collect();
        assert_eq!(
            actual_new_loose_oids, expected_new_oids,
            "{label}: ⑧ new loose files must correspond 1-to-1 with ⑤"
        );
        normalized_after.objects = before.objects.clone();
        normalized_after.loose_files = before.loose_files.clone();

        // ⑨ Notes table exact rows (ignoring autoincrement id).
        let mut actual_notes: Vec<(String, String, String)> = after
            .notes
            .iter()
            .map(|n: &NoteRow| (n.notes_ref.clone(), n.object.clone(), n.blob.clone()))
            .collect();
        actual_notes.sort();
        let mut want_notes: Vec<(String, String, String)> = expected_notes
            .iter()
            .map(|(r, o, b)| ((*r).to_string(), (*o).to_string(), (*b).to_string()))
            .collect();
        want_notes.sort();
        assert_eq!(actual_notes, want_notes, "{label}: ⑨ notes rows mismatch");
        normalized_after.notes = before.notes.clone();

        let diffs = diff_snapshots(
            before,
            &normalized_after,
            &SnapCompareOptions::succeeded_command("commit"),
        );
        assert!(
            diffs.is_empty(),
            "{label}: unexpected SNAP-Δ diffs:\n{}",
            diffs.join("\n")
        );
    }

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");

    // --- AC1 & AC2: default notes.rewrite.amend (unset => true) + notes.rewriteRef=refs/notes/commits ---
    let repo1 = tmp.path().join("r1");
    let (c0_1, c1_1) = make_notes_fixture(&env_root, &repo1);
    assert_cli_success(
        &run_iso(
            &["config", "notes.rewriteRef", "refs/notes/commits"],
            &repo1,
            &env_root,
        ),
        "set notes.rewriteRef",
    );
    let snap_b1 = capture_snapshot(&repo1).await.expect("snap_b1");
    let m1_blob = snap_b1
        .notes
        .iter()
        .find(|n| n.object == c0_1)
        .expect("m1 note row")
        .blob
        .clone();
    let n1_blob = snap_b1
        .notes
        .iter()
        .find(|n| n.object == c1_1)
        .expect("n1 note row")
        .blob
        .clone();
    let out1 = run_iso(
        &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
        &repo1,
        &env_root,
    );
    assert_cli_success(&out1, "AC1 amend");
    let new1 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo1, &env_root).stdout)
        .trim()
        .to_string();
    let show1 = run_iso(&["notes", "show", &new1], &repo1, &env_root);
    assert_cli_success(&show1, "AC1 notes show");
    assert_eq!(
        String::from_utf8_lossy(&show1.stdout),
        "n1",
        "AC1: new commit must carry copied note n1"
    );
    let snap_a1 = capture_snapshot(&repo1).await.expect("snap_a1");
    assert_amend_snap_delta(
        &repo1,
        &snap_b1,
        &snap_a1,
        &new1,
        None,
        &[
            ("refs/notes/commits", &c0_1, &m1_blob),
            ("refs/notes/commits", &c1_1, &n1_blob),
            ("refs/notes/commits", &new1, &n1_blob),
        ],
        "AC2",
    );

    // --- AC3: notes.rewrite.amend=false ---
    let repo3 = tmp.path().join("r3");
    let (c0_3, c1_3) = make_notes_fixture(&env_root, &repo3);
    assert_cli_success(
        &run_iso(
            &["config", "notes.rewriteRef", "refs/notes/commits"],
            &repo3,
            &env_root,
        ),
        "set rewriteRef",
    );
    assert_cli_success(
        &run_iso(
            &["config", "notes.rewrite.amend", "false"],
            &repo3,
            &env_root,
        ),
        "disable notes.rewrite.amend",
    );
    let snap_b3 = capture_snapshot(&repo3).await.expect("snap_b3");
    assert_cli_success(
        &run_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
            &repo3,
            &env_root,
        ),
        "AC3 amend",
    );
    let new3 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo3, &env_root).stdout)
        .trim()
        .to_string();
    let snap_a3 = capture_snapshot(&repo3).await.expect("snap_a3");
    assert_amend_snap_delta(
        &repo3,
        &snap_b3,
        &snap_a3,
        &new3,
        None,
        &[
            ("refs/notes/commits", &c0_3, &m1_blob),
            ("refs/notes/commits", &c1_3, &n1_blob),
        ],
        "AC3",
    );

    // --- AC4: notes.rewriteRef unset ---
    let repo4 = tmp.path().join("r4");
    let (c0_4, c1_4) = make_notes_fixture(&env_root, &repo4);
    let snap_b4 = capture_snapshot(&repo4).await.expect("snap_b4");
    assert_cli_success(
        &run_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
            &repo4,
            &env_root,
        ),
        "AC4 amend",
    );
    let new4 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo4, &env_root).stdout)
        .trim()
        .to_string();
    let snap_a4 = capture_snapshot(&repo4).await.expect("snap_a4");
    assert_amend_snap_delta(
        &repo4,
        &snap_b4,
        &snap_a4,
        &new4,
        None,
        &[
            ("refs/notes/commits", &c0_4, &m1_blob),
            ("refs/notes/commits", &c1_4, &n1_blob),
        ],
        "AC4",
    );

    // --- AC5 & AC6: notes.rewriteRef=refs/heads/main (outside refs/notes/) ---
    let repo5 = tmp.path().join("r5");
    let (c0_5, c1_5) = make_notes_fixture(&env_root, &repo5);
    assert_cli_success(
        &run_iso(
            &["config", "notes.rewriteRef", "refs/heads/main"],
            &repo5,
            &env_root,
        ),
        "set invalid rewriteRef",
    );
    let snap_b5 = capture_snapshot(&repo5).await.expect("snap_b5");
    let out5 = run_iso(
        &["commit", "--no-gpg-sign", "--amend", "-m", "y"],
        &repo5,
        &env_root,
    );
    assert_cli_success(&out5, "AC5 amend");
    let stderr5 = String::from_utf8_lossy(&out5.stderr);
    assert!(
        stderr5.contains("Refusing to rewrite notes in refs/heads/main (outside of refs/notes/)"),
        "AC5: expected outside-refs/notes warning in stderr, got:\n{stderr5}"
    );
    let new5 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo5, &env_root).stdout)
        .trim()
        .to_string();
    let snap_a5 = capture_snapshot(&repo5).await.expect("snap_a5");
    assert_amend_snap_delta(
        &repo5,
        &snap_b5,
        &snap_a5,
        &new5,
        None,
        &[
            ("refs/notes/commits", &c0_5, &m1_blob),
            ("refs/notes/commits", &c1_5, &n1_blob),
        ],
        "AC6",
    );

    // --- AC7 & AC8: pre-existing note `t1` on the predicted new commit OID -> concatenate ---
    // Step 1: Compute the exact new commit OID in an independent fixture copy with identical dates.
    let repo7_probe = tmp.path().join("r7-probe");
    let (_c0_p, _c1_p) = make_notes_fixture(&env_root, &repo7_probe);
    assert_cli_success(
        &run_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "concat-target"],
            &repo7_probe,
            &env_root,
        ),
        "probe amend",
    );
    let predicted_new_oid =
        String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo7_probe, &env_root).stdout)
            .trim()
            .to_string();

    // Step 2: Build the tested repo, seed a pre-existing note row `(refs/notes/commits, predicted_new_oid, t1_blob)`
    // in the notes table + object store, then run amend.
    let repo7 = tmp.path().join("r7");
    let (c0_7, c1_7) = make_notes_fixture(&env_root, &repo7);
    assert_cli_success(
        &run_iso(
            &["config", "notes.rewriteRef", "refs/notes/commits"],
            &repo7,
            &env_root,
        ),
        "set rewriteRef on r7",
    );
    // Persist blob `t1` and insert `(refs/notes/commits, predicted_new_oid, t1_blob)` directly
    // (the commit object `predicted_new_oid` does not exist in `r7` yet prior to amend).
    let t1_blob_obj = git_internal::internal::object::blob::Blob::from_content("t1");
    let t1_blob_oid = t1_blob_obj.id.to_string();
    {
        use git_internal::internal::object::ObjectTrait;
        use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
        let storage =
            libra::utils::client_storage::ClientStorage::try_init(repo7.join(".libra/objects"))
                .unwrap();
        storage
            .put(&t1_blob_obj.id, &t1_blob_obj.data, t1_blob_obj.get_type())
            .unwrap();
        let db_url = format!("sqlite://{}", repo7.join(".libra/libra.db").display());
        let db = Database::connect(&db_url).await.unwrap();
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO notes (notes_ref, object, blob) VALUES (?, ?, ?)",
            [
                "refs/notes/commits".into(),
                predicted_new_oid.clone().into(),
                t1_blob_oid.clone().into(),
            ],
        ))
        .await
        .unwrap();
        let _ = db.close().await;
    }

    let snap_b7 = capture_snapshot(&repo7).await.expect("snap_b7");
    let out7 = run_iso(
        &["commit", "--no-gpg-sign", "--amend", "-m", "concat-target"],
        &repo7,
        &env_root,
    );
    assert_cli_success(&out7, "AC7 amend");
    let new7 = String::from_utf8_lossy(&run_iso(&["rev-parse", "HEAD"], &repo7, &env_root).stdout)
        .trim()
        .to_string();
    assert_eq!(
        new7, predicted_new_oid,
        "AC7: amended commit OID must equal predicted OID"
    );
    let show7 = run_iso(&["notes", "show", &new7], &repo7, &env_root);
    assert_cli_success(&show7, "AC7 notes show");
    assert_eq!(
        String::from_utf8_lossy(&show7.stdout),
        EXPECTED_CONCATENATED,
        "AC7: concatenated note bytes must match pinned Git concatenate output"
    );
    let merged_blob_oid =
        git_internal::internal::object::blob::Blob::from_content(EXPECTED_CONCATENATED)
            .id
            .to_string();
    let snap_a7 = capture_snapshot(&repo7).await.expect("snap_a7");
    assert_amend_snap_delta(
        &repo7,
        &snap_b7,
        &snap_a7,
        &new7,
        Some(&merged_blob_oid),
        &[
            ("refs/notes/commits", &c0_7, &m1_blob),
            ("refs/notes/commits", &c1_7, &n1_blob),
            ("refs/notes/commits", &new7, &merged_blob_oid),
        ],
        "AC8",
    );
}

// ============================================================================
// Issue #673 (I673-01): Naive local signature dates (`YYYY-MM-DD HH:MM[:SS]`)
// ============================================================================

fn init_date_test_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Date Tester"], repo.path()),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "date@example.com"], repo.path()),
        "config user.email",
    );
    fs::write(repo.path().join("init.txt"), "hello\n").expect("write init.txt");
    assert_cli_success(
        &run_libra_command(&["add", "init.txt"], repo.path()),
        "add init.txt",
    );
    repo
}

fn extract_sig_ts_and_offset(repo: &Path, header_prefix: &str) -> (String, String) {
    let cat = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&cat, "cat-file -p HEAD");
    let body = String::from_utf8_lossy(&cat.stdout);
    let line = body
        .lines()
        .find(|l| l.starts_with(header_prefix))
        .unwrap_or_else(|| panic!("missing {header_prefix} line in:\n{body}"));
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert!(parts.len() >= 2, "malformed signature line: {line}");
    let offset = parts[parts.len() - 1].to_string();
    let ts = parts[parts.len() - 2].to_string();
    (ts, offset)
}

const SHANGHAI_2005_05_27_22_00: &str = "1117202400";
const SHANGHAI_2005_05_27_22_00_17: &str = "1117202417";

#[test]
fn date_committer_minutes_exits_zero() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_COMMITTER_DATE", "2005-05-27 22:00"),
        ],
    );
    assert_cli_success(&out, "AC1 committer minutes");
}

#[test]
fn date_committer_minutes_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_COMMITTER_DATE", "2005-05-27 22:00"),
        ],
    );
    assert_cli_success(&out, "AC2 committer minutes");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "committer ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00);
}

#[test]
fn date_committer_minutes_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_COMMITTER_DATE", "2005-05-27 22:00"),
        ],
    );
    assert_cli_success(&out, "AC3 committer minutes");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "committer ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_author_env_minutes_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_AUTHOR_DATE", "2005-05-27 22:00"),
        ],
    );
    assert_cli_success(&out, "AC4 author env minutes");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00);
}

#[test]
fn date_author_env_minutes_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_AUTHOR_DATE", "2005-05-27 22:00"),
        ],
    );
    assert_cli_success(&out, "AC5 author env minutes");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_flag_minutes_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "--date", "2005-05-27 22:00", "-m", "initial"],
        repo.path(),
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&out, "AC6 --date minutes");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00);
}

#[test]
fn date_flag_minutes_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "--date", "2005-05-27 22:00", "-m", "initial"],
        repo.path(),
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&out, "AC7 --date minutes");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_committer_seconds_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_COMMITTER_DATE", "2005-05-27 22:00:17"),
        ],
    );
    assert_cli_success(&out, "AC8 committer seconds");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "committer ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00_17);
}

#[test]
fn date_committer_seconds_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_COMMITTER_DATE", "2005-05-27 22:00:17"),
        ],
    );
    assert_cli_success(&out, "AC9 committer seconds");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "committer ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_author_env_seconds_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_AUTHOR_DATE", "2005-05-27 22:00:17"),
        ],
    );
    assert_cli_success(&out, "AC10 author env seconds");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00_17);
}

#[test]
fn date_author_env_seconds_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "Asia/Shanghai"),
            ("GIT_AUTHOR_DATE", "2005-05-27 22:00:17"),
        ],
    );
    assert_cli_success(&out, "AC11 author env seconds");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_flag_seconds_writes_timestamp() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "--date", "2005-05-27 22:00:17", "-m", "initial"],
        repo.path(),
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&out, "AC12 --date seconds");
    let (ts, _) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(ts, SHANGHAI_2005_05_27_22_00_17);
}

#[test]
fn date_flag_seconds_writes_offset() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "--date", "2005-05-27 22:00:17", "-m", "initial"],
        repo.path(),
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&out, "AC13 --date seconds");
    let (_, offset) = extract_sig_ts_and_offset(repo.path(), "author ");
    assert_eq!(offset, "+0800");
}

#[test]
fn date_dst_gap_exits_129() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "America/New_York"),
            ("GIT_COMMITTER_DATE", "2024-03-10 02:30"),
        ],
    );
    assert_eq!(out.status.code(), Some(129), "AC14 DST gap must exit 129");
}

#[test]
fn date_dst_gap_uses_cli_error_code() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "America/New_York"),
            ("GIT_COMMITTER_DATE", "2024-03-10 02:30"),
        ],
    );
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn date_dst_gap_reports_nonexistent_local_time() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "America/New_York"),
            ("GIT_COMMITTER_DATE", "2024-03-10 02:30"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "invalid GIT_COMMITTER_DATE date '2024-03-10 02:30': local time does not exist"
        ),
        "AC16 unexpected stderr:\n{stderr}"
    );
}

#[test]
fn date_dst_gap_creates_no_commit() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[
            ("TZ", "America/New_York"),
            ("GIT_COMMITTER_DATE", "2024-03-10 02:30"),
        ],
    );
    assert!(!out.status.success());
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert!(
        !head.status.success(),
        "AC17 HEAD must remain unborn after DST gap failure"
    );
}

#[test]
fn date_invalid_value_exits_129() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[("GIT_COMMITTER_DATE", "2005-13-45 99:99")],
    );
    assert_eq!(out.status.code(), Some(129), "AC18 invalid date exits 129");
}

#[test]
fn date_invalid_value_keeps_cli_error_code() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[("GIT_COMMITTER_DATE", "2005-13-45 99:99")],
    );
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn date_invalid_value_hint_includes_naive_datetime() {
    let repo = init_date_test_repo();
    let out = run_libra_command_with_env(
        &["commit", "-m", "initial"],
        repo.path(),
        &[("GIT_COMMITTER_DATE", "2005-13-45 99:99")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("'YYYY-MM-DD HH:MM[:SS]'"),
        "AC20 hint must mention naive datetime format:\n{stderr}"
    );
}

// ============================================================================
// Issue #631 (I631-02): Explicit fail-closed vault signing decisions
// ============================================================================

fn run_vault_iso(
    args: &[&str],
    cwd: &Path,
    env_root: &Path,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let home = env_root.join("home");
    let xdg = home.join(".config");
    let global_db = home.join("global.db");
    let system_db = home.join("system.db");
    let _ = fs::create_dir_all(&xdg);
    let home_s = home.to_string_lossy().into_owned();
    let xdg_s = xdg.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let mut env: Vec<(&str, &str)> = vec![
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &xdg_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];
    env.extend_from_slice(extra);
    run_libra_command_with_env(args, cwd, &env)
}

fn init_vault_repo(env_root: &Path) -> std::path::PathBuf {
    let repo = env_root.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_vault_iso(&["init"], &repo, env_root, &[]), "init");
    assert_cli_success(
        &run_vault_iso(
            &["config", "user.name", "Vault Tester"],
            &repo,
            env_root,
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_vault_iso(
            &["config", "user.email", "vault@example.com"],
            &repo,
            env_root,
            &[],
        ),
        "user.email",
    );
    fs::write(repo.join("a.txt"), "a\n").expect("write a.txt");
    assert_cli_success(
        &run_vault_iso(&["add", "a.txt"], &repo, env_root, &[]),
        "add",
    );
    assert_cli_success(
        &run_vault_iso(&["commit", "-m", "base"], &repo, env_root, &[]),
        "base commit",
    );
    repo
}

fn count_gpgsig_headers(repo: &Path, env_root: &Path) -> usize {
    let out = run_vault_iso(&["cat-file", "-p", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "cat-file -p HEAD");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("gpgsig "))
        .count()
}

fn rev_list_count(repo: &Path, env_root: &Path) -> usize {
    let out = run_vault_iso(&["rev-list", "--count", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "rev-list --count HEAD");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("parse count")
}

#[test]
fn vault_signing_matrix_and_precedence() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_vault_repo(env_root.path());

    // AC4-AC5: vault.signing=true + key => gpgsig=1
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "-m", "signed"],
            &repo,
            env_root.path(),
            &[],
        ),
        "commit signed",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 1);

    // AC6-AC7: vault.signing=false => gpgsig=0
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing false",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "-m", "unsigned"],
            &repo,
            env_root.path(),
            &[],
        ),
        "commit unsigned",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 0);

    // AC8-AC9, AC55: vault.signing=maybe => non-zero, LBR-CLI-002, mentions bool/integer
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "maybe"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing maybe",
    );
    let bad = run_vault_iso(
        &["commit", "--allow-empty", "-m", "bad"],
        &repo,
        env_root.path(),
        &[],
    );
    assert!(!bad.status.success(), "AC8 invalid bool must fail");
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("Error-Code: LBR-CLI-002"),
        "AC55 expected LBR-CLI-002:\n{bad_stderr}"
    );
    assert!(
        bad_stderr.contains("bool") || bad_stderr.contains("integer"),
        "AC9 expected bool-or-int hint:\n{bad_stderr}"
    );

    // AC10-AC13: commit.gpgSign=false and --no-gpg-sign suppress vault.signing=true
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "commit.gpgSign", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign false",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "-m", "suppressed"],
            &repo,
            env_root.path(),
            &[],
        ),
        "commit suppressed",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 0);

    assert_cli_success(
        &run_vault_iso(
            &["config", "unset", "commit.gpgSign"],
            &repo,
            env_root.path(),
            &[],
        ),
        "unset commit.gpgSign",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "no-sign"],
            &repo,
            env_root.path(),
            &[],
        ),
        "commit --no-gpg-sign",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 0);

    // AC14-AC15: -S overrides vault.signing=false
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing false",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "-S", "-m", "forced"],
            &repo,
            env_root.path(),
            &[],
        ),
        "commit -S",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 1);

    // AC34-AC51: Git bool-or-int matrix on vault.signing
    for truthy in ["TRUE", "Yes", "ON", "1", "1k"] {
        assert_cli_success(
            &run_vault_iso(
                &["config", "set", "vault.signing", truthy],
                &repo,
                env_root.path(),
                &[],
            ),
            truthy,
        );
        assert_cli_success(
            &run_vault_iso(
                &["commit", "--allow-empty", "-m", truthy],
                &repo,
                env_root.path(),
                &[],
            ),
            truthy,
        );
        assert_eq!(
            count_gpgsig_headers(&repo, env_root.path()),
            1,
            "truthy {truthy}"
        );
    }
    for falsy in ["FALSE", "No", "OFF", "0"] {
        assert_cli_success(
            &run_vault_iso(
                &["config", "set", "vault.signing", falsy],
                &repo,
                env_root.path(),
                &[],
            ),
            falsy,
        );
        assert_cli_success(
            &run_vault_iso(
                &["commit", "--allow-empty", "-m", falsy],
                &repo,
                env_root.path(),
                &[],
            ),
            falsy,
        );
        assert_eq!(
            count_gpgsig_headers(&repo, env_root.path()),
            0,
            "falsy {falsy}"
        );
    }

    // AC22-AC23, AC52-AC53: commit.gpgSign=true with vault.signing unset + --amend => gpgsig=1
    assert_cli_success(
        &run_vault_iso(
            &["config", "unset", "vault.signing"],
            &repo,
            env_root.path(),
            &[],
        ),
        "unset vault.signing",
    );
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "commit.gpgSign", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign true",
    );
    assert_cli_success(
        &run_vault_iso(
            &["commit", "--allow-empty", "--amend", "--no-edit"],
            &repo,
            env_root.path(),
            &[],
        ),
        "amend signed",
    );
    assert_eq!(count_gpgsig_headers(&repo, env_root.path()), 1);
}

#[test]
fn vault_signing_failures_leave_commit_count_unchanged() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_vault_repo(env_root.path());
    assert_cli_success(
        &run_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );

    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    fs::rename(&keys_dir, &keys_off).expect("move vault-keys aside");

    let head_before = String::from_utf8_lossy(
        &run_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout,
    )
    .trim()
    .to_string();
    let count_before = rev_list_count(&repo, env_root.path());

    // AC16-AC18, AC56, AC76: normal path missing unseal key
    let normal_fail = run_vault_iso(
        &["commit", "--allow-empty", "-m", "fail1"],
        &repo,
        env_root.path(),
        &[],
    );
    assert!(!normal_fail.status.success());
    let normal_stderr = String::from_utf8_lossy(&normal_fail.stderr);
    assert!(
        normal_stderr.to_ascii_lowercase().contains("unseal"),
        "{normal_stderr}"
    );
    assert!(
        normal_stderr.contains("Error-Code: LBR-AUTH-001"),
        "{normal_stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout
        )
        .trim(),
        head_before
    );
    assert_eq!(rev_list_count(&repo, env_root.path()), count_before);

    // AC19-AC21, AC57, AC77: -S path missing unseal key
    let force_fail = run_vault_iso(
        &["commit", "--allow-empty", "-S", "-m", "fail2"],
        &repo,
        env_root.path(),
        &[],
    );
    assert!(!force_fail.status.success());
    let force_stderr = String::from_utf8_lossy(&force_fail.stderr);
    assert!(
        force_stderr.to_ascii_lowercase().contains("unseal"),
        "{force_stderr}"
    );
    assert!(
        force_stderr.contains("Error-Code: LBR-AUTH-001"),
        "{force_stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout
        )
        .trim(),
        head_before
    );
    assert_eq!(rev_list_count(&repo, env_root.path()), count_before);

    fs::rename(&keys_off, &keys_dir).expect("restore vault-keys");
}

// ===========================================================================
// CS-15 (#757): `commit <pathspec>...` and `-o`/`--only` isolated partial commit
// ===========================================================================

fn cs15_setup_partial_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create cs15 tempdir");
    let root = dir.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "CS15 Tester"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "cs15@example.com"], root),
        "config user.email",
    );
    fs::write(root.join("a"), "A0\n").unwrap();
    fs::write(root.join("b"), "B0\n").unwrap();
    fs::write(root.join("-hello 2"), "H0\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "a", "b", "./-hello 2"], root),
        "add init",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "initial commit",
    );

    // Stage A1 and B1, then modify `a` in worktree to A2 and `-hello 2` to H1.
    fs::write(root.join("a"), "A1\n").unwrap();
    fs::write(root.join("b"), "B1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a", "b"], root),
        "stage A1 and B1",
    );
    fs::write(root.join("a"), "A2\n").unwrap();
    fs::write(root.join("-hello 2"), "H1\n").unwrap();
    dir
}

#[test]
fn commit_partial_pathspec_only() {
    use git_internal::internal::index::Index;

    // AC1–AC4: `libra commit -m x -- a`
    let repo1 = cs15_setup_partial_fixture();
    let root1 = repo1.path();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root1).stdout)
            .trim()
            .to_string();
    let head_b_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:b"], root1).stdout)
            .trim()
            .to_string();
    let index_before = Index::load(root1.join(".libra/index")).expect("load index before");
    let b_entry_before = format!("{}", index_before.get("b", 0).expect("b entry before"));
    let h_entry_before = format!(
        "{}",
        index_before
            .get("-hello 2", 0)
            .expect("-hello 2 entry before")
    );

    let commit_out = run_libra_command(&["commit", "-m", "x", "--", "a"], root1);
    assert_cli_success(&commit_out, "AC1 commit -m x -- a");

    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root1).stdout)
            .trim()
            .to_string();
    assert_ne!(head_after, head_before, "HEAD must advance");

    // AC1: HEAD tree `a` has blob content A2.
    let head_a_content = run_libra_command(&["cat-file", "-p", "HEAD:a"], root1);
    assert_cli_success(&head_a_content, "cat-file HEAD:a");
    assert_eq!(String::from_utf8_lossy(&head_a_content.stdout), "A2\n");

    // AC2: HEAD tree `b` equals original HEAD's `b` (B0, NOT staged B1).
    let head_b_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:b"], root1).stdout)
            .trim()
            .to_string();
    assert_eq!(head_b_after, head_b_before, "AC2: HEAD:b must stay B0");

    // AC3: main index entry for `a` equals new commit's `a` OID.
    let head_a_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a"], root1).stdout)
            .trim()
            .to_string();
    let index_after = Index::load(root1.join(".libra/index")).expect("load index after");
    let a_entry_after = index_after.get("a", 0).expect("a entry after");
    assert_eq!(
        a_entry_after.hash.to_string(),
        head_a_oid,
        "AC3: main index entry for `a` must match committed A2 OID"
    );

    // AC4: untouched main index entries (`b` with B1, `-hello 2`) keep ALL fields & flags,
    // and worktree files stay completely unchanged.
    let b_entry_after = index_after.get("b", 0).expect("b entry after");
    let h_entry_after = index_after
        .get("-hello 2", 0)
        .expect("-hello 2 entry after");
    assert_eq!(
        format!("{b_entry_after}"),
        b_entry_before,
        "AC4: main index entry `b` must be completely unchanged"
    );
    assert_eq!(
        format!("{h_entry_after}"),
        h_entry_before,
        "AC4: main index entry `-hello 2` must be completely unchanged"
    );
    assert_eq!(fs::read_to_string(root1.join("a")).unwrap(), "A2\n");
    assert_eq!(fs::read_to_string(root1.join("b")).unwrap(), "B1\n");
    assert_eq!(fs::read_to_string(root1.join("-hello 2")).unwrap(), "H1\n");

    let tree_ac1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root1).stdout)
            .trim()
            .to_string();

    // AC5: `libra commit -o -m x -- a` on identical fixture copy yields the exact same tree OID.
    let repo2 = cs15_setup_partial_fixture();
    let root2 = repo2.path();
    let only_out = run_libra_command(&["commit", "-o", "-m", "x", "--", "a"], root2);
    assert_cli_success(&only_out, "AC5 commit -o -m x -- a");
    let tree_ac5 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root2).stdout)
            .trim()
            .to_string();
    assert_eq!(
        tree_ac5, tree_ac1,
        "AC5: -o must match positional partial commit tree OID"
    );

    // AC6: `libra commit -m x -- "./-hello 2"` changes ONLY `-hello 2` relative to original HEAD.
    let repo3 = cs15_setup_partial_fixture();
    let root3 = repo3.path();
    let hello_out = run_libra_command(&["commit", "-m", "x", "--", "./-hello 2"], root3);
    assert_cli_success(&hello_out, "AC6 commit -- ./-hello 2");
    let changed = run_libra_command(
        &["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"],
        root3,
    );
    assert_cli_success(&changed, "AC6 diff-tree");
    assert_eq!(
        String::from_utf8_lossy(&changed.stdout).trim(),
        "-hello 2",
        "AC6: only `-hello 2` may change relative to original HEAD"
    );

    // AC7: failing `pre-commit` hook fails with `LBR-REPO-003` and leaves main index, HEAD, and worktree intact.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let repo4 = cs15_setup_partial_fixture();
        let root4 = repo4.path();
        let hooks_dir = root4.join(".libra/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook_path = hooks_dir.join("pre-commit");
        fs::write(&hook_path, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let head_pre =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root4).stdout)
                .trim()
                .to_string();
        let index_bytes_pre = fs::read(root4.join(".libra/index")).unwrap();

        let hook_fail = run_libra_command(&["commit", "-m", "x", "--", "a"], root4);
        assert!(
            !hook_fail.status.success(),
            "AC7: failing pre-commit must fail partial commit"
        );
        let stderr = String::from_utf8_lossy(&hook_fail.stderr);
        assert!(
            stderr.contains("LBR-REPO-003"),
            "AC7: expected LBR-REPO-003 on pre-commit failure, got:\n{stderr}"
        );
        let head_post =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root4).stdout)
                .trim()
                .to_string();
        assert_eq!(head_post, head_pre, "AC7: HEAD must remain unchanged");
        assert_eq!(
            fs::read(root4.join(".libra/index")).unwrap(),
            index_bytes_pre,
            "AC7: main index bytes must remain completely unchanged on pre-commit failure"
        );
        assert_eq!(fs::read_to_string(root4.join("a")).unwrap(), "A2\n");
        assert_eq!(fs::read_to_string(root4.join("b")).unwrap(), "B1\n");
    }
}

#[test]
fn commit_partial_pathspec_scaling() {
    use std::time::{Duration, Instant};

    fn bench_scale(file_count: usize) -> Duration {
        let dir = tempfile::tempdir().expect("create scaling repo");
        let root = dir.path();
        init_repo_via_cli(root);
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Bench"], root),
            "config name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "bench@example.com"], root),
            "config email",
        );

        let payload = "0123456789abcdef\n";
        for idx in 0..file_count {
            let bucket = idx / 250;
            let subdir = root.join(format!("d{bucket:02}"));
            if idx % 250 == 0 {
                fs::create_dir_all(&subdir).unwrap();
            }
            fs::write(subdir.join(format!("f{idx:05}.txt")), payload).unwrap();
        }
        assert_cli_success(&run_libra_command(&["add", "."], root), "add all");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "seed", "--no-verify"], root),
            "seed commit",
        );

        let target = "d00/f00000.txt";
        let mut samples = Vec::with_capacity(10);
        for iter in 0..13usize {
            fs::write(root.join(target), format!("iter-{iter:02}-payload\n")).unwrap();
            let start = Instant::now();
            let out = run_libra_command(
                &[
                    "commit",
                    "-m",
                    &format!("iter {iter}"),
                    "--no-verify",
                    "--",
                    target,
                ],
                root,
            );
            let elapsed = start.elapsed();
            assert_cli_success(&out, "partial commit iteration");
            if iter >= 3 {
                samples.push(elapsed);
            }
        }
        samples.sort();
        samples[samples.len() / 2]
    }

    let med_1k = bench_scale(1_000);
    let med_10k = bench_scale(10_000);
    let ratio = med_10k.as_secs_f64() / med_1k.as_secs_f64().max(1e-6);
    eprintln!(
        "CS-15 scaling: 1k median={:?}, 10k median={:?}, ratio={:.2}x",
        med_1k, med_10k, ratio
    );
    assert!(
        ratio <= 20.0,
        "AC8: 10,000-entry median ({med_10k:?}) exceeded 20x of 1,000-entry median ({med_1k:?}); ratio={ratio:.2}x"
    );
}

/// I1041-06: `src/command/commit.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn commit_routes_index_publish() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    std::fs::write(p.join("a.txt"), "one\n").expect("write a");
    std::fs::write(p.join("b.txt"), "one\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };

    // 1. `commit -a` auto-staging publishes through `index_tx::publish`.
    std::fs::write(p.join("a.txt"), "two\n").expect("modify a");
    let before_all = read_epoch();
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "all", "--no-verify"], p),
        "commit -a",
    );
    let after_all = read_epoch();
    assert!(
        after_all > before_all,
        "commit -a must bump index-tx epoch (before={before_all}, after={after_all})"
    );

    // 2. Partial pathspec `commit <path>` also publishes through `index_tx::publish`.
    std::fs::write(p.join("b.txt"), "two\n").expect("modify b");
    let before_partial = read_epoch();
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "partial", "--no-verify", "b.txt"], p),
        "commit b.txt",
    );
    let after_partial = read_epoch();
    assert!(
        after_partial > before_partial,
        "commit <path> must bump index-tx epoch (before={before_partial}, after={after_partial})"
    );
}

// ============================================================================
// I660-27: `commit` refresh I/O failure reports path, says index is not
// updated, exits non-zero, and preserves `.libra/index` bytes
// ============================================================================

fn setup_i660_27_refresh_io_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::create_dir_all(root.join("sub")).expect("create sub dir");
    fs::write(root.join("sub/tracked.txt"), "initial\n").expect("write tracked file");
    fs::write(root.join("other.txt"), "one\n").expect("write other tracked file");
    assert_cli_success(
        &run_libra_command(&["add", "sub/tracked.txt", "other.txt"], root),
        "stage tracked files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );
    // Modify `other.txt` so `commit -a` would otherwise stage it and rewrite
    // `.libra/index` unless unchanged-tracked refresh on `sub/tracked.txt`
    // fails closed first.
    fs::write(root.join("other.txt"), "two\n").expect("modify other tracked file");
    repo
}

#[test]
fn commit_refresh_io_error_reports_path() {
    let repo = setup_i660_27_refresh_io_repo();
    let root = repo.path();
    let out = run_libra_command_with_env(
        &["commit", "-a", "-m", "should fail", "--no-verify"],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("sub/tracked.txt"),
        "AC1: expected failing repo-relative path 'sub/tracked.txt' in stderr, got:\n{stderr}"
    );
    assert!(
        !stderr.contains(&root.display().to_string()),
        "security: error message must not leak absolute repo path '{}', got:\n{stderr}",
        root.display()
    );
}

#[test]
fn commit_refresh_io_error_says_index_not_updated() {
    let repo = setup_i660_27_refresh_io_repo();
    let out = run_libra_command_with_env(
        &["commit", "-a", "-m", "should fail", "--no-verify"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("index is not updated"),
        "AC2: expected 'index is not updated' in stderr, got:\n{stderr}"
    );
}

#[test]
fn commit_refresh_io_error_nonzero_exit() {
    let repo = setup_i660_27_refresh_io_repo();
    let out = run_libra_command_with_env(
        &["commit", "-a", "-m", "should fail", "--no-verify"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    assert!(
        !out.status.success(),
        "AC3: expected non-zero exit status, got {:?}, stderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn commit_refresh_io_error_preserves_index() {
    let repo = setup_i660_27_refresh_io_repo();
    let root = repo.path();
    let index_path = root.join(".libra/index");
    let before = fs::read(&index_path).expect("read .libra/index before commit");

    let out = run_libra_command_with_env(
        &["commit", "-a", "-m", "should fail", "--no-verify"],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    assert!(
        !out.status.success(),
        "precondition: commit -a must fail on refresh I/O error"
    );

    let after = fs::read(&index_path).expect("read .libra/index after commit");
    assert_eq!(
        before, after,
        "AC4: .libra/index bytes must remain unchanged when commit refresh fails with an I/O error"
    );
}

#[test]
fn commit_help_hides_expected_parent() {
    let repo = tempdir().expect("tempdir");
    let output = run_libra_command(&["commit", "--help"], repo.path());
    assert_cli_success(&output, "libra commit --help must succeed");
    let stdout = String::from_utf8_lossy(&output.stdout).to_lowercase();
    assert!(
        !stdout.contains("expected"),
        "MC-18 AC-5: internal commit fence fields must never appear in `libra commit --help`:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-32): `commit` core.fileMode `-c` override acceptance
// ---------------------------------------------------------------------------

#[test]
fn cfg32_commit_mode() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Invalid core.fileMode fails commit -a closed.
    let invalid = run_libra_command(
        &[
            "-c",
            "core.fileMode=notabool",
            "commit",
            "-a",
            "-m",
            "should fail",
            "--no-verify",
        ],
        root,
    );
    assert!(
        !invalid.status.success(),
        "invalid core.fileMode must fail commit -a closed"
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let script = root.join("commit_mode.sh");
        std::fs::write(&script, "#!/bin/sh\necho commit\n").expect("write commit_mode.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        assert_cli_success(
            &run_libra_command(&["add", "commit_mode.sh"], root),
            "add commit_mode.sh",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "track commit_mode", "--no-verify"], root),
            "commit commit_mode.sh",
        );

        // Mode-only change in worktree.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");

        // Site 1 (`commit -a`): `-c core.fileMode=false` ignores mode-only change.
        let commit_all_false = run_libra_command(
            &[
                "-c",
                "core.fileMode=false",
                "commit",
                "-a",
                "-m",
                "no mode change",
                "--no-verify",
            ],
            root,
        );
        assert!(
            !commit_all_false.status.success(),
            "commit -a with -c core.fileMode=false must see nothing to commit"
        );

        // Site 2 (`commit -- <path>`): `-c core.fileMode=false` ignores mode-only change.
        let commit_path_false = run_libra_command(
            &[
                "-c",
                "core.fileMode=false",
                "commit",
                "-m",
                "no path mode change",
                "--no-verify",
                "--",
                "commit_mode.sh",
            ],
            root,
        );
        assert!(
            !commit_path_false.status.success(),
            "commit -- <path> with -c core.fileMode=false must see nothing to commit"
        );

        // Persist core.fileMode=false, then override with `-c core.filemode=true` for both sites.
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
            "persist core.fileMode=false",
        );

        let commit_all_true = run_libra_command(
            &[
                "-c",
                "core.filemode=true",
                "commit",
                "-a",
                "-m",
                "record exec bit via -a",
                "--no-verify",
            ],
            root,
        );
        assert_cli_success(&commit_all_true, "-c core.filemode=true commit -a");
        let tree_exec = run_libra_command(&["ls-tree", "HEAD", "commit_mode.sh"], root);
        assert_cli_success(&tree_exec, "ls-tree HEAD commit_mode.sh");
        assert!(
            String::from_utf8_lossy(&tree_exec.stdout).starts_with("100755 "),
            "expected 100755 after -c core.filemode=true commit -a, got: {}",
            String::from_utf8_lossy(&tree_exec.stdout)
        );

        // Flip back to 0644 and commit via pathspec site with `-c core.fileMode=true`.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        let commit_path_true = run_libra_command(
            &[
                "-c",
                "core.fileMode=true",
                "commit",
                "-m",
                "record plain bit via pathspec",
                "--no-verify",
                "--",
                "commit_mode.sh",
            ],
            root,
        );
        assert_cli_success(&commit_path_true, "-c core.fileMode=true commit -- path");
        let tree_plain = run_libra_command(&["ls-tree", "HEAD", "commit_mode.sh"], root);
        assert_cli_success(&tree_plain, "ls-tree HEAD after pathspec commit");
        assert!(
            String::from_utf8_lossy(&tree_plain.stdout).starts_with("100644 "),
            "expected 100644 after -c core.fileMode=true commit -- path, got: {}",
            String::from_utf8_lossy(&tree_plain.stdout)
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-commit-signing: CS-03, CS-05, CS-08, CS-11, CS-15h, CS-15d,
// CS-15f, CS-15a
// ---------------------------------------------------------------------------

fn cs_head_raw_commit_bytes(root: &std::path::Path) -> Vec<u8> {
    let out = run_libra_command(&["cat-file", "commit", "HEAD"], root);
    assert_cli_success(&out, "cat-file commit HEAD");
    out.stdout
}

fn cs_head_msg_bytes_exact(root: &std::path::Path) -> Vec<u8> {
    let raw = cs_head_raw_commit_bytes(root);
    let sep = raw
        .windows(2)
        .position(|w| w == b"\n\n")
        .expect("commit object contains header/body separator");
    raw[sep + 2..].to_vec()
}

fn cs_head_msg_bytes(root: &std::path::Path) -> Vec<u8> {
    let body = cs_head_msg_bytes_exact(root);
    body.strip_suffix(b"\n").unwrap_or(&body).to_vec()
}

fn cs_head_oid(root: &std::path::Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD"], root);
    assert_cli_success(&out, "rev-parse HEAD");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn cs_init_unsigned_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create tempdir");
    let root = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], root),
        "init unsigned repo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "set user.email",
    );
    dir
}

/// Helper to assert strict SNAP-EQ (all 9 SNAP components including ⑦
/// operation-log) on SQLite repos alongside unconditional HEAD/index checks.
#[cfg(feature = "storage-sqlite")]
async fn cs_capture_snap_if_sqlite(
    root: &std::path::Path,
) -> Option<super::snapshot::RepoSnapshot> {
    if root.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(root)
                .await
                .expect("capture repo snapshot"),
        )
    } else {
        None
    }
}

#[cfg(feature = "storage-sqlite")]
async fn cs_assert_snap_eq_if_sqlite(
    root: &std::path::Path,
    before: Option<&super::snapshot::RepoSnapshot>,
    opts: &super::snapshot::SnapCompareOptions,
) {
    if let Some(before) = before {
        let after = super::snapshot::capture_snapshot(root)
            .await
            .expect("capture repo snapshot after");
        super::snapshot::assert_snap_eq(before, &after, opts);
    }
}

/// Collect all OIDs referenced by newly created operation-log v2 rows (typed
/// `RepoViewV2` + `WorkspaceSnapshotV2` manifests and their facet/index blobs).
#[cfg(feature = "storage-sqlite")]
fn cs_collect_new_oplog_oids(
    root: &std::path::Path,
    before: &super::snapshot::RepoSnapshot,
    after: &super::snapshot::RepoSnapshot,
) -> std::collections::BTreeSet<String> {
    use std::str::FromStr;

    use git_internal::hash::ObjectHash;
    use libra::{
        internal::operation::view::{RepoViewV2, WorkspaceSnapshotV2},
        utils::client_storage::ClientStorage,
    };

    let before_ids: std::collections::BTreeSet<&str> = before
        .operation_log
        .operations
        .iter()
        .map(|op| op.op_id.as_str())
        .collect();
    let mut allowed = std::collections::BTreeSet::new();
    let mut view_oids = Vec::new();
    for op in &after.operation_log.operations {
        if !before_ids.contains(op.op_id.as_str()) {
            if allowed.insert(op.pre_view_oid.clone()) {
                view_oids.push(op.pre_view_oid.clone());
            }
            if allowed.insert(op.post_view_oid.clone()) {
                view_oids.push(op.post_view_oid.clone());
            }
            if let Some(pred) = &op.predecessor_map_oid {
                allowed.insert(pred.clone());
            }
        }
    }
    for row in &after.operation_log.journal {
        if !before_ids.contains(row.op_id.as_str()) {
            if let Some(pre) = &row.pre_view_oid
                && allowed.insert(pre.clone())
            {
                view_oids.push(pre.clone());
            }
            if let Some(target) = &row.target_view_oid
                && allowed.insert(target.clone())
            {
                view_oids.push(target.clone());
            }
        }
    }

    if let Ok(storage) = ClientStorage::try_init(root.join(".libra/objects")) {
        for view_oid_str in view_oids {
            let Ok(hash) = ObjectHash::from_str(&view_oid_str) else {
                continue;
            };
            let Ok(bytes) = storage.get(&hash) else {
                continue;
            };
            let Ok(view) = RepoViewV2::from_canonical_bytes(&bytes) else {
                continue;
            };
            allowed.insert(view.refs_facet_oid.to_string());
            for facet_oid in view.extension_facets.values() {
                allowed.insert(facet_oid.to_string());
            }
            for ws_oid in view.workspaces.values() {
                allowed.insert(ws_oid.to_string());
                if let Ok(ws_bytes) = storage.get(ws_oid)
                    && let Ok(ws) = WorkspaceSnapshotV2::from_canonical_bytes(&ws_bytes)
                {
                    allowed.insert(ws.index_tree_oid.to_string());
                    allowed.insert(ws.raw_index_blob_oid.to_string());
                    allowed.insert(ws.working_copy_tree_oid.to_string());
                    allowed.insert(ws.untracked_manifest_oid.to_string());
                    if let Some(oid) = ws.sparse_facet_oid {
                        allowed.insert(oid.to_string());
                    }
                    if let Some(oid) = ws.sequencer_facet_oid {
                        allowed.insert(oid.to_string());
                    }
                }
            }
        }
    }
    allowed
}

/// CS-03 AC1–AC7 (#781): `gpg.format` accepts exact lowercase `openpgp`, `ssh`,
/// and `x509` (unsupported); invalid casing or unknown values fail closed with
/// `LBR-CLI-002` and Git's `invalid value for 'gpg.format': '<value>'` only
/// when signing is active (lazy read when not signing); `gpg.format=ssh` never
/// falls back to vault PGP.
#[tokio::test]
async fn commit_gpg_format_strict_values() {
    let repo = commit_fixture();
    let root = repo.path();

    // Seed an initial file so we can repeatedly stage new edits.
    fs::write(root.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "commit base",
    );

    // Stage a change for signing failure checks.
    fs::write(root.join("f.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v1");

    // AC1 & AC2: vault.signing=true + gpg.format=OpEnPgP -> LBR-CLI-002 + exact Git message + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "vault.signing", "true"], root),
        "set vault.signing=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "OpEnPgP"], root),
        "set gpg.format=OpEnPgP",
    );
    let head_before = cs_head_oid(root);
    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root).await;
    let ac1 = run_libra_command_with_env(
        &["commit", "--no-verify", "-m", "a"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac1.status.success(), "AC1 must fail");
    let (stderr_ac1, report_ac1) = parse_cli_error_stderr(&ac1.stderr);
    assert!(
        stderr_ac1.contains("invalid value for 'gpg.format': 'OpEnPgP'"),
        "AC1 stderr mismatch:\n{stderr_ac1}"
    );
    assert_eq!(report_ac1.error_code, "LBR-CLI-002", "AC2 error code");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_before.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // Also verify `-c gpg.format=OpEnPgP` override via #557 strict cascade.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "gpg.format"], root),
        "unset gpg.format",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_cli = cs_capture_snap_if_sqlite(root).await;
    let cli_override = run_libra_command_with_env(
        &[
            "-c",
            "gpg.format=OpEnPgP",
            "commit",
            "--no-verify",
            "-m",
            "cli-override",
        ],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!cli_override.status.success(), "-c override must fail");
    let (stderr_cli, report_cli) = parse_cli_error_stderr(&cli_override.stderr);
    assert!(
        stderr_cli.contains("invalid value for 'gpg.format': 'OpEnPgP'"),
        "-c override stderr mismatch:\n{stderr_cli}"
    );
    assert_eq!(report_cli.error_code, "LBR-CLI-002");
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_cli.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("gpg.format=OpEnPgP"),
    )
    .await;

    // AC3: gpg.format=bogus + -S -> LBR-CLI-002 + exact Git message + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "vault.signing"], root),
        "unset vault.signing",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "bogus"], root),
        "set gpg.format=bogus",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = cs_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "b"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac3.status.success(), "AC3 must fail");
    let (stderr_ac3, report_ac3) = parse_cli_error_stderr(&ac3.stderr);
    assert!(
        stderr_ac3.contains("invalid value for 'gpg.format': 'bogus'"),
        "AC3 stderr mismatch:\n{stderr_ac3}"
    );
    assert_eq!(report_ac3.error_code, "LBR-CLI-002");
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac3.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC4: gpg.format=x509 + signing -> LBR-UNSUPPORTED-001 + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "x509"], root),
        "set gpg.format=x509",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = cs_capture_snap_if_sqlite(root).await;
    let ac4 = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "c"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac4.status.success(), "AC4 must fail");
    let (_stderr_ac4, report_ac4) = parse_cli_error_stderr(&ac4.stderr);
    assert_eq!(report_ac4.error_code, "LBR-UNSUPPORTED-001");
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac4.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC7 (updated by CS-03b / REL-CS-01): gpg.format=ssh + signing generates
    // a real SSH signature (`-----BEGIN SSH SIGNATURE-----`) and never falls
    // back to vault PGP.
    let ssh_key_dir = tempdir().expect("ssh key dir for AC7");
    let ssh_key_path = ssh_key_dir.path().join("id_ed25519");
    let keygen_out = std::process::Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-f",
            ssh_key_path.to_string_lossy().as_ref(),
        ])
        .output()
        .expect("spawn ssh-keygen for AC7");
    assert!(
        keygen_out.status.success(),
        "ssh-keygen for AC7 failed: {}",
        String::from_utf8_lossy(&keygen_out.stderr)
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "ssh"], root),
        "set gpg.format=ssh",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "user.signingkey",
                ssh_key_path.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set user.signingkey for AC7",
    );
    let ac7 = run_libra_command(&["commit", "--no-verify", "-S", "-m", "e"], root);
    assert_cli_success(&ac7, "AC7 gpg.format=ssh signing");
    let raw_ac7 = String::from_utf8_lossy(&cs_head_raw_commit_bytes(root)).into_owned();
    assert!(
        raw_ac7.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "AC7 expected SSH gpgsig header (no vault PGP fallback):\n{raw_ac7}"
    );
    assert!(
        !raw_ac7.contains("-----BEGIN PGP SIGNATURE-----"),
        "AC7 must not produce PGP signature:\n{raw_ac7}"
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "user.signingkey"], root),
        "unset user.signingkey after AC7",
    );
    fs::write(root.join("f.txt"), "v1b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v1b");

    // AC5: gpg.format=openpgp + signing -> succeeds with gpgsig header.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "openpgp"], root),
        "set gpg.format=openpgp",
    );
    let ac5 = run_libra_command(&["commit", "--no-verify", "-S", "-m", "openpgp-ok"], root);
    assert_cli_success(&ac5, "AC5 openpgp signing");
    let raw_ac5 = String::from_utf8_lossy(&cs_head_raw_commit_bytes(root)).into_owned();
    assert!(
        raw_ac5.contains("gpgsig -----BEGIN PGP SIGNATURE-----"),
        "AC5 expected PGP gpgsig header:\n{raw_ac5}"
    );

    // AC6: gpg.format=OpEnPgP when NOT signing -> succeeds without gpgsig (lazy read).
    fs::write(root.join("f.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v2");
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "OpEnPgP"], root),
        "set gpg.format=OpEnPgP for AC6",
    );
    let ac6 = run_libra_command(&["commit", "--no-verify", "-m", "d"], root);
    assert_cli_success(&ac6, "AC6 unsigned commit ignores gpg.format");
    let raw_ac6 = String::from_utf8_lossy(&cs_head_raw_commit_bytes(root)).into_owned();
    assert!(
        !raw_ac6.contains("\ngpgsig ") && !raw_ac6.starts_with("gpgsig "),
        "AC6 unsigned commit must not contain gpgsig:\n{raw_ac6}"
    );
}

/// CS-05 AC1–AC5 (#772): repeated `-m` joins paragraphs with blank lines,
/// `--fixup <c> -m ... -m ...` prefixes `fixup! <subject>\n\n`, and `-m`
/// conflicts with `-F`/`-C`/`-c` with `LBR-CLI-002` + V-6 SNAP-EQ.
///
/// Expected MSG byte constants match upstream Git (`builtin/commit.c:784-801,1345-1348`):
/// - AC1: `git commit -m title -m body` -> `"title\n\nbody"`
/// - AC2: `git commit --fixup <c> -m something -m extra` -> `"fixup! target subject\n\nsomething\n\nextra"`
#[tokio::test]
async fn commit_multiple_m_and_fixup_m() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    fs::write(root.join("f.txt"), "v0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v0");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "target subject"], root),
        "seed target commit",
    );
    let target = cs_head_oid(root);

    // AC1: `-m title -m body`
    fs::write(root.join("f.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v1");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--no-verify", "-m", "title", "-m", "body"],
            root,
        ),
        "AC1 commit -m title -m body",
    );
    assert_eq!(
        cs_head_msg_bytes(root),
        b"title\n\nbody",
        "AC1 multi -m message mismatch"
    );

    // AC2: `--fixup <c> -m something -m extra`
    fs::write(root.join("f.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v2");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--no-verify",
                "--fixup",
                &target,
                "-m",
                "something",
                "-m",
                "extra",
            ],
            root,
        ),
        "AC2 commit --fixup <c> -m something -m extra",
    );
    assert_eq!(
        cs_head_msg_bytes(root),
        b"fixup! target subject\n\nsomething\n\nextra",
        "AC2 --fixup with multi -m message mismatch"
    );

    // AC3, AC4, AC5: `-m` conflicts with `-F`, `-C <c>`, and `-c <c>` -> LBR-CLI-002 + SNAP-EQ.
    fs::write(root.join("f.txt"), "v3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add v3");
    let msg_file = root.join(".msg.txt");
    fs::write(&msg_file, "file msg\n").unwrap();
    let msg_file_s = msg_file.to_string_lossy().into_owned();

    for (label, args) in [
        ("AC3 -m -F", vec!["commit", "-m", "a", "-F", &msg_file_s]),
        ("AC4 -m -C", vec!["commit", "-m", "a", "-C", &target]),
        ("AC5 -m -c", vec!["commit", "-m", "a", "-c", &target]),
    ] {
        let head_before = cs_head_oid(root);
        #[cfg(feature = "storage-sqlite")]
        let snap_before = cs_capture_snap_if_sqlite(root).await;
        let out = run_libra_command_with_env(&args, root, &[("LIBRA_ERROR_JSON", "1")]);
        assert!(!out.status.success(), "{label} must fail");
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "{label} expected LBR-CLI-002, stderr:\n{stderr}"
        );
        assert_eq!(cs_head_oid(root), head_before, "{label} must not move HEAD");
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_before.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }
}

/// CS-08 AC1–AC6 (#774): `--long` implies `--dry-run` with long status output,
/// respects last-wins precedence with `--short`/`--porcelain`, matches
/// `--dry-run` exit code when clean, and runs as `MutationClass::ReadOnly`
/// (strict V-6 SNAP-EQ including ⑦ operation-log).
#[tokio::test]
async fn commit_long_preview() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    fs::write(root.join("staged.txt"), "s0\n").unwrap();
    fs::write(root.join("unstaged.txt"), "u0\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt", "unstaged.txt"], root),
        "add initial files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );

    // AC6: clean repo -> `--long` exit code == `--dry-run` exit code + strict SNAP-EQ.
    {
        #[cfg(feature = "storage-sqlite")]
        let snap_before = cs_capture_snap_if_sqlite(root).await;
        let dry_clean = run_libra_command(&["commit", "--dry-run"], root);
        let long_clean = run_libra_command(&["commit", "--long"], root);
        assert_eq!(
            long_clean.status.code(),
            dry_clean.status.code(),
            "AC6: clean --long exit code must match --dry-run"
        );
        assert!(!long_clean.status.success(), "AC6 clean must exit non-zero");
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_before.as_ref(),
            &super::snapshot::SnapCompareOptions::strict(),
        )
        .await;
    }

    // Create 1 staged mod + 1 unstaged mod so long vs short/porcelain differ.
    fs::write(root.join("staged.txt"), "s1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "staged.txt"], root),
        "stage staged.txt",
    );
    fs::write(root.join("unstaged.txt"), "u1\n").unwrap();

    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root).await;
    let head_before = cs_head_oid(root);
    let index_before = fs::read(root.join(".libra/index")).unwrap();
    let editmsg_before = fs::read(root.join(".libra/COMMIT_EDITMSG")).ok();

    let dry = run_libra_command(&["commit", "--dry-run"], root);
    assert_cli_success(&dry, "baseline --dry-run");
    let short = run_libra_command(&["commit", "--short"], root);
    assert_cli_success(&short, "baseline --short");
    let porcelain = run_libra_command(&["commit", "--porcelain"], root);
    assert_cli_success(&porcelain, "baseline --porcelain");
    assert_ne!(
        dry.stdout, short.stdout,
        "fixture must distinguish long from short preview"
    );

    // AC1: `--long` == `--dry-run`
    let long = run_libra_command(&["commit", "--long"], root);
    assert_cli_success(&long, "AC1 --long");
    assert_eq!(long.stdout, dry.stdout, "AC1 --long stdout != --dry-run");

    // AC2: `--short --long` == `--dry-run`
    let short_long = run_libra_command(&["commit", "--short", "--long"], root);
    assert_cli_success(&short_long, "AC2 --short --long");
    assert_eq!(
        short_long.stdout, dry.stdout,
        "AC2 --short --long stdout != --dry-run"
    );

    // AC3: `--long --short` == `--short`
    let long_short = run_libra_command(&["commit", "--long", "--short"], root);
    assert_cli_success(&long_short, "AC3 --long --short");
    assert_eq!(
        long_short.stdout, short.stdout,
        "AC3 --long --short stdout != --short"
    );

    // AC4: `--porcelain --long` == `--dry-run`
    let porcelain_long = run_libra_command(&["commit", "--porcelain", "--long"], root);
    assert_cli_success(&porcelain_long, "AC4 --porcelain --long");
    assert_eq!(
        porcelain_long.stdout, dry.stdout,
        "AC4 --porcelain --long stdout != --dry-run"
    );

    // AC5: `--long --porcelain` == `--porcelain`
    let long_porcelain = run_libra_command(&["commit", "--long", "--porcelain"], root);
    assert_cli_success(&long_porcelain, "AC5 --long --porcelain");
    assert_eq!(
        long_porcelain.stdout, porcelain.stdout,
        "AC5 --long --porcelain stdout != --porcelain"
    );

    // Strict V-6 SNAP-EQ across all preview runs (zero mutation, including ⑦ operation-log).
    assert_eq!(cs_head_oid(root), head_before);
    assert_eq!(fs::read(root.join(".libra/index")).unwrap(), index_before);
    assert_eq!(
        fs::read(root.join(".libra/COMMIT_EDITMSG")).ok(),
        editmsg_before,
        "preview must not write or modify COMMIT_EDITMSG"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_before.as_ref(),
        &super::snapshot::SnapCompareOptions::strict(),
    )
    .await;
}

/// CS-11 AC1–AC8 (#762, #763): `-F <file>` reads raw bytes, maps invalid UTF-8
/// and Unicode non-characters (`U+xxFFFE`/`U+xxFFFF` and `U+FDD0..=U+FDEF`)
/// byte-by-byte as Latin-1 per Git `commit.c:1630-1679`, emits
/// `Warning: commit message did not conform to UTF-8.` to stderr even under
/// `--json` and `--quiet`, and leaves valid UTF-8 unchanged without warning.
#[test]
fn commit_file_message_utf8_conformance() {
    const WARNING: &str = "Warning: commit message did not conform to UTF-8.";
    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    let msg_e9 = root.join(".msg-e9.bin");
    fs::write(&msg_e9, b"caf\xe9 au lait\n").unwrap();
    let msg_e9_s = msg_e9.to_string_lossy().into_owned();

    let msg_nonchar = root.join(".msg-nonchar.bin");
    fs::write(&msg_nonchar, b"a\xef\xbf\xbeb\xef\xb7\x90c\n").unwrap();
    let msg_nonchar_s = msg_nonchar.to_string_lossy().into_owned();

    let msg_utf8 = root.join(".msg-utf8.txt");
    fs::write(&msg_utf8, "中文 emoji 😀\n").unwrap();
    let msg_utf8_s = msg_utf8.to_string_lossy().into_owned();

    // AC1 & AC2: 0xE9 -> 0xC3 0xA9 + stderr warning.
    fs::write(root.join("f.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add 1");
    let out_e9 = run_libra_command(&["commit", "--no-verify", "-F", &msg_e9_s], root);
    assert_cli_success(&out_e9, "AC1 commit -F 0xE9");
    assert!(
        String::from_utf8_lossy(&out_e9.stderr).contains(WARNING),
        "AC1 missing UTF-8 warning:\n{}",
        String::from_utf8_lossy(&out_e9.stderr)
    );
    assert_eq!(
        cs_head_msg_bytes(root),
        b"caf\xc3\xa9 au lait",
        "AC2 Latin-1 mapping mismatch"
    );

    // AC3 & AC4: U+FFFE (EF BF BE) and U+FDD0 (EF B7 90) mapped byte-by-byte as Latin-1.
    fs::write(root.join("f.txt"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add 2");
    let out_nc = run_libra_command(&["commit", "--no-verify", "-F", &msg_nonchar_s], root);
    assert_cli_success(&out_nc, "AC3 commit -F non-characters");
    assert!(
        String::from_utf8_lossy(&out_nc.stderr).contains(WARNING),
        "AC3 missing UTF-8 warning:\n{}",
        String::from_utf8_lossy(&out_nc.stderr)
    );
    assert_eq!(
        cs_head_msg_bytes(root),
        vec![
            0x61, 0xC3, 0xAF, 0xC2, 0xBF, 0xC2, 0xBE, 0x62, 0xC3, 0xAF, 0xC2, 0xB7, 0xC2, 0x90,
            0x63
        ],
        "AC4 non-character Latin-1 byte sequence mismatch"
    );

    // AC5 & AC8: valid UTF-8 produces no warning and exact bytes.
    fs::write(root.join("f.txt"), "3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add 3");
    let out_ok = run_libra_command(&["commit", "--no-verify", "-F", &msg_utf8_s], root);
    assert_cli_success(&out_ok, "AC5 commit -F valid utf8");
    assert!(
        !String::from_utf8_lossy(&out_ok.stderr).contains(WARNING),
        "AC5 valid UTF-8 must not warn:\n{}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    assert_eq!(
        cs_head_msg_bytes(root),
        "中文 emoji 😀".as_bytes(),
        "AC8 valid UTF-8 MSG mismatch"
    );

    // AC6: `--json -F <0xE9 file>` emits valid JSON on stdout.
    fs::write(root.join("f.txt"), "4\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add 4");
    let out_json = run_libra_command(&["commit", "--no-verify", "--json", "-F", &msg_e9_s], root);
    assert_cli_success(&out_json, "AC6 commit --json -F 0xE9");
    let parsed: serde_json::Value =
        serde_json::from_slice(&out_json.stdout).expect("AC6 stdout must parse as valid JSON");
    assert!(parsed.is_object(), "AC6 JSON root must be object");
    assert!(
        String::from_utf8_lossy(&out_json.stderr).contains(WARNING),
        "AC6 warning should still go to stderr"
    );

    // AC7: `--quiet -F <0xE9 file>` still prints warning on stderr.
    fs::write(root.join("f.txt"), "5\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add 5");
    let out_quiet = run_libra_command(&["commit", "--no-verify", "--quiet", "-F", &msg_e9_s], root);
    assert_cli_success(&out_quiet, "AC7 commit --quiet -F 0xE9");
    assert!(
        String::from_utf8_lossy(&out_quiet.stderr).contains(WARNING),
        "AC7 --quiet must still print non-UTF-8 warning to stderr"
    );
}

/// Reject NUL-containing `-F` messages without changing repository state.
#[test]
fn commit_file_message_rejects_nul_without_state_changes() {
    const NUL_DIAGNOSTIC: &str = "a NUL byte in commit log message not allowed";
    const UTF8_WARNING: &str = "Warning: commit message did not conform to UTF-8.";

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("tracked.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "create base commit",
    );

    fs::write(root.join("tracked.txt"), "staged change\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage change before rejected commits",
    );

    let objects_before = super::count_objects_snapshot(root);
    let head_before = cs_head_oid(root);
    let head_file_before = fs::read(root.join(".libra/HEAD")).ok();
    let index_before = fs::read(root.join(".libra/index")).unwrap();
    let refs_before = run_libra_command(&["show-ref"], root);
    assert_cli_success(&refs_before, "show-ref before rejected commits");
    let refs_before = refs_before.stdout;

    let assert_state_unchanged = |label: &str| {
        super::assert_no_objects_written(root, &objects_before, label);
        assert_eq!(cs_head_oid(root), head_before, "{label}: HEAD changed");
        assert_eq!(
            fs::read(root.join(".libra/HEAD")).ok(),
            head_file_before,
            "{label}: HEAD file changed"
        );
        assert_eq!(
            fs::read(root.join(".libra/index")).unwrap(),
            index_before,
            "{label}: index changed"
        );
        let refs_after = run_libra_command(&["show-ref"], root);
        assert_cli_success(&refs_after, "show-ref after rejected commit");
        assert_eq!(refs_after.stdout, refs_before, "{label}: refs changed");
    };

    for (label, bom, little_endian) in [
        ("utf16le", [0xff, 0xfe], true),
        ("utf16be", [0xfe, 0xff], false),
    ] {
        let mut message = bom.to_vec();
        for unit in "Commit summary.\n".encode_utf16() {
            let bytes = if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            };
            message.extend_from_slice(&bytes);
        }
        assert!(message.contains(&0), "{label}: fixture must contain NUL");

        let path = root.join(format!(".msg-{label}.bin"));
        fs::write(&path, message).unwrap();
        let path = path.to_string_lossy().into_owned();
        let out = run_libra_command(&["commit", "--no-verify", "-F", &path], root);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(128), "{label}: {stderr}");
        assert!(
            stderr.contains(NUL_DIAGNOSTIC),
            "{label}: missing NUL diagnostic: {stderr}"
        );
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{label}: wrong error classification: {stderr}"
        );
        assert!(
            !stderr.contains(UTF8_WARNING),
            "{label}: NUL must be rejected before UTF-8 recoding: {stderr}"
        );
        assert_state_unchanged(label);
    }

    let out = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-F", "-"],
        root,
        "stdin\0message\n",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "stdin NUL: {stderr}");
    assert!(
        stderr.contains(NUL_DIAGNOSTIC),
        "stdin NUL: missing diagnostic: {stderr}"
    );
    assert_state_unchanged("stdin NUL");

    let valid_message = root.join(".msg-valid.txt");
    fs::write(&valid_message, "valid control\n").unwrap();
    let valid_message = valid_message.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-F", &valid_message], root),
        "NUL-free control commit",
    );
    assert_ne!(cs_head_oid(root), head_before, "control must advance HEAD");
    assert_eq!(cs_head_msg_bytes(root), b"valid control");
}

/// CS-15h AC1–AC3 (#757): partial commit removes a tracked file deleted in the
/// worktree from both the commit tree and the main index while leaving
/// unselected staged entries (`b` with B1) and unchanged files (`d`) intact.
#[tokio::test]
async fn commit_partial_pathspec_deleted_file() {
    use git_internal::internal::index::Index;

    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    fs::write(root.join("b"), "B0\n").unwrap();
    fs::write(root.join("c"), "C0\n").unwrap();
    fs::write(root.join("d"), "D0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b", "c", "d"], root), "add bcd");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );
    let ls_tree_before = run_libra_command(&["ls-tree", "-r", "HEAD"], root);
    assert_cli_success(&ls_tree_before, "ls-tree before");
    let expected_tree_lines: Vec<String> = String::from_utf8_lossy(&ls_tree_before.stdout)
        .lines()
        .filter(|line| !line.ends_with("\tc"))
        .map(str::to_string)
        .collect();
    assert_eq!(expected_tree_lines.len(), 2);

    // Delete `c` in worktree only (unstaged deletion), stage modified `b` (B1), leave `d` untouched.
    // Removing `c` before `libra add b` keeps the operation-log view synced before `snap_before`.
    fs::remove_file(root.join("c")).unwrap();
    fs::write(root.join("b"), "B1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], root), "stage b=B1");

    let idx_before = Index::load(root.join(".libra/index")).expect("load index before");
    let b_before = format!("{}", idx_before.get("b", 0).expect("b before"));
    let d_before = format!("{}", idx_before.get("d", 0).expect("d before"));
    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root).await;

    let out = run_libra_command(&["commit", "--no-verify", "-m", "d", "--", "c"], root);
    assert_cli_success(&out, "AC1 commit -m d -- c");

    // AC1: `ls-tree -r HEAD` equals original HEAD tree minus `c`.
    let ls_tree_after = run_libra_command(&["ls-tree", "-r", "HEAD"], root);
    assert_cli_success(&ls_tree_after, "ls-tree after");
    let actual_tree_lines: Vec<String> = String::from_utf8_lossy(&ls_tree_after.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        actual_tree_lines, expected_tree_lines,
        "AC1: new HEAD tree must equal old HEAD tree minus `c`"
    );

    // AC2: main index no longer contains `c`.
    let idx_after = Index::load(root.join(".libra/index")).expect("load index after");
    assert!(
        idx_after.get("c", 0).is_none(),
        "AC2: main index must remove `c`"
    );

    // AC3: SNAP-Δ verification (main index `b`/`d` & worktree untouched, full SNAP-Δ on SQLite).
    assert_eq!(
        format!("{}", idx_after.get("b", 0).expect("b after")),
        b_before
    );
    assert_eq!(
        format!("{}", idx_after.get("d", 0).expect("d after")),
        d_before
    );
    assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "B1\n");
    assert_eq!(fs::read_to_string(root.join("d")).unwrap(), "D0\n");
    assert!(!root.join("c").exists());

    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(root)
            .await
            .expect("capture snap after CS-15h");
        assert_eq!(after.symbolic_refs, before.symbolic_refs);
        assert_eq!(after.worktree, before.worktree, "AC3 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.legacy_config, before.legacy_config);
        assert_eq!(after.notes, before.notes);
        assert_eq!(after.pack_files, before.pack_files);
        let before_idx = before.index.as_ref().expect("index before");
        let after_idx = after.index.as_ref().expect("index after");
        assert_eq!(
            after_idx.extensions, before_idx.extensions,
            "AC3 index extensions unchanged"
        );
        let expected_entries: Vec<_> = before_idx
            .entries
            .iter()
            .filter(|e| e.path != "c")
            .cloned()
            .collect();
        assert_eq!(
            after_idx.entries, expected_entries,
            "AC3 index delta must only remove `c`"
        );
        let oplog_oids = cs_collect_new_oplog_oids(root, &before, &after);
        for (oid, info) in &after.objects {
            if !before.objects.contains_key(oid) {
                let allowed = info.obj_type == "commit"
                    || info.obj_type == "tree"
                    || oplog_oids.contains(oid);
                assert!(
                    allowed,
                    "AC3 unexpected new object type {} ({oid})",
                    info.obj_type
                );
            }
        }
    }
}

/// CS-15d AC1–AC7 (#757): partial commit previews (`--dry-run`, `--porcelain`,
/// `--short`, `--only --porcelain`) with strict V-6 SNAP-EQ, unmatched /
/// untracked pathspec rejection (`LBR-CLI-003`), and refusal during merge
/// (`cannot do a partial commit during a merge.`).
///
/// Expected porcelain/short output matches Git `builtin/commit.c:497-586` on
/// fixture (`a` staged A1/worktree A2, `b` staged B1/worktree B1, untracked `u`):
/// - `git commit --porcelain -- a` -> `"M  a\n M b\n?? u\n"`
/// - `git commit --short -- a` -> `"M  a\n M b\n?? u\n"`
/// - `git commit --only --porcelain -- a` -> `"M  a\n M b\n?? u\n"`
#[tokio::test]
async fn commit_partial_preview_and_guards() {
    const EXPECTED_PORCELAIN: &[u8] = b"M  a\n M b\n?? u\n";

    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    fs::write(root.join("a"), "A0\n").unwrap();
    fs::write(root.join("b"), "B0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a", "b"], root), "add ab");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );

    // Stage `a`=A1, then write `a`=A2, untracked `u`, and `b`=B1, and stage `b`
    // last so operation-log v2 already reflects the worktree before AC4/AC5.
    fs::write(root.join("a"), "A1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], root), "stage A1");
    fs::write(root.join("a"), "A2\n").unwrap();
    fs::write(root.join("u"), "U\n").unwrap();
    fs::write(root.join("b"), "B1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], root), "stage B1");

    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root).await;
    let head_before = cs_head_oid(root);
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    // AC1: `--dry-run -- a` lists only `a` under "Changes to be committed:".
    let dry = run_libra_command(&["commit", "--dry-run", "--", "a"], root);
    assert_cli_success(&dry, "AC1 --dry-run -- a");
    let dry_stdout = String::from_utf8_lossy(&dry.stdout);
    let staged_section = dry_stdout
        .split("Changes to be committed:")
        .nth(1)
        .expect("AC1 stdout must contain Changes to be committed:")
        .split("Changes not staged for commit:")
        .next()
        .unwrap_or("");
    assert!(
        staged_section.contains("modified: a"),
        "AC1 staged section must list `a`:\n{dry_stdout}"
    );
    assert!(
        !staged_section.contains("modified: b"),
        "AC1 staged section must NOT list `b`:\n{dry_stdout}"
    );

    // AC2: `--porcelain -- a`
    let porc = run_libra_command(&["commit", "--porcelain", "--", "a"], root);
    assert_cli_success(&porc, "AC2 --porcelain -- a");
    assert_eq!(
        porc.stdout,
        EXPECTED_PORCELAIN,
        "AC2 porcelain mismatch:\n{}",
        String::from_utf8_lossy(&porc.stdout)
    );

    // AC3: `--short -- a`
    let short = run_libra_command(&["commit", "--short", "--", "a"], root);
    assert_cli_success(&short, "AC3 --short -- a");
    assert_eq!(
        short.stdout,
        EXPECTED_PORCELAIN,
        "AC3 short mismatch:\n{}",
        String::from_utf8_lossy(&short.stdout)
    );

    // AC7: `--only --porcelain -- a`
    let only_porc = run_libra_command(&["commit", "--only", "--porcelain", "--", "a"], root);
    assert_cli_success(&only_porc, "AC7 --only --porcelain -- a");
    assert_eq!(
        only_porc.stdout,
        EXPECTED_PORCELAIN,
        "AC7 --only --porcelain mismatch:\n{}",
        String::from_utf8_lossy(&only_porc.stdout)
    );

    // Strict V-6 SNAP-EQ after all previews.
    assert_eq!(cs_head_oid(root), head_before);
    assert_eq!(fs::read(root.join(".libra/index")).unwrap(), index_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_before.as_ref(),
        &super::snapshot::SnapCompareOptions::strict(),
    )
    .await;

    // AC4: nonexistent path `nope` -> LBR-CLI-003 + failed_command SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = cs_capture_snap_if_sqlite(root).await;
    let ac4 = run_libra_command_with_env(
        &["commit", "-m", "x", "--", "nope"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac4.status.success(), "AC4 must fail");
    let (_stderr_ac4, report_ac4) = parse_cli_error_stderr(&ac4.stderr);
    assert_eq!(report_ac4.error_code, "LBR-CLI-003");
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac4.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC5: untracked file `u` -> LBR-CLI-003 + failed_command SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac5 = cs_capture_snap_if_sqlite(root).await;
    let ac5 = run_libra_command_with_env(
        &["commit", "-m", "x", "--", "u"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac5.status.success(), "AC5 must fail");
    let (_stderr_ac5, report_ac5) = parse_cli_error_stderr(&ac5.stderr);
    assert_eq!(report_ac5.error_code, "LBR-CLI-003");
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac5.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC6: conflicted merge -> `cannot do a partial commit during a merge.` + SNAP-EQ.
    let merge_repo = cs_init_unsigned_repo();
    let mroot = merge_repo.path();
    fs::write(mroot.join("a"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], mroot), "merge add base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], mroot),
        "merge commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feat"], mroot),
        "switch feat",
    );
    fs::write(mroot.join("a"), "feat\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], mroot), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "feat"], mroot),
        "commit feat",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], mroot),
        "switch main",
    );
    fs::write(mroot.join("a"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], mroot), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "main"], mroot),
        "commit main",
    );
    let merge_conflict = run_libra_command(&["merge", "feat"], mroot);
    assert!(
        !merge_conflict.status.success(),
        "expected merge conflict in AC6 fixture"
    );

    // AC6a: immediately after merge conflict (`MERGE_HEAD` + conflicted index),
    // partial commit refuses with `cannot do a partial commit during a merge.`
    let head_m_before = cs_head_oid(mroot);
    let idx_m_before = fs::read(mroot.join(".libra/index")).unwrap();
    let ac6 = run_libra_command(&["commit", "-m", "x", "--", "a"], mroot);
    assert!(!ac6.status.success(), "AC6 must fail during merge");
    let stderr_ac6 = String::from_utf8_lossy(&ac6.stderr);
    assert!(
        stderr_ac6.contains("cannot do a partial commit during a merge."),
        "AC6 stderr mismatch:\n{stderr_ac6}"
    );
    assert_eq!(cs_head_oid(mroot), head_m_before);
    assert_eq!(fs::read(mroot.join(".libra/index")).unwrap(), idx_m_before);

    // AC6b: after staging the resolution (`libra add a`, still in-progress merge
    // with `MERGE_HEAD` active and operation-log synced), partial commit still
    // refuses with the exact message and full V-6 SNAP-EQ.
    fs::write(mroot.join("a"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a"], mroot), "stage resolved a");
    #[cfg(feature = "storage-sqlite")]
    let snap_ac6 = cs_capture_snap_if_sqlite(mroot).await;
    let ac6_resolved = run_libra_command(&["commit", "-m", "x", "--", "a"], mroot);
    assert!(
        !ac6_resolved.status.success(),
        "AC6 resolved-in-merge partial commit must fail"
    );
    let stderr_ac6_res = String::from_utf8_lossy(&ac6_resolved.stderr);
    assert!(
        stderr_ac6_res.contains("cannot do a partial commit during a merge."),
        "AC6 resolved stderr mismatch:\n{stderr_ac6_res}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        mroot,
        snap_ac6.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;
}

/// CS-15f AC1–AC7 (#757, #786): `--only` without paths rejects unless
/// `--allow-empty` or (`--amend` without plain `--fixup`), and the allowed
/// forms leave the main index and worktree completely unchanged.
#[tokio::test]
async fn commit_only_without_paths_rules() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    // Seed parent `p` and HEAD with message "orig message".
    fs::write(root.join("b"), "B0\n").unwrap();
    fs::write(root.join("c"), "C0\n").unwrap();
    fs::write(root.join("w"), "W0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b", "c", "w"], root), "add bcw");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "parent p"], root),
        "commit p",
    );
    let p_oid = cs_head_oid(root);

    fs::write(root.join("c"), "C1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c"], root), "stage c1");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "orig message"], root),
        "commit orig message",
    );
    let head_tree_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root).stdout)
            .trim()
            .to_string();

    // Populate index with staged mod `b`, staged new `n`, unchanged `c`; worktree mod `w`.
    // Writing `w` before `libra add b n` keeps operation-log v2 synced before AC1.
    fs::write(root.join("b"), "B1\n").unwrap();
    fs::write(root.join("n"), "N1\n").unwrap();
    fs::write(root.join("w"), "W1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b", "n"], root),
        "stage b and n",
    );

    // AC1: `--only -m x` without paths fails.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac1 = cs_capture_snap_if_sqlite(root).await;
    let ac1 = run_libra_command(&["commit", "--only", "-m", "x"], root);
    assert!(!ac1.status.success(), "AC1 must fail");
    assert!(
        String::from_utf8_lossy(&ac1.stderr)
            .contains("No paths with --include/--only does not make sense."),
        "AC1 stderr mismatch:\n{}",
        String::from_utf8_lossy(&ac1.stderr)
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac1.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC2: `--amend --only --fixup=<p>` without paths fails.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac2 = cs_capture_snap_if_sqlite(root).await;
    let ac2 = run_libra_command(
        &["commit", "--amend", "--only", &format!("--fixup={p_oid}")],
        root,
    );
    assert!(!ac2.status.success(), "AC2 must fail");
    assert!(
        String::from_utf8_lossy(&ac2.stderr)
            .contains("No paths with --include/--only does not make sense."),
        "AC2 stderr mismatch:\n{}",
        String::from_utf8_lossy(&ac2.stderr)
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac2.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC3 & AC4: `--only --allow-empty -m y` creates empty commit with HEAD's tree, index & worktree untouched.
    let index_bytes_ac3 = fs::read(root.join(".libra/index")).unwrap();
    #[cfg(feature = "storage-sqlite")]
    let snap_ac3 = cs_capture_snap_if_sqlite(root).await;
    let ac3 = run_libra_command(
        &[
            "commit",
            "--no-verify",
            "--only",
            "--allow-empty",
            "-m",
            "y",
        ],
        root,
    );
    assert_cli_success(&ac3, "AC3 --only --allow-empty -m y");
    let tree_ac3 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        tree_ac3, head_tree_before,
        "AC3 tree must equal original HEAD tree"
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_bytes_ac3,
        "AC4 main index must be completely unchanged"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_ac3 {
        let after = super::snapshot::capture_snapshot(root)
            .await
            .expect("capture snap after AC3");
        assert_eq!(after.index, before.index, "AC4 index unchanged");
        assert_eq!(after.worktree, before.worktree, "AC4 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.notes, before.notes);
        let oplog_oids = cs_collect_new_oplog_oids(root, &before, &after);
        for (oid, info) in &after.objects {
            if !before.objects.contains_key(oid) {
                let allowed = info.obj_type == "commit" || oplog_oids.contains(oid);
                assert!(
                    allowed,
                    "AC4 only new commit (or op-log view artifact) allowed (saw {} {oid})",
                    info.obj_type
                );
            }
        }
    }

    // AC5, AC6, AC7: `--amend --only -m z` rewrites message only, keeping tree, index, and worktree intact.
    let index_bytes_ac5 = fs::read(root.join(".libra/index")).unwrap();
    #[cfg(feature = "storage-sqlite")]
    let snap_ac5 = cs_capture_snap_if_sqlite(root).await;
    let ac5 = run_libra_command(
        &["commit", "--no-verify", "--amend", "--only", "-m", "z"],
        root,
    );
    assert_cli_success(&ac5, "AC5 --amend --only -m z");
    let tree_ac5 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        tree_ac5, head_tree_before,
        "AC5 tree must equal amended commit's tree"
    );
    assert_eq!(cs_head_msg_bytes(root), b"z", "AC7 message must be `z`");
    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_bytes_ac5,
        "AC6 main index must be completely unchanged"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_ac5 {
        let after = super::snapshot::capture_snapshot(root)
            .await
            .expect("capture snap after AC5");
        assert_eq!(after.index, before.index, "AC6 index unchanged");
        assert_eq!(after.worktree, before.worktree, "AC6 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.notes, before.notes);
        let oplog_oids = cs_collect_new_oplog_oids(root, &before, &after);
        for (oid, info) in &after.objects {
            if !before.objects.contains_key(oid) {
                let allowed = info.obj_type == "commit" || oplog_oids.contains(oid);
                assert!(
                    allowed,
                    "AC6 only new commit (or op-log view artifact) allowed (saw {} {oid})",
                    info.obj_type
                );
            }
        }
    }
}

/// CS-15a AC1–AC7 (#786, #790 pre-req): `-i`/`--include <pathspec>` stages the
/// selected worktree paths on top of the current staged index and commits both,
/// enforces `-i` missing-paths / `-i -o` / `-i -a` errors, and preserves main
/// index when `pre-commit` hook fails (`LBR-REPO-003`).
#[tokio::test]
async fn commit_include_pathspec() {
    use git_internal::internal::index::Index;

    fn setup_include_repo() -> tempfile::TempDir {
        let repo = cs_init_unsigned_repo();
        let root = repo.path();
        fs::write(root.join("a"), "A0\n").unwrap();
        fs::write(root.join("b"), "B0\n").unwrap();
        fs::write(root.join("c"), "C0\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "a", "b", "c"], root), "add abc");
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
            "base commit",
        );
        // `a` unstaged edit in worktree, `b` staged edit, `c` unchanged.
        fs::write(root.join("a"), "A_WORKTREE\n").unwrap();
        fs::write(root.join("b"), "B_STAGED\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "b"], root), "stage b");
        repo
    }

    // AC1–AC3: `libra commit -i -m x -- a` commits both `a` (worktree) and `b` (staged).
    let repo1 = setup_include_repo();
    let root1 = repo1.path();
    let idx_before = Index::load(root1.join(".libra/index")).expect("index before");
    let b_before = format!("{}", idx_before.get("b", 0).expect("b before"));
    let c_before = format!("{}", idx_before.get("c", 0).expect("c before"));
    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root1).await;

    let ac1 = run_libra_command(
        &["commit", "--no-verify", "-i", "-m", "x", "--", "a"],
        root1,
    );
    assert_cli_success(&ac1, "AC1 commit -i -m x -- a");

    let head_a = run_libra_command(&["cat-file", "-p", "HEAD:a"], root1);
    assert_cli_success(&head_a, "cat-file HEAD:a");
    assert_eq!(String::from_utf8_lossy(&head_a.stdout), "A_WORKTREE\n");

    let head_b = run_libra_command(&["cat-file", "-p", "HEAD:b"], root1);
    assert_cli_success(&head_b, "cat-file HEAD:b");
    assert_eq!(String::from_utf8_lossy(&head_b.stdout), "B_STAGED\n");

    let head_a_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a"], root1).stdout)
            .trim()
            .to_string();
    let idx_after = Index::load(root1.join(".libra/index")).expect("index after");
    assert_eq!(
        idx_after.get("a", 0).expect("a after").hash.to_string(),
        head_a_oid
    );
    assert_eq!(
        format!("{}", idx_after.get("b", 0).expect("b after")),
        b_before
    );
    assert_eq!(
        format!("{}", idx_after.get("c", 0).expect("c after")),
        c_before
    );

    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(root1)
            .await
            .expect("capture snap after AC1");
        assert_eq!(after.worktree, before.worktree, "AC3 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.notes, before.notes);
        assert_eq!(after.pack_files, before.pack_files);
        let before_idx = before.index.as_ref().expect("idx before");
        let after_idx = after.index.as_ref().expect("idx after");
        assert_eq!(after_idx.extensions, before_idx.extensions);
        let mut expected_entries = before_idx.entries.clone();
        for entry in &mut expected_entries {
            if entry.path == "a" {
                entry.oid = head_a_oid.clone();
            }
        }
        assert_eq!(
            after_idx.entries, expected_entries,
            "AC3 index delta must only update `a`'s OID"
        );
    }

    // AC4, AC5, AC6: error diagnostics + SNAP-EQ.
    let repo2 = setup_include_repo();
    let root2 = repo2.path();
    for (label, args, expected_stderr) in [
        (
            "AC4 -i without paths",
            vec!["commit", "-i", "-m", "x"],
            "No paths with --include/--only does not make sense.",
        ),
        (
            "AC5 -i -o",
            vec!["commit", "-i", "-o", "-m", "x", "--", "a"],
            "options '-i/--include' and '-o/--only' cannot be used together",
        ),
        (
            "AC6 -i -a",
            vec!["commit", "-i", "-a", "-m", "x", "--", "a"],
            "options '-i/--include' and '-a/--all' cannot be used together",
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(root2).await;
        let out = run_libra_command(&args, root2);
        assert!(!out.status.success(), "{label} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_stderr),
            "{label} expected stderr containing {expected_stderr:?}, got:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root2,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }

    // AC7: failing `pre-commit` fails with `LBR-REPO-003` and leaves main index & HEAD unchanged.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let outer3 = tempfile::tempdir().expect("create outer tempdir for AC7");
        let home3 = outer3.path().join("home");
        let config_home3 = home3.join(".config");
        let root3 = outer3.path().join("repo");
        fs::create_dir_all(&config_home3).unwrap();
        fs::create_dir_all(&root3).unwrap();
        let run3 = |args: &[&str], extra_env: &[(&str, &str)]| {
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
            cmd.args(args)
                .current_dir(&root3)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("XDG_CONFIG_HOME", &config_home3)
                .env("LIBRA_CONFIG_GLOBAL_DB", home3.join(".libra/config.db"))
                .env(
                    "LIBRA_CONFIG_SYSTEM_DB",
                    home3.join(".libra/system-config.db"),
                )
                .env("LANG", "C")
                .env("LC_ALL", "C")
                .env("LIBRA_TEST", "1");
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            // Restore the private HOME last so no dynamic `extra_env` key can
            // leak the ambient host HOME/USERPROFILE into the launched child.
            cmd.env("HOME", &home3).env("USERPROFILE", &home3);
            cmd.output().expect("spawn libra in AC7")
        };
        assert_cli_success(&run3(&["init", "--vault", "false"], &[]), "AC7 init");
        assert_cli_success(
            &run3(&["config", "user.name", "Test User"], &[]),
            "AC7 name",
        );
        assert_cli_success(
            &run3(&["config", "user.email", "test@example.com"], &[]),
            "AC7 email",
        );
        fs::write(root3.join("a"), "A0\n").unwrap();
        fs::write(root3.join("b"), "B0\n").unwrap();
        fs::write(root3.join("c"), "C0\n").unwrap();
        assert_cli_success(&run3(&["add", "a", "b", "c"], &[]), "AC7 add abc");
        assert_cli_success(
            &run3(&["commit", "--no-verify", "-m", "base"], &[]),
            "AC7 base commit",
        );
        fs::write(root3.join("a"), "A_WORKTREE\n").unwrap();
        fs::write(root3.join("b"), "B_STAGED\n").unwrap();
        assert_cli_success(&run3(&["add", "b"], &[]), "AC7 stage b");

        let hooks_dir = root3.join(".libra/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook = hooks_dir.join("pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let head_pre = String::from_utf8_lossy(&run3(&["rev-parse", "HEAD"], &[]).stdout)
            .trim()
            .to_string();
        let index_bytes_pre = fs::read(root3.join(".libra/index")).unwrap();
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(&root3).await;

        let ac7 = run3(
            &["commit", "-i", "-m", "x", "--", "a"],
            &[("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!ac7.status.success(), "AC7 must fail on pre-commit exit 1");
        let (stderr_ac7, report_ac7) = parse_cli_error_stderr(&ac7.stderr);
        assert_eq!(
            report_ac7.error_code, "LBR-REPO-003",
            "AC7 expected LBR-REPO-003, stderr:\n{stderr_ac7}"
        );
        assert_eq!(
            String::from_utf8_lossy(&run3(&["rev-parse", "HEAD"], &[]).stdout).trim(),
            head_pre
        );
        assert_eq!(
            fs::read(root3.join(".libra/index")).unwrap(),
            index_bytes_pre,
            "AC7 main index must remain unchanged when pre-commit fails"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            &root3,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }
}

/// Partial commit (`--only`, positional `<pathspec>`, `-i`/`--include`, and
/// `--amend --only`) must synchronize selected paths onto the live main index
/// before advancing `HEAD` so a live-index publish failure never leaves `HEAD`
/// advanced behind a stale live index (which would invite duplicate commits on
/// retry).
#[test]
fn commit_partial_live_index_publish_failure_does_not_advance_head() {
    let cases: &[(&str, &[&str], &str, bool, bool)] = &[
        (
            "only-before-replace",
            &[
                "commit",
                "-o",
                "-m",
                "partial only",
                "--no-verify",
                "--",
                "a.txt",
            ],
            "before-replace",
            false,
            false,
        ),
        (
            "only-epoch-file",
            &[
                "commit",
                "-o",
                "-m",
                "partial only epoch",
                "--no-verify",
                "--",
                "a.txt",
            ],
            "epoch-file",
            false,
            false,
        ),
        (
            "positional-before-replace",
            &[
                "commit",
                "-m",
                "partial positional",
                "--no-verify",
                "--",
                "a.txt",
            ],
            "before-replace",
            false,
            false,
        ),
        (
            "include-before-replace",
            &[
                "commit",
                "-i",
                "-m",
                "partial include",
                "--no-verify",
                "--",
                "a.txt",
            ],
            "before-replace",
            true,
            false,
        ),
        (
            "amend-only-before-replace",
            &[
                "commit",
                "--amend",
                "-o",
                "-m",
                "amend partial only",
                "--no-verify",
                "--",
                "a.txt",
            ],
            "before-replace",
            false,
            true,
        ),
    ];

    for &(label, commit_args, fail_stage, includes_b, is_amend) in cases {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();

        fs::write(p.join("a.txt"), "A0\n").expect("write a0");
        fs::write(p.join("b.txt"), "B0\n").expect("write b0");
        assert_cli_success(
            &run_libra_command(&["add", "a.txt", "b.txt"], p),
            "add base",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        fs::write(p.join("a.txt"), "A_STAGED\n").expect("write a staged");
        fs::write(p.join("b.txt"), "B_STAGED\n").expect("write b staged");
        assert_cli_success(
            &run_libra_command(&["add", "a.txt", "b.txt"], p),
            "stage a and b",
        );
        fs::write(p.join("a.txt"), "A_WORKTREE\n").expect("write a worktree");

        let head_before =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
                .trim()
                .to_string();
        let index_path = p.join(".libra/index");
        let index_bytes_before = fs::read(&index_path).expect("read index before");
        let index_before =
            git_internal::internal::index::Index::load(&index_path).expect("load index before");
        let a_staged_hash = index_before
            .get("a.txt", 0)
            .expect("a.txt staged before")
            .hash;
        let b_staged_hash = index_before
            .get("b.txt", 0)
            .expect("b.txt staged before")
            .hash;

        let failed = run_libra_command_with_stdin_and_env(
            commit_args,
            p,
            "",
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_ERROR_JSON", "1"),
                ("LIBRA_TEST_INDEX_TX_FAIL", fail_stage),
            ],
        );
        assert!(
            !failed.status.success(),
            "{label}: partial commit must fail when live index publish fails"
        );
        let (stderr, report) = parse_cli_error_stderr(&failed.stderr);
        assert_eq!(
            report.error_code, "LBR-IO-002",
            "{label}: expected LBR-IO-002, got stderr:\n{stderr}"
        );

        let head_after_fail =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
                .trim()
                .to_string();
        assert_eq!(
            head_after_fail, head_before,
            "{label}: HEAD must NOT advance when live index publish fails"
        );

        if fail_stage == "before-replace" {
            assert_eq!(
                fs::read(&index_path).expect("read index after before-replace fail"),
                index_bytes_before,
                "{label}: live index bytes must remain untouched on pre-replace failure"
            );
        }
        if fail_stage == "epoch-file" {
            assert!(
                stderr.contains("live index rollback failed"),
                "{label}: post-swap rollback failure must be reported in stderr:\n{stderr}"
            );
            assert!(
                stderr.contains("partial-commit-index-recovery-"),
                "{label}: post-swap rollback failure must report recovery backup path:\n{stderr}"
            );
            let recovery_files: Vec<_> = fs::read_dir(p.join(".libra/tmp"))
                .expect("read .libra/tmp")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("partial-commit-index-recovery-"))
                })
                .collect();
            assert_eq!(
                recovery_files.len(),
                1,
                "{label}: expected exactly one recovery snapshot in .libra/tmp, got {recovery_files:?}"
            );
            let recovery_index = git_internal::internal::index::Index::load(&recovery_files[0])
                .expect("load recovery snapshot");
            assert_eq!(
                recovery_index.get("a.txt", 0).map(|e| e.hash),
                Some(a_staged_hash),
                "{label}: recovery snapshot must preserve pre-commit staged a.txt"
            );
            assert_eq!(
                recovery_index.get("b.txt", 0).map(|e| e.hash),
                Some(b_staged_hash),
                "{label}: recovery snapshot must preserve pre-commit staged b.txt"
            );
        }
        let index_after_fail = git_internal::internal::index::Index::load(&index_path)
            .expect("load index after failure");
        assert_eq!(
            index_after_fail.get("a.txt", 0).map(|e| e.hash),
            Some(a_staged_hash),
            "{label}: live index must preserve pre-commit staged a.txt after failure"
        );
        assert_eq!(
            index_after_fail.get("b.txt", 0).map(|e| e.hash),
            Some(b_staged_hash),
            "{label}: live index must preserve pre-commit staged b.txt after failure"
        );

        // Retrying the same partial commit after clearing the fault succeeds
        // cleanly with exactly one commit (no duplicate commit) and updates
        // selected paths in the live index.
        let retried = run_libra_command(commit_args, p);
        assert_cli_success(&retried, &format!("{label}: retry partial commit"));

        let head_after_retry =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
                .trim()
                .to_string();
        assert_ne!(
            head_after_retry, head_before,
            "{label}: retry must advance HEAD"
        );
        if !is_amend {
            let parent =
                String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^"], p).stdout)
                    .trim()
                    .to_string();
            assert_eq!(
                parent, head_before,
                "{label}: retry must produce exactly one commit on top of original HEAD"
            );
        }

        let head_a = run_libra_command(&["show", "HEAD:a.txt"], p);
        assert_cli_success(&head_a, &format!("{label}: show HEAD:a.txt"));
        assert_eq!(String::from_utf8_lossy(&head_a.stdout), "A_WORKTREE\n");

        let head_b = run_libra_command(&["show", "HEAD:b.txt"], p);
        assert_cli_success(&head_b, &format!("{label}: show HEAD:b.txt"));
        let expected_b = if includes_b { "B_STAGED\n" } else { "B0\n" };
        assert_eq!(String::from_utf8_lossy(&head_b.stdout), expected_b);

        let index_after_retry = git_internal::internal::index::Index::load(&index_path)
            .expect("load index after retry");
        assert_ne!(
            index_after_retry.get("a.txt", 0).map(|e| e.hash),
            Some(a_staged_hash),
            "{label}: retry must update a.txt in live index to committed worktree content"
        );
        assert_eq!(
            index_after_retry.get("b.txt", 0).map(|e| e.hash),
            Some(b_staged_hash),
            "{label}: retry must keep b.txt staged in live index"
        );
    }
}

/// If a partial commit publishes its updated live index before `HEAD` moves and
/// the subsequent `HEAD` update fails (for example due to a fenced race), the
/// held `IndexTxLock` rolls the live index back to its exact pre-publish state.
#[tokio::test]
#[serial(cwd, env)]
async fn commit_partial_head_update_failure_rolls_back_live_index() {
    let repo = tempdir().expect("create temp repo");
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);
    libra::command::commit::ensure_bridge_vcs_port_registered_for_test();
    test::setup_with_new_libra_in(p).await;
    libra::internal::config::ConfigKv::set("user.name", "Partial Tester", false)
        .await
        .expect("set user.name");
    libra::internal::config::ConfigKv::set("user.email", "partial@example.com", false)
        .await
        .expect("set user.email");

    fs::write(p.join("a.txt"), "A0\n").expect("write a0");
    fs::write(p.join("b.txt"), "B0\n").expect("write b0");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], p),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base_oid = libra::internal::head::Head::current_commit()
        .await
        .expect("base HEAD")
        .to_string();

    fs::write(p.join("a.txt"), "A_STAGED\n").expect("write a staged");
    fs::write(p.join("b.txt"), "B_STAGED\n").expect("write b staged");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], p),
        "stage a and b",
    );
    fs::write(p.join("a.txt"), "A_WORKTREE\n").expect("write a worktree");

    let index_path = p.join(".libra/index");
    let index_before =
        git_internal::internal::index::Index::load(&index_path).expect("load index before");
    let a_staged_hash = index_before
        .get("a.txt", 0)
        .expect("a.txt staged before")
        .hash;
    let b_staged_hash = index_before
        .get("b.txt", 0)
        .expect("b.txt staged before")
        .hash;

    let pause_dir = tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let _env_test = test::ScopedEnvVar::set("LIBRA_TEST", "1");
    let _env_ready = test::ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready);
    let _env_go = test::ScopedEnvVar::set("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go);

    let output = OutputConfig::default();
    let partial_fut = libra::command::commit::run_commit(
        CommitArgs {
            message: Some("fenced partial".to_string()),
            only: true,
            paths: vec!["a.txt".to_string()],
            no_verify: true,
            expected_parent: Some(libra::command::commit::ExpectedParent::Commit(
                base_oid.clone(),
            )),
            expected_head_ref: Some(libra::command::commit::HeadRef::Branch("main".to_string())),
            ..CommitArgs::default()
        },
        &output,
    );
    let competing_fut = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for partial commit pause marker"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let out = run_libra_command(
            &["commit", "--allow-empty", "-m", "competing", "--no-verify"],
            p,
        );
        assert_cli_success(&out, "competing commit");
        let competing_head = libra::internal::head::Head::current_commit()
            .await
            .expect("competing HEAD")
            .to_string();
        fs::write(&go, b"go\n").expect("release partial commit");
        competing_head
    };

    let (partial_res, competing_head) = tokio::join!(partial_fut, competing_fut);
    let err = partial_res.expect_err("fenced partial commit must fail after competing HEAD move");
    assert!(
        matches!(err, libra::command::commit::CommitError::BridgeFenceChanged),
        "expected BridgeFenceChanged, got {err:?}"
    );

    let final_head = libra::internal::head::Head::current_commit()
        .await
        .expect("final HEAD")
        .to_string();
    assert_eq!(
        final_head, competing_head,
        "HEAD must remain at the competing commit"
    );

    let index_after =
        git_internal::internal::index::Index::load(&index_path).expect("load index after rollback");
    assert_eq!(
        index_after.get("a.txt", 0).map(|e| e.hash),
        Some(a_staged_hash),
        "live index a.txt must roll back to pre-publish staged hash when HEAD update fails"
    );
    assert_eq!(
        index_after.get("b.txt", 0).map(|e| e.hash),
        Some(b_staged_hash),
        "live index b.txt must remain intact after rollback"
    );
}

#[cfg(unix)]
fn cs_write_exec_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).expect("write executable test script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("chmod executable test script");
    path
}

#[cfg(unix)]
fn cs_require_host_tool(tool: &str) {
    let ok = std::process::Command::new("sh")
        .args(["-c", &format!("command -v {tool} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "required host tool '{tool}' is not installed");
}

#[cfg(unix)]
fn cs_extract_gpgsig_and_unsigned_payload(raw_commit: &[u8]) -> (String, Vec<u8>) {
    let raw_str = String::from_utf8(raw_commit.to_vec()).expect("utf8 raw commit");
    let (headers, body) = raw_str
        .split_once("\n\n")
        .expect("commit object must have headers and body");
    let mut unsigned_headers: Vec<&str> = Vec::new();
    let mut sig_lines: Vec<&str> = Vec::new();
    let mut in_gpgsig = false;
    for line in headers.lines() {
        if let Some(first) = line.strip_prefix("gpgsig ") {
            in_gpgsig = true;
            sig_lines.push(first);
        } else if in_gpgsig {
            if let Some(cont) = line.strip_prefix(' ') {
                sig_lines.push(cont);
            } else {
                in_gpgsig = false;
                unsigned_headers.push(line);
            }
        } else {
            unsigned_headers.push(line);
        }
    }
    assert!(
        !sig_lines.is_empty(),
        "expected gpgsig header in commit:\n{raw_str}"
    );
    let sig_block = format!("{}\n", sig_lines.join("\n"));
    let unsigned = format!("{}\n\n{body}", unsigned_headers.join("\n")).into_bytes();
    (sig_block, unsigned)
}

/// CS-03a AC1–AC6 (#783): external `gpg.program` OpenPGP signing uses
/// `--status-fd=2 -bsau <key>`, passes the exact unsigned commit payload on
/// stdin, writes the exact signature block into `gpgsig`, follows Git key
/// precedence (`-S<keyid>` > `user.signingkey` > committer identity), and
/// falls back to the repository vault PGP key when `gpg.program` is unset.
#[cfg(unix)]
#[tokio::test]
async fn commit_gpg_program_sign() {
    use pgp::composed::{Deserializable, DetachedSignature, SignedPublicKey};

    let repo = tempdir().expect("create repo tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "default libra init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "C O"], root),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "co@example.com"], root),
        "set user.email",
    );

    let ext_dir = tempdir().expect("create external script tempdir");
    let bin_dir = ext_dir.path().join("bin");
    let log_dir = ext_dir.path().join("logs");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::create_dir_all(&log_dir).expect("mkdir logs");

    let expected_sig = "-----BEGIN PGP SIGNATURE-----\n\niQEzFAKEPGPSIGNATUREBLOCK0123456789\n=ABCD\n-----END PGP SIGNATURE-----\n";
    let argv_log = log_dir.join("argv.txt");
    let stdin_log = log_dir.join("stdin.bin");
    let invoked_flag = log_dir.join("invoked.flag");

    let fake_gpg_body = format!(
        "#!/bin/sh\n\
         : > '{invoked}'\n\
         : > '{argv}'\n\
         for a in \"$@\"; do printf '%s\\n' \"$a\" >> '{argv}'; done\n\
         cat > '{stdin}'\n\
         printf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\n\
         printf '%s' '{sig}'\n\
         exit 0\n",
        invoked = invoked_flag.display(),
        argv = argv_log.display(),
        stdin = stdin_log.display(),
        sig = expected_sig,
    );
    cs_write_exec_script(&bin_dir, "fake-gpg", &fake_gpg_body);

    let custom_path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin_dir.display());
    let base_env: Vec<(&str, &str)> = vec![
        ("PATH", &custom_path),
        ("GIT_COMMITTER_NAME", "C O"),
        ("GIT_COMMITTER_EMAIL", "co@example.com"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ("GIT_AUTHOR_NAME", "A U"),
        ("GIT_AUTHOR_EMAIL", "au@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
    ];

    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.program", "fake-gpg"], root),
        "set gpg.program=fake-gpg",
    );

    // AC1 & AC2: `gpg.program=fake-gpg` writes exact signature block & passes exact unsigned commit bytes on stdin.
    fs::write(root.join("f.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage a");
    let ac1 =
        run_libra_command_with_env(&["commit", "--no-verify", "-S", "-m", "a"], root, &base_env);
    assert_cli_success(&ac1, "AC1 commit -S -m a");
    let raw_a = cs_head_raw_commit_bytes(root);
    let (sig_a, unsigned_a) = cs_extract_gpgsig_and_unsigned_payload(&raw_a);
    assert_eq!(
        sig_a, expected_sig,
        "AC1: gpgsig block must match fake-gpg output byte-for-byte"
    );
    let captured_stdin = fs::read(&stdin_log).expect("read captured stdin");
    assert_eq!(
        captured_stdin, unsigned_a,
        "AC2: fake-gpg stdin must match unsigned commit payload byte-for-byte"
    );

    // AC5 (also verified right away): without keyid or user.signingkey, last argv is committer identity `C O <co@example.com>`.
    let argv_a: Vec<String> = fs::read_to_string(&argv_log)
        .expect("read argv log")
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        argv_a,
        vec![
            "--status-fd=2".to_string(),
            "-bsau".to_string(),
            "C O <co@example.com>".to_string(),
        ],
        "AC5: default signing key must fall back to committer identity"
    );

    // AC4: `user.signingkey=U1` when no `-S<keyid>` is passed.
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.signingkey", "U1"], root),
        "set user.signingkey=U1",
    );
    fs::write(root.join("f.txt"), "u1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage u1");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-S", "-m", "u1"],
            root,
            &base_env,
        ),
        "AC4 commit with user.signingkey=U1",
    );
    let argv_u1: Vec<String> = fs::read_to_string(&argv_log)
        .expect("read argv log for U1")
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        argv_u1.as_slice(),
        &["--status-fd=2", "-bsau", "U1"],
        "AC4: argv last two items must be -bsau U1"
    );

    // AC3: `-SK2` overrides `user.signingkey=U1`.
    fs::write(root.join("f.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage b");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-SK2", "-m", "b"],
            root,
            &base_env,
        ),
        "AC3 commit -SK2 -m b",
    );
    let argv_k2: Vec<String> = fs::read_to_string(&argv_log)
        .expect("read argv log for K2")
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        argv_k2.as_slice(),
        &["--status-fd=2", "-bsau", "K2"],
        "AC3: argv must be --status-fd=2 -bsau K2"
    );

    // AC6: unset `gpg.program` -> falls back to repository vault key and verifies with vault pubkey via `pgp` crate (fake-gpg untouched).
    assert_cli_success(
        &run_libra_command(&["config", "unset", "gpg.program"], root),
        "unset gpg.program",
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "user.signingkey"], root),
        "unset user.signingkey",
    );
    let _ = fs::remove_file(&invoked_flag);
    fs::write(root.join("f.txt"), "d\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage d");
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "--no-verify", "-S", "-m", "d"], root, &base_env),
        "AC6 vault fallback commit -S -m d",
    );
    assert!(
        !invoked_flag.exists(),
        "AC6: fake-gpg must not run when gpg.program is unset"
    );
    let pub_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], root);
    assert_cli_success(&pub_out, "read vault.gpg.pubkey");
    let (pubkey, _) = SignedPublicKey::from_armor_single(pub_out.stdout.as_slice())
        .expect("parse vault.gpg.pubkey");
    let raw_d = cs_head_raw_commit_bytes(root);
    let (sig_d, unsigned_d) = cs_extract_gpgsig_and_unsigned_payload(&raw_d);
    let (detached, _) =
        DetachedSignature::from_armor_single(sig_d.as_bytes()).expect("parse vault gpgsig");
    let verified = detached.verify(&pubkey, &unsigned_d).is_ok()
        || pubkey
            .public_subkeys
            .iter()
            .any(|sub| detached.verify(sub, &unsigned_d).is_ok());
    assert!(
        verified,
        "AC6: vault fallback signature must verify against repository vault public key"
    );
}

/// CS-03j AC1–AC5 (#783): external `gpg.program` signing fails closed (with
/// V-6 SNAP-EQ) on non-zero exit (even with valid sig + SIG_CREATED), missing
/// SIG_CREATED, empty stdout, non-PGP garbage stdout, and inline SIG_CREATED.
#[cfg(unix)]
#[tokio::test]
async fn commit_gpg_program_sign_failures() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "commit base",
    );
    fs::write(root.join("f.txt"), "next\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage next");

    let ext_dir = tempdir().expect("create failure scripts tempdir");
    let bin_dir = ext_dir.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");

    let valid_sig =
        "-----BEGIN PGP SIGNATURE-----\n\niQEzVALIDBLOCK\n=AAAA\n-----END PGP SIGNATURE-----\n";
    let fixed_err = "FAKE_GPG_FIXED_DIAGNOSTIC_ERR_42";

    // AC1: exit 2 even though stdout has valid PGP signature and stderr has standalone SIG_CREATED + fixed stderr text.
    cs_write_exec_script(
        &bin_dir,
        "fake-gpg-fail",
        &format!(
            "#!/bin/sh\n\
             cat >/dev/null\n\
             printf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\n\
             printf '%s\\n' '{fixed_err}' >&2\n\
             printf '%s' '{valid_sig}'\n\
             exit 2\n"
        ),
    );
    // AC2: exit 0, valid sig, no SIG_CREATED line.
    cs_write_exec_script(
        &bin_dir,
        "fake-gpg-nostatus",
        &format!("#!/bin/sh\ncat >/dev/null\nprintf '%s' '{valid_sig}'\nexit 0\n"),
    );
    // AC3: exit 0, valid SIG_CREATED line, empty stdout.
    cs_write_exec_script(
        &bin_dir,
        "fake-gpg-empty",
        "#!/bin/sh\ncat >/dev/null\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\nexit 0\n",
    );
    // AC4: exit 0, valid SIG_CREATED line, garbage stdout.
    cs_write_exec_script(
        &bin_dir,
        "fake-gpg-garbage",
        "#!/bin/sh\ncat >/dev/null\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\nprintf 'not a pgp signature\\n'\nexit 0\n",
    );
    // AC5: exit 0, valid sig, inline SIG_CREATED (not at line start).
    cs_write_exec_script(
        &bin_dir,
        "fake-gpg-inline",
        &format!(
            "#!/bin/sh\n\
             cat >/dev/null\n\
             printf 'note: [GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\n\
             printf '%s' '{valid_sig}'\n\
             exit 0\n"
        ),
    );

    let custom_path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin_dir.display());
    let env_vars = [("PATH", custom_path.as_str()), ("LIBRA_ERROR_JSON", "1")];
    let head_before = cs_head_oid(root);

    // AC1: fake-gpg-fail -> stderr contains fixed stderr text + SNAP-EQ.
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.program", "fake-gpg-fail"], root),
        "set fake-gpg-fail",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac1 = cs_capture_snap_if_sqlite(root).await;
    let ac1 =
        run_libra_command_with_env(&["commit", "--no-verify", "-S", "-m", "c"], root, &env_vars);
    assert!(!ac1.status.success(), "AC1 must fail");
    let (stderr_ac1, report_ac1) = parse_cli_error_stderr(&ac1.stderr);
    assert!(
        stderr_ac1.contains(fixed_err),
        "AC1: stderr must contain fake-gpg-fail diagnostic '{fixed_err}', got:\n{stderr_ac1}"
    );
    assert_eq!(report_ac1.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac1.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC2–AC5: each fails closed with LBR-AUTH-001 + SNAP-EQ.
    for (label, prog, msg) in [
        ("AC2", "fake-gpg-nostatus", "e"),
        ("AC3", "fake-gpg-empty", "f"),
        ("AC4", "fake-gpg-garbage", "g"),
        ("AC5", "fake-gpg-inline", "h"),
    ] {
        assert_cli_success(
            &run_libra_command(&["config", "set", "gpg.program", prog], root),
            &format!("set {prog}"),
        );
        #[cfg(feature = "storage-sqlite")]
        let snap_before = cs_capture_snap_if_sqlite(root).await;
        let out = run_libra_command_with_env(
            &["commit", "--no-verify", "-S", "-m", msg],
            root,
            &env_vars,
        );
        assert!(!out.status.success(), "{label} ({prog}) must fail");
        let (stderr_text, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-AUTH-001",
            "{label} ({prog}) expected LBR-AUTH-001, got:\n{stderr_text}"
        );
        assert_eq!(cs_head_oid(root), head_before);
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_before.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }
}

#[cfg(unix)]
struct TestSshAgentGuard {
    child: std::process::Child,
}

#[cfg(unix)]
impl Drop for TestSshAgentGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn cs_start_isolated_ssh_agent(sock_path: &std::path::Path) -> TestSshAgentGuard {
    let child = std::process::Command::new("ssh-agent")
        .args(["-D", "-a", sock_path.to_string_lossy().as_ref()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn isolated ssh-agent");
    let guard = TestSshAgentGuard { child };
    for _ in 0..100 {
        if sock_path.exists() {
            return guard;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!(
        "isolated ssh-agent did not create socket at {}",
        sock_path.display()
    );
}

#[cfg(unix)]
fn cs_ssh_keygen_ed25519(dir: &std::path::Path, name: &str) -> (std::path::PathBuf, String) {
    let priv_path = dir.join(name);
    let out = std::process::Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-f",
            priv_path.to_string_lossy().as_ref(),
        ])
        .output()
        .expect("spawn ssh-keygen");
    assert!(
        out.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_text = fs::read_to_string(dir.join(format!("{name}.pub")))
        .expect("read pubkey")
        .trim()
        .to_string();
    (priv_path, pub_text)
}

#[cfg(unix)]
fn cs_git_verify_commit_ssh(raw_commit: &[u8], allowed_pub: &str) -> std::process::Output {
    let td = tempdir().expect("temp git verify dir");
    let git_repo = td.path().join("repo");
    fs::create_dir_all(&git_repo).expect("mkdir git verify repo");
    let git_home = td.path().join("home");
    fs::create_dir_all(&git_home).expect("mkdir git verify home");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&git_repo)
        .env("HOME", &git_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");

    let mut hash_child = std::process::Command::new("git")
        .args(["hash-object", "-w", "-t", "commit", "--stdin"])
        .current_dir(&git_repo)
        .env("HOME", &git_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git hash-object");
    if let Some(mut stdin) = hash_child.stdin.take() {
        use std::io::Write;
        stdin.write_all(raw_commit).expect("write raw commit");
    }
    let hash_out = hash_child.wait_with_output().expect("wait git hash-object");
    assert!(
        hash_out.status.success(),
        "git hash-object failed: {}",
        String::from_utf8_lossy(&hash_out.stderr)
    );
    let oid = String::from_utf8(hash_out.stdout)
        .expect("utf8 oid")
        .trim()
        .to_string();

    let allowed = td.path().join("allowed_signers");
    fs::write(&allowed, format!("signer@example.com {allowed_pub}\n")).expect("write allowed");
    let allowed_cfg = format!("gpg.ssh.allowedSignersFile={}", allowed.display());
    std::process::Command::new("git")
        .args(["-c", &allowed_cfg, "verify-commit", &oid])
        .current_dir(&git_repo)
        .env("HOME", &git_home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("run git verify-commit")
}

/// CS-03b AC1–AC8 (#787): `gpg.format=ssh` signs via `-S"key::<K1>"` (agent),
/// `-S"ssh-ed25519 <K2>"` (agent), and `user.signingkey=<K3 priv>` (no agent),
/// verifies with real `git verify-commit`, honors `gpg.ssh.program`, rejects
/// non-zero exit even when `.sig` exists (`LBR-AUTH-001` + SNAP-EQ), and cleans
/// up `TMPDIR` on both success and failure.
#[cfg(unix)]
#[tokio::test]
async fn commit_ssh_signing_generation() {
    cs_require_host_tool("git");
    cs_require_host_tool("ssh-keygen");
    cs_require_host_tool("ssh-agent");
    cs_require_host_tool("ssh-add");

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "ssh"], root),
        "set gpg.format=ssh",
    );

    let ext = tempdir().expect("external ssh fixture dir");
    let keys_dir = ext.path().join("keys");
    let tmp_dir = ext.path().join("tmpdir");
    let scripts_dir = ext.path().join("scripts");
    fs::create_dir_all(&keys_dir).expect("mkdir keys");
    fs::create_dir_all(&tmp_dir).expect("mkdir tmpdir");
    fs::create_dir_all(&scripts_dir).expect("mkdir scripts");

    let (k1_priv, k1_pub) = cs_ssh_keygen_ed25519(&keys_dir, "k1");
    let (k2_priv, k2_pub) = cs_ssh_keygen_ed25519(&keys_dir, "k2");
    let (k3_priv, k3_pub) = cs_ssh_keygen_ed25519(&keys_dir, "k3");

    let agent_sock = ext.path().join("agent.sock");
    let _agent_guard = cs_start_isolated_ssh_agent(&agent_sock);
    for key in [&k1_priv, &k2_priv] {
        let add = std::process::Command::new("ssh-add")
            .arg(key)
            .env("SSH_AUTH_SOCK", &agent_sock)
            .output()
            .expect("spawn ssh-add");
        assert!(
            add.status.success(),
            "ssh-add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
    }

    let sock_str = agent_sock.to_string_lossy().into_owned();
    let tmp_str = tmp_dir.to_string_lossy().into_owned();

    // AC1 & AC6: `-S"key::<K1 pub>"` via ssh-agent -> git verify-commit with K1 exits 0; TMPDIR empty.
    fs::write(root.join("f.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage a");
    let flag_k1 = format!("-Skey::{k1_pub}");
    let ac1 = run_libra_command_with_env(
        &["commit", "--no-verify", &flag_k1, "-m", "a"],
        root,
        &[("SSH_AUTH_SOCK", &sock_str), ("TMPDIR", &tmp_str)],
    );
    assert_cli_success(&ac1, "AC1 commit -Skey::<K1>");
    let raw_a = cs_head_raw_commit_bytes(root);
    let verify_a = cs_git_verify_commit_ssh(&raw_a, &k1_pub);
    assert!(
        verify_a.status.success(),
        "AC1: git verify-commit with K1 must succeed: {}",
        String::from_utf8_lossy(&verify_a.stderr)
    );
    assert_eq!(
        fs::read_dir(&tmp_dir)
            .expect("read TMPDIR after AC1")
            .count(),
        0,
        "AC6: TMPDIR must be empty after AC1"
    );

    // AC2 & AC5: `-S"<K2 pub>"` via ssh-agent -> verifies with K2, fails with K1.
    fs::write(root.join("f.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage b");
    let flag_k2 = format!("-S{k2_pub}");
    let ac2 = run_libra_command_with_env(
        &["commit", "--no-verify", &flag_k2, "-m", "b"],
        root,
        &[("SSH_AUTH_SOCK", &sock_str), ("TMPDIR", &tmp_str)],
    );
    assert_cli_success(&ac2, "AC2 commit -S<K2>");
    let raw_b = cs_head_raw_commit_bytes(root);
    let verify_b_k2 = cs_git_verify_commit_ssh(&raw_b, &k2_pub);
    assert!(
        verify_b_k2.status.success(),
        "AC2: git verify-commit with K2 must succeed: {}",
        String::from_utf8_lossy(&verify_b_k2.stderr)
    );
    let verify_b_k1 = cs_git_verify_commit_ssh(&raw_b, &k1_pub);
    assert!(
        !verify_b_k1.status.success(),
        "AC5: control — K2-signed commit must fail verification against K1-only allowed signers"
    );

    // AC3: no keyid, `user.signingkey=<K3 priv>`, no SSH_AUTH_SOCK -> verifies with K3.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "user.signingkey",
                k3_priv.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set user.signingkey=K3",
    );
    fs::write(root.join("f.txt"), "c\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage c");
    let ac3 = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "c"],
        root,
        &[("TMPDIR", &tmp_str)],
    );
    assert_cli_success(&ac3, "AC3 commit -S with K3 private key file");
    let raw_c = cs_head_raw_commit_bytes(root);
    let verify_c = cs_git_verify_commit_ssh(&raw_c, &k3_pub);
    assert!(
        verify_c.status.success(),
        "AC3: git verify-commit with K3 must succeed: {}",
        String::from_utf8_lossy(&verify_c.stderr)
    );

    // AC4: `gpg.ssh.program` wrapper records `-Y sign -n git`.
    let argv_log = ext.path().join("ssh-program-argv.txt");
    let wrapper = cs_write_exec_script(
        &scripts_dir,
        "ssh-wrapper",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nexec ssh-keygen \"$@\"\n",
            argv_log.display()
        ),
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.program",
                wrapper.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set gpg.ssh.program wrapper",
    );
    fs::write(root.join("f.txt"), "w\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage w");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-S", "-m", "w"],
            root,
            &[("TMPDIR", &tmp_str)],
        ),
        "AC4 commit via gpg.ssh.program wrapper",
    );
    let recorded_argv = fs::read_to_string(&argv_log).expect("read ssh-wrapper argv");
    assert!(
        recorded_argv.contains("-Y sign -n git"),
        "AC4: wrapper argv must contain '-Y sign -n git', got: {recorded_argv}"
    );

    // AC7 & AC8: failing script writes valid `.sig` via real ssh-keygen then exits 1 -> LBR-AUTH-001 + SNAP-EQ + TMPDIR empty.
    let failing_wrapper = cs_write_exec_script(
        &scripts_dir,
        "ssh-failing-wrapper",
        "#!/bin/sh\nssh-keygen \"$@\"\nexit 1\n",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.program",
                failing_wrapper.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set failing gpg.ssh.program",
    );
    fs::write(root.join("f.txt"), "d\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage d");
    let head_before = cs_head_oid(root);
    #[cfg(feature = "storage-sqlite")]
    let snap_ac7 = cs_capture_snap_if_sqlite(root).await;
    let ac7 = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "d"],
        root,
        &[("TMPDIR", &tmp_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac7.status.success(), "AC7 must fail on non-zero exit");
    let (stderr_ac7, report_ac7) = parse_cli_error_stderr(&ac7.stderr);
    assert_eq!(
        report_ac7.error_code, "LBR-AUTH-001",
        "AC7 expected LBR-AUTH-001, got:\n{stderr_ac7}"
    );
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac7.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;
    assert_eq!(
        fs::read_dir(&tmp_dir)
            .expect("read TMPDIR after AC7")
            .count(),
        0,
        "AC8: TMPDIR must be empty after AC7 failure"
    );
}

/// CS-03e AC1–AC3 (#787): `gpg.format=ssh` fails closed (with V-6 SNAP-EQ)
/// when neither `-S<key>` nor `user.signingkey` is set (stderr names
/// `user.signingkey`), or when a literal public key is passed without
/// `SSH_AUTH_SOCK` (stderr names `ssh-agent`), while a private key file path
/// in `user.signingkey` succeeds in the same agent-less environment.
#[cfg(unix)]
#[tokio::test]
async fn commit_ssh_signing_fail_closed() {
    cs_require_host_tool("ssh-keygen");

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "ssh"], root),
        "set gpg.format=ssh",
    );

    let keys_dir = tempdir().expect("keys tempdir");
    let (priv_key, pub_key) = cs_ssh_keygen_ed25519(keys_dir.path(), "id_ed25519");

    fs::write(root.join("f.txt"), "next\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage next");
    let head_before = cs_head_oid(root);

    // AC1: no keyid and no user.signingkey -> stderr contains `user.signingkey` + LBR-AUTH-001 + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac1 = cs_capture_snap_if_sqlite(root).await;
    let ac1 = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "a"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac1.status.success(), "AC1 must fail without signing key");
    let (stderr_ac1, report_ac1) = parse_cli_error_stderr(&ac1.stderr);
    assert!(
        stderr_ac1.contains("user.signingkey"),
        "AC1 stderr must mention user.signingkey:\n{stderr_ac1}"
    );
    assert_eq!(report_ac1.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac1.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC2: `-S"key::<pub>"` with SSH_AUTH_SOCK unset -> stderr contains `ssh-agent` + LBR-AUTH-001 + SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac2 = cs_capture_snap_if_sqlite(root).await;
    let literal_flag = format!("-Skey::{pub_key}");
    let ac2 = run_libra_command_with_env(
        &["commit", "--no-verify", &literal_flag, "-m", "b"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac2.status.success(), "AC2 must fail without ssh-agent");
    let (stderr_ac2, report_ac2) = parse_cli_error_stderr(&ac2.stderr);
    assert!(
        stderr_ac2.contains("ssh-agent"),
        "AC2 stderr must mention ssh-agent:\n{stderr_ac2}"
    );
    assert_eq!(report_ac2.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac2.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC3: control — private key path in `user.signingkey` succeeds without SSH_AUTH_SOCK.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "user.signingkey",
                priv_key.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set user.signingkey to private key file",
    );
    let ac3 = run_libra_command(&["commit", "--no-verify", "-S", "-m", "c"], root);
    assert_cli_success(&ac3, "AC3 private key signing without SSH_AUTH_SOCK");
    let raw_c = String::from_utf8_lossy(&cs_head_raw_commit_bytes(root)).into_owned();
    assert!(
        raw_c.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "AC3 expected SSH gpgsig header:\n{raw_c}"
    );
}

/// External `gpg.program` and `gpg.ssh.program` helpers must honor the shared
/// subprocess deadline, terminate their entire process group (including
/// pipe-holding descendants), and fail closed with `LBR-AUTH-001` + SNAP-EQ.
#[cfg(unix)]
#[tokio::test]
async fn commit_gpg_program_timeout_fails_closed() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "commit base",
    );
    fs::write(root.join("f.txt"), "next\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage next");

    let ext_dir = tempdir().expect("create timeout scripts tempdir");
    let bin_dir = ext_dir.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");

    let stalled_gpg = cs_write_exec_script(&bin_dir, "stalled-gpg", "#!/bin/sh\nsleep 30\n");
    let grandchild_gpg = cs_write_exec_script(
        &bin_dir,
        "grandchild-gpg",
        "#!/bin/sh\n\
         sleep 30 &\n\
         gpid=$!\n\
         printf '%s\\n' \"$gpid\" > \"$LIBRA_TEST_GPID_FILE.tmp\"\n\
         mv \"$LIBRA_TEST_GPID_FILE.tmp\" \"$LIBRA_TEST_GPID_FILE\"\n\
         exit 0\n",
    );
    let stalled_ssh = cs_write_exec_script(&bin_dir, "stalled-ssh", "#!/bin/sh\nsleep 30\n");

    let head_before = cs_head_oid(root);

    // 1. Stalled `gpg.program` (`sleep 30`) fails promptly with `timed out` / `LBR-AUTH-001`.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.program",
                stalled_gpg.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set stalled gpg.program",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_stalled = cs_capture_snap_if_sqlite(root).await;
    let start_stalled = std::time::Instant::now();
    let out_stalled = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "stalled"],
        root,
        &[
            ("LIBRA_ERROR_JSON", "1"),
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_SIGNING_TIMEOUT_MS", "200"),
        ],
    );
    let elapsed_stalled = start_stalled.elapsed();
    assert!(
        elapsed_stalled < std::time::Duration::from_secs(3),
        "stalled gpg.program took too long: {elapsed_stalled:?}"
    );
    assert!(
        !out_stalled.status.success(),
        "stalled gpg.program must fail"
    );
    let (stderr_stalled, report_stalled) = parse_cli_error_stderr(&out_stalled.stderr);
    assert!(
        stderr_stalled.contains("timed out"),
        "expected 'timed out' in stderr, got:\n{stderr_stalled}"
    );
    assert_eq!(report_stalled.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_stalled.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // 2. Helper that spawns a pipe-holding grandchild and exits 0 times out and
    // terminates the entire process group (verifying `kill(gpid, 0) == ESRCH`).
    let gpid_file = ext_dir.path().join("grandchild.pid");
    let gpid_file_str = gpid_file.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.program",
                grandchild_gpg.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set grandchild gpg.program",
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_grandchild = cs_capture_snap_if_sqlite(root).await;
    let start_grandchild = std::time::Instant::now();
    let out_grandchild = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "grandchild"],
        root,
        &[
            ("LIBRA_ERROR_JSON", "1"),
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_SIGNING_TIMEOUT_MS", "250"),
            ("LIBRA_TEST_GPID_FILE", gpid_file_str.as_str()),
        ],
    );
    let elapsed_grandchild = start_grandchild.elapsed();
    assert!(
        elapsed_grandchild < std::time::Duration::from_secs(3),
        "grandchild gpg.program took too long: {elapsed_grandchild:?}"
    );
    assert!(
        !out_grandchild.status.success(),
        "grandchild gpg.program must fail"
    );
    let (stderr_grandchild, report_grandchild) = parse_cli_error_stderr(&out_grandchild.stderr);
    assert!(
        stderr_grandchild.contains("timed out"),
        "expected 'timed out' in stderr, got:\n{stderr_grandchild}"
    );
    assert_eq!(report_grandchild.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_grandchild.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    let gpid: libc::pid_t = fs::read_to_string(&gpid_file)
        .expect("grandchild helper must record grandchild PID")
        .trim()
        .parse()
        .expect("grandchild PID must parse as pid_t");
    assert!(gpid > 1, "expected valid grandchild pid, got {gpid}");
    let mut reaped = false;
    for _ in 0..100 {
        // SAFETY: signal 0 only probes whether `gpid` exists and never alters it.
        if unsafe { libc::kill(gpid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            reaped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        reaped,
        "grandchild process {gpid} survived commit signing timeout"
    );

    // 3. Stalled `gpg.ssh.program` (`gpg.format=ssh`) fails promptly with `timed out` / `LBR-AUTH-001`.
    let dummy_key = ext_dir.path().join("id_ed25519");
    fs::write(
        &dummy_key,
        "-----BEGIN OPENSSH PRIVATE KEY-----\ndummy\n-----END OPENSSH PRIVATE KEY-----\n",
    )
    .expect("write dummy ssh private key");
    assert_cli_success(
        &run_libra_command(&["config", "set", "gpg.format", "ssh"], root),
        "set gpg.format=ssh",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "user.signingkey",
                dummy_key.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set dummy user.signingkey",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.ssh.program",
                stalled_ssh.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "set stalled gpg.ssh.program",
    );
    let start_ssh = std::time::Instant::now();
    let out_ssh = run_libra_command_with_env(
        &["commit", "--no-verify", "-S", "-m", "stalled-ssh"],
        root,
        &[
            ("LIBRA_ERROR_JSON", "1"),
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_SIGNING_TIMEOUT_MS", "200"),
        ],
    );
    let elapsed_ssh = start_ssh.elapsed();
    assert!(
        elapsed_ssh < std::time::Duration::from_secs(3),
        "stalled gpg.ssh.program took too long: {elapsed_ssh:?}"
    );
    assert!(
        !out_ssh.status.success(),
        "stalled gpg.ssh.program must fail"
    );
    let (stderr_ssh, report_ssh) = parse_cli_error_stderr(&out_ssh.stderr);
    assert!(
        stderr_ssh.contains("timed out"),
        "expected 'timed out' in stderr, got:\n{stderr_ssh}"
    );
    assert_eq!(report_ssh.error_code, "LBR-AUTH-001");
    assert_eq!(cs_head_oid(root), head_before);
}

#[tokio::test]
async fn commit_patch_hunk_selection() {
    use git_internal::internal::index::Index;

    const A_BASE: &str =
        "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nline12\n";
    const A_TWO_HUNKS: &str =
        "HUNK1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nHUNK2\n";
    const A_FIRST_HUNK_ONLY: &str =
        "HUNK1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\nline11\nline12\n";

    fn setup_patch_repo(stage_b: bool) -> tempfile::TempDir {
        let repo = cs_init_unsigned_repo();
        let root = repo.path();
        fs::write(root.join("a"), A_BASE).unwrap();
        fs::write(root.join("b"), "B0\n").unwrap();
        fs::write(root.join("c"), "C0\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "a", "b", "c"], root), "add abc");
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
            "base commit",
        );
        fs::write(root.join("a"), A_TWO_HUNKS).unwrap();
        if stage_b {
            fs::write(root.join("b"), "B_STAGED\n").unwrap();
            assert_cli_success(&run_libra_command(&["add", "b"], root), "stage b");
        } else {
            // Sync operation-log v2 with the fixture worktree without altering the index.
            assert_cli_success(&run_libra_command(&["add", "c"], root), "sync worktree op");
        }
        repo
    }

    // AC1–AC3: piped `y\nn\n` commits hunk 1 of `a` + already-staged `b`, preserving `b`/`c` & worktree.
    let repo1 = setup_patch_repo(true);
    let root1 = repo1.path();
    let idx_before = Index::load(root1.join(".libra/index")).expect("index before");
    let b_before = format!("{}", idx_before.get("b", 0).expect("b before"));
    let c_before = format!("{}", idx_before.get("c", 0).expect("c before"));
    #[cfg(feature = "storage-sqlite")]
    let snap_before = cs_capture_snap_if_sqlite(root1).await;

    let ac1 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-p", "-m", "patch commit"],
        root1,
        "y\nn\n",
    );
    assert_cli_success(&ac1, "AC1 commit -p -m 'patch commit'");

    let head_a = run_libra_command(&["cat-file", "-p", "HEAD:a"], root1);
    assert_cli_success(&head_a, "cat-file HEAD:a");
    assert_eq!(
        String::from_utf8_lossy(&head_a.stdout),
        A_FIRST_HUNK_ONLY,
        "AC1: HEAD:a must contain only the first hunk"
    );

    let head_b = run_libra_command(&["cat-file", "-p", "HEAD:b"], root1);
    assert_cli_success(&head_b, "cat-file HEAD:b");
    assert_eq!(
        String::from_utf8_lossy(&head_b.stdout),
        "B_STAGED\n",
        "AC2: HEAD:b must equal its already-staged content"
    );
    assert_eq!(
        fs::read_to_string(root1.join("a")).unwrap(),
        A_TWO_HUNKS,
        "AC3: worktree `a` must still contain both hunks"
    );

    let head_a_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a"], root1).stdout)
            .trim()
            .to_string();
    let idx_after = Index::load(root1.join(".libra/index")).expect("index after");
    assert_eq!(
        idx_after.get("a", 0).expect("a after").hash.to_string(),
        head_a_oid
    );
    assert_eq!(
        format!("{}", idx_after.get("b", 0).expect("b after")),
        b_before
    );
    assert_eq!(
        format!("{}", idx_after.get("c", 0).expect("c after")),
        c_before
    );

    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(root1)
            .await
            .expect("capture snap after AC1");
        assert_eq!(after.worktree, before.worktree, "AC3 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.notes, before.notes);
        assert_eq!(after.pack_files, before.pack_files);
        let before_idx = before.index.as_ref().expect("idx before");
        let after_idx = after.index.as_ref().expect("idx after");
        assert_eq!(after_idx.extensions, before_idx.extensions);
        let mut expected_entries = before_idx.entries.clone();
        for entry in &mut expected_entries {
            if entry.path == "a" {
                entry.oid = head_a_oid.clone();
            }
        }
        assert_eq!(
            after_idx.entries, expected_entries,
            "AC3 index delta must only update `a`'s OID"
        );
    }

    // AC4: `n\nn\n` with no other staged changes fails with LBR-REPO-003 + SNAP-EQ.
    let repo2 = setup_patch_repo(false);
    let root2 = repo2.path();
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = cs_capture_snap_if_sqlite(root2).await;
    let ac4 = run_libra_command_with_stdin_and_env(
        &["commit", "--no-verify", "-p", "-m", "none"],
        root2,
        "n\nn\n",
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac4.status.success(),
        "AC4 must fail when nothing is staged"
    );
    let (stderr_ac4, report_ac4) = parse_cli_error_stderr(&ac4.stderr);
    assert_eq!(
        report_ac4.error_code, "LBR-REPO-003",
        "AC4 expected LBR-REPO-003, stderr:\n{stderr_ac4}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root2,
        snap_ac4.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC5: failing `pre-commit` fails with LBR-REPO-003 and leaves live index & HEAD unchanged.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let outer3 = tempfile::tempdir().expect("create outer tempdir for AC5");
        let home3 = outer3.path().join("home");
        let config_home3 = home3.join(".config");
        let root3 = outer3.path().join("repo");
        fs::create_dir_all(&config_home3).unwrap();
        fs::create_dir_all(&root3).unwrap();
        let run3_stdin = |args: &[&str], stdin_bytes: &[u8], extra_env: &[(&str, &str)]| {
            use std::io::Write;
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
            cmd.args(args)
                .current_dir(&root3)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("XDG_CONFIG_HOME", &config_home3)
                .env("LIBRA_CONFIG_GLOBAL_DB", home3.join(".libra/config.db"))
                .env(
                    "LIBRA_CONFIG_SYSTEM_DB",
                    home3.join(".libra/system-config.db"),
                )
                .env("LANG", "C")
                .env("LC_ALL", "C")
                .env("LIBRA_TEST", "1");
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            // Restore the private HOME last so no dynamic `extra_env` key can
            // leak the ambient host HOME/USERPROFILE into the launched child.
            cmd.env("HOME", &home3).env("USERPROFILE", &home3);
            let mut child = cmd.spawn().expect("spawn libra in AC5");
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(stdin_bytes).unwrap();
            }
            child.wait_with_output().expect("wait libra in AC5")
        };
        assert_cli_success(
            &run3_stdin(&["init", "--vault", "false"], b"", &[]),
            "AC5 init",
        );
        assert_cli_success(
            &run3_stdin(&["config", "user.name", "Test User"], b"", &[]),
            "AC5 name",
        );
        assert_cli_success(
            &run3_stdin(&["config", "user.email", "test@example.com"], b"", &[]),
            "AC5 email",
        );
        fs::write(root3.join("a"), A_BASE).unwrap();
        fs::write(root3.join("b"), "B0\n").unwrap();
        fs::write(root3.join("c"), "C0\n").unwrap();
        assert_cli_success(&run3_stdin(&["add", "a", "b", "c"], b"", &[]), "AC5 add");
        assert_cli_success(
            &run3_stdin(&["commit", "--no-verify", "-m", "base"], b"", &[]),
            "AC5 base commit",
        );
        fs::write(root3.join("a"), A_TWO_HUNKS).unwrap();
        fs::write(root3.join("b"), "B_STAGED\n").unwrap();
        assert_cli_success(&run3_stdin(&["add", "b"], b"", &[]), "AC5 stage b");

        let hooks_dir = root3.join(".libra/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook = hooks_dir.join("pre-commit");
        fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

        let head_pre =
            String::from_utf8_lossy(&run3_stdin(&["rev-parse", "HEAD"], b"", &[]).stdout)
                .trim()
                .to_string();
        let index_bytes_pre = fs::read(root3.join(".libra/index")).unwrap();
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(&root3).await;

        let ac5 = run3_stdin(
            &["commit", "-p", "-m", "x"],
            b"y\nn\n",
            &[("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!ac5.status.success(), "AC5 must fail on pre-commit exit 1");
        let (stderr_ac5, report_ac5) = parse_cli_error_stderr(&ac5.stderr);
        assert_eq!(
            report_ac5.error_code, "LBR-REPO-003",
            "AC5 expected LBR-REPO-003, stderr:\n{stderr_ac5}"
        );
        assert_eq!(
            String::from_utf8_lossy(&run3_stdin(&["rev-parse", "HEAD"], b"", &[]).stdout).trim(),
            head_pre
        );
        assert_eq!(
            fs::read(root3.join(".libra/index")).unwrap(),
            index_bytes_pre,
            "AC5 live index must stay unchanged when pre-commit fails"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            &root3,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }

    // AC6, AC7, AC8: `-p` mutual exclusions with `-a`, `-i`, `-o` -> LBR-CLI-002 + SNAP-EQ.
    let repo4 = setup_patch_repo(true);
    let root4 = repo4.path();
    for (label, args) in [
        ("AC6 -p -a", vec!["commit", "-p", "-a", "-m", "x"]),
        (
            "AC7 -p -i",
            vec!["commit", "-p", "-i", "-m", "x", "--", "a"],
        ),
        (
            "AC8 -p -o",
            vec!["commit", "-p", "-o", "-m", "x", "--", "a"],
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(root4).await;
        let out = run_libra_command_with_env(&args, root4, &[("LIBRA_ERROR_JSON", "1")]);
        assert!(!out.status.success(), "{label} must fail");
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "{label} expected LBR-CLI-002, stderr:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root4,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }
}

#[tokio::test]
async fn commit_pathspec_from_file_mode_dispatch() {
    use git_internal::internal::index::Index;

    fn setup_t7526_repo() -> tempfile::TempDir {
        let repo = cs_init_unsigned_repo();
        let root = repo.path();
        for (name, content) in [
            ("fileA.t", "A0\n"),
            ("fileB.t", "B0\n"),
            ("fileC.t", "C0\n"),
            ("fileD.t", "D0\n"),
            ("fileE.t", "E0\n"),
        ] {
            fs::write(root.join(name), content).unwrap();
        }
        assert_cli_success(
            &run_libra_command(
                &["add", "fileA.t", "fileB.t", "fileC.t", "fileD.t", "fileE.t"],
                root,
            ),
            "add base files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
            "base commit",
        );
        fs::write(root.join("fileA.t"), "A1\n").unwrap();
        fs::write(root.join("fileB.t"), "B1\n").unwrap();
        fs::write(root.join("fileC.t"), "C1\n").unwrap();
        fs::write(root.join("fileD.t"), "D1\n").unwrap();
        fs::write(root.join("fileE.t"), "E_STAGED\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "fileE.t"], root), "stage fileE");
        repo
    }

    let list_dir = tempfile::tempdir().expect("create list dir");
    let list_path = list_dir.path().join("list");
    // `"file\101.t"` decodes to `fileA.t` via C-style unquoting (t7526:100-112).
    fs::write(&list_path, "\"file\\101.t\"\nfileB.t\n").unwrap();
    let empty_list_path = list_dir.path().join("empty_list");
    fs::write(&empty_list_path, "").unwrap();

    // Compute expected tree E on an independent copy.
    let ref_e = setup_t7526_repo();
    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "fileE.t"], ref_e.path()),
        "unstage fileE for E",
    );
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "fileB.t"], ref_e.path()),
        "add A B for E",
    );
    let tree_e = String::from_utf8_lossy(&run_libra_command(&["write-tree"], ref_e.path()).stdout)
        .trim()
        .to_string();

    // Compute expected tree E' and expected post-commit main index on an independent copy.
    let ref_ep = setup_t7526_repo();
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "fileB.t"], ref_ep.path()),
        "add A B for E'",
    );
    let tree_e_prime =
        String::from_utf8_lossy(&run_libra_command(&["write-tree"], ref_ep.path()).stdout)
            .trim()
            .to_string();
    let expected_idx_ep = Index::load(ref_ep.path().join(".libra/index")).expect("expected idx");
    #[cfg(feature = "storage-sqlite")]
    let expected_snap_idx = cs_capture_snap_if_sqlite(ref_ep.path())
        .await
        .and_then(|s| s.index);

    // Compute expected tree I (current index tree).
    let ref_i = setup_t7526_repo();
    let tree_i = String::from_utf8_lossy(&run_libra_command(&["write-tree"], ref_i.path()).stdout)
        .trim()
        .to_string();

    let assert_index_matches = |root: &std::path::Path, label: &str| {
        let actual = Index::load(root.join(".libra/index")).expect("actual idx");
        let actual_entries: Vec<(String, String, u32)> = actual
            .tracked_entries(0)
            .iter()
            .map(|e| (e.name.clone(), e.hash.to_string(), e.mode))
            .collect();
        let expected_entries: Vec<(String, String, u32)> = expected_idx_ep
            .tracked_entries(0)
            .iter()
            .map(|e| (e.name.clone(), e.hash.to_string(), e.mode))
            .collect();
        assert_eq!(
            actual_entries, expected_entries,
            "{label}: stage-0 index mismatch"
        );
    };

    let list_flag = format!("--pathspec-from-file={}", list_path.display());
    let empty_flag = format!("--pathspec-from-file={}", empty_list_path.display());

    // AC1 & AC6: default mode with `--pathspec-from-file=list`.
    let repo1 = setup_t7526_repo();
    let ac1 = run_libra_command(
        &["commit", "--no-verify", &list_flag, "-m", "x"],
        repo1.path(),
    );
    assert_cli_success(&ac1, "AC1 default --pathspec-from-file");
    let ac1_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo1.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac1_tree, tree_e, "AC1 tree must equal E");
    assert_index_matches(repo1.path(), "AC6");
    #[cfg(feature = "storage-sqlite")]
    if let Some(expected_idx) = expected_snap_idx.as_ref() {
        let actual_snap = super::snapshot::capture_snapshot(repo1.path())
            .await
            .expect("AC6 snap");
        assert_eq!(
            actual_snap.index.as_ref(),
            Some(expected_idx),
            "AC6 full SNAP index mismatch"
        );
    }

    // AC2 & AC7: `--only --pathspec-from-file=list`.
    let repo2 = setup_t7526_repo();
    let ac2 = run_libra_command(
        &["commit", "--no-verify", "--only", &list_flag, "-m", "x"],
        repo2.path(),
    );
    assert_cli_success(&ac2, "AC2 --only --pathspec-from-file");
    let ac2_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo2.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac2_tree, tree_e, "AC2 tree must equal E");
    assert_index_matches(repo2.path(), "AC7");
    #[cfg(feature = "storage-sqlite")]
    if let Some(expected_idx) = expected_snap_idx.as_ref() {
        let actual_snap = super::snapshot::capture_snapshot(repo2.path())
            .await
            .expect("AC7 snap");
        assert_eq!(
            actual_snap.index.as_ref(),
            Some(expected_idx),
            "AC7 full SNAP index mismatch"
        );
    }

    // AC3 & AC8: `--include --pathspec-from-file=list`.
    let repo3 = setup_t7526_repo();
    let ac3 = run_libra_command(
        &["commit", "--no-verify", "--include", &list_flag, "-m", "x"],
        repo3.path(),
    );
    assert_cli_success(&ac3, "AC3 --include --pathspec-from-file");
    let ac3_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo3.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac3_tree, tree_e_prime, "AC3 tree must equal E'");
    assert_index_matches(repo3.path(), "AC8");
    #[cfg(feature = "storage-sqlite")]
    if let Some(expected_idx) = expected_snap_idx.as_ref() {
        let actual_snap = super::snapshot::capture_snapshot(repo3.path())
            .await
            .expect("AC8 snap");
        assert_eq!(
            actual_snap.index.as_ref(),
            Some(expected_idx),
            "AC8 full SNAP index mismatch"
        );
    }

    // AC4: `--pathspec-from-file=empty_list` (no `-i`/`-o`) commits current index I.
    let repo4 = setup_t7526_repo();
    let ac4 = run_libra_command(
        &["commit", "--no-verify", &empty_flag, "-m", "x"],
        repo4.path(),
    );
    assert_cli_success(&ac4, "AC4 empty list normal commit");
    let ac4_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo4.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac4_tree, tree_i, "AC4 tree must equal I");

    // AC5: `--pathspec-from-file=- --pathspec-file-nul` with NUL stdin commits E.
    let repo5 = setup_t7526_repo();
    let ac5 = run_libra_command_with_stdin(
        &[
            "commit",
            "--no-verify",
            "--pathspec-from-file=-",
            "--pathspec-file-nul",
            "-m",
            "x",
        ],
        repo5.path(),
        "fileA.t\0fileB.t\0",
    );
    assert_cli_success(&ac5, "AC5 stdin NUL pathspec");
    let ac5_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo5.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac5_tree, tree_e, "AC5 tree must equal E");
}

#[tokio::test]
async fn commit_pathspec_from_file_validation() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    for (name, content) in [
        ("fileA.t", "A0\n"),
        ("fileB.t", "B0\n"),
        ("fileC.t", "C0\n"),
        ("fileD.t", "D0\n"),
        ("fileE.t", "E0\n"),
    ] {
        fs::write(root.join(name), content).unwrap();
    }
    assert_cli_success(
        &run_libra_command(
            &["add", "fileA.t", "fileB.t", "fileC.t", "fileD.t", "fileE.t"],
            root,
        ),
        "add base files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );
    fs::write(root.join("fileA.t"), "A1\n").unwrap();
    fs::write(root.join("fileB.t"), "B1\n").unwrap();
    fs::write(root.join("fileC.t"), "C1\n").unwrap();
    fs::write(root.join("fileD.t"), "D1\n").unwrap();
    fs::write(root.join("fileE.t"), "E_STAGED\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "fileE.t"], root), "stage fileE");

    let list_dir = tempfile::tempdir().expect("create list dir");
    let list_path = list_dir.path().join("list");
    let empty_path = list_dir.path().join("empty_list");
    let q_path = list_dir.path().join("q");
    let bad_path = list_dir.path().join("bad");
    fs::write(&list_path, "fileA.t\n").unwrap();
    fs::write(&empty_path, "").unwrap();
    fs::write(&q_path, "\"file\\101.t\"").unwrap();
    fs::write(&bad_path, "\"abc").unwrap();

    let list_flag = format!("--pathspec-from-file={}", list_path.display());
    let empty_flag = format!("--pathspec-from-file={}", empty_path.display());
    let q_flag = format!("--pathspec-from-file={}", q_path.display());
    let bad_flag = format!("--pathspec-from-file={}", bad_path.display());

    // AC1–AC6, AC8: exact stderr diagnostics + V-6 SNAP-EQ.
    for (label, args, expected_stderr) in [
        (
            "AC1 --pathspec-from-file --all",
            vec!["commit", &list_flag, "--all", "-m", "x"],
            "options '--pathspec-from-file' and '-a' cannot be used together",
        ),
        (
            "AC2 --pathspec-from-file with positional pathspec",
            vec!["commit", &list_flag, "-m", "x", "--", "fileA.t"],
            "'--pathspec-from-file' and pathspec arguments cannot be used together",
        ),
        (
            "AC3 --pathspec-file-nul without --pathspec-from-file",
            vec!["commit", "--pathspec-file-nul", "-m", "x"],
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        ),
        (
            "AC4 empty list with --include",
            vec!["commit", &empty_flag, "--include", "-m", "x"],
            "No paths with --include/--only does not make sense.",
        ),
        (
            "AC5 empty list with --only",
            vec!["commit", &empty_flag, "--only", "-m", "x"],
            "No paths with --include/--only does not make sense.",
        ),
        (
            "AC6 --pathspec-from-file --patch",
            vec!["commit", &list_flag, "--patch", "-m", "x"],
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together",
        ),
        (
            "AC8 badly quoted pathspec line",
            vec!["commit", &bad_flag, "-m", "x"],
            "line is badly quoted",
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(root).await;
        let out = run_libra_command(&args, root);
        assert!(!out.status.success(), "{label} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_stderr),
            "{label}: expected stderr containing {expected_stderr:?}, got:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }

    // AC7: NUL mode with quoted `"file\101.t"` fails with LBR-CLI-003 + V-6 SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac7 = cs_capture_snap_if_sqlite(root).await;
    let ac7 = run_libra_command_with_env(
        &["commit", &q_flag, "--pathspec-file-nul", "-m", "x"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac7.status.success(), "AC7 must fail");
    let (stderr_ac7, report_ac7) = parse_cli_error_stderr(&ac7.stderr);
    assert_eq!(
        report_ac7.error_code, "LBR-CLI-003",
        "AC7 expected LBR-CLI-003, stderr:\n{stderr_ac7}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac7.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;
}

#[tokio::test]
async fn commit_interactive_cli_guards() {
    use clap::Parser;
    use libra::command::commit::CommitArgs;

    // AC2: `CommitArgs::try_parse_from(["commit", "--interactive"])` -> `interactive == true`.
    let parsed = CommitArgs::try_parse_from(["commit", "--interactive"])
        .expect("AC2: --interactive must parse");
    assert!(parsed.interactive, "AC2: interactive must be true");
    assert!(!parsed.include, "AC2: --interactive must not set include");

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("a"), "A0\n").unwrap();
    fs::write(root.join("b"), "B0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a", "b"], root), "add ab");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );
    fs::write(root.join("a"), "A_WORKTREE\n").unwrap();

    // AC1: `libra commit --interactive -m x` output does not contain `interactive commit is not supported`.
    let ac1 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "--interactive", "-m", "x"],
        root,
        "7\n",
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&ac1.stdout),
        String::from_utf8_lossy(&ac1.stderr)
    );
    assert!(
        !combined.contains("interactive commit is not supported"),
        "AC1: --interactive must no longer be declined, got:\n{combined}"
    );

    // AC4: `--pathspec-from-file=list --interactive` fails with Git exact diagnostic + V-6 SNAP-EQ.
    let list_dir = tempfile::tempdir().expect("list dir");
    let list_path = list_dir.path().join("list");
    fs::write(&list_path, "a\n").unwrap();
    let list_flag = format!("--pathspec-from-file={}", list_path.display());
    #[cfg(feature = "storage-sqlite")]
    let snap_ac4 = cs_capture_snap_if_sqlite(root).await;
    let ac4 = run_libra_command(&["commit", &list_flag, "--interactive", "-m", "x"], root);
    assert!(!ac4.status.success(), "AC4 must fail");
    let stderr_ac4 = String::from_utf8_lossy(&ac4.stderr);
    assert!(
        stderr_ac4.contains(
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        ),
        "AC4 unexpected stderr:\n{stderr_ac4}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac4.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC5: `libra commit --json --interactive -m x` fails with LBR-CLI-002 + V-6 SNAP-EQ.
    #[cfg(feature = "storage-sqlite")]
    let snap_ac5 = cs_capture_snap_if_sqlite(root).await;
    let ac5 = run_libra_command_with_env(
        &["commit", "--json", "--interactive", "-m", "x"],
        root,
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac5.status.success(), "AC5 must fail");
    let (stderr_ac5, report_ac5) = parse_cli_error_stderr(&ac5.stderr);
    assert_eq!(
        report_ac5.error_code, "LBR-CLI-002",
        "AC5 expected LBR-CLI-002, stderr:\n{stderr_ac5}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root,
        snap_ac5.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC3: `libra commit -i -m x -- a` still commits `a`'s worktree content (`-i` remains `--include`).
    let ac3 = run_libra_command(&["commit", "--no-verify", "-i", "-m", "x", "--", "a"], root);
    assert_cli_success(&ac3, "AC3 commit -i -m x -- a");
    let head_a = run_libra_command(&["cat-file", "-p", "HEAD:a"], root);
    assert_cli_success(&head_a, "cat-file HEAD:a");
    assert_eq!(
        String::from_utf8_lossy(&head_a.stdout),
        "A_WORKTREE\n",
        "AC3: -i must remain --include"
    );
}

#[tokio::test]
async fn commit_interactive_mode_exclusivity() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("file"), "F1\n").unwrap();
    fs::write(root.join("keep"), "K1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file", "keep"], root),
        "add file keep",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );
    fs::write(root.join("file"), "F2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "keep"], root),
        "sync worktree op",
    );

    for (label, args) in [
        (
            "AC1 --interactive -a",
            vec!["commit", "--interactive", "-a", "-m", "x"],
        ),
        (
            "AC2 --interactive --include",
            vec![
                "commit",
                "--interactive",
                "--include",
                "-m",
                "x",
                "--",
                "file",
            ],
        ),
        (
            "AC3 --interactive --only",
            vec!["commit", "--interactive", "--only", "-m", "x", "--", "file"],
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(root).await;
        let out = run_libra_command_with_env(&args, root, &[("LIBRA_ERROR_JSON", "1")]);
        assert!(!out.status.success(), "{label} must fail");
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "{label} expected LBR-CLI-002, stderr:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }
}

#[tokio::test]
async fn commit_interactive_piped_staging() {
    const OTHER_BASE: &str = "o1\no2\no3\no4\no5\no6\no7\no8\no9\no10\no11\no12\n";
    const OTHER_TWO_HUNKS: &str =
        "OTHER_HUNK1\no2\no3\no4\no5\no6\no7\no8\no9\no10\no11\nOTHER_HUNK2\n";
    const OTHER_FIRST_HUNK_ONLY: &str =
        "OTHER_HUNK1\no2\no3\no4\no5\no6\no7\no8\no9\no10\no11\no12\n";

    fn setup_interactive_repo() -> tempfile::TempDir {
        let repo = cs_init_unsigned_repo();
        let root = repo.path();
        fs::write(root.join("file"), "F1\n").unwrap();
        fs::write(root.join("other"), OTHER_BASE).unwrap();
        fs::write(root.join("s"), "S0\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "file", "other", "s"], root),
            "add tracked",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
            "base commit",
        );
        fs::write(root.join("file"), "F2\n").unwrap();
        fs::write(root.join("other"), OTHER_TWO_HUNKS).unwrap();
        fs::write(root.join("new"), "N1\n").unwrap();
        fs::write(root.join("s"), "S1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "s"], root), "stage s");
        repo
    }

    // Compute expected tree E_file on an independent copy (`libra add file` + `write-tree`).
    let ref_repo = setup_interactive_repo();
    assert_cli_success(
        &run_libra_command(&["add", "file"], ref_repo.path()),
        "add file for E_file",
    );
    let tree_e_file =
        String::from_utf8_lossy(&run_libra_command(&["write-tree"], ref_repo.path()).stdout)
            .trim()
            .to_string();

    // AC1: `2\n*\n\n7\n` with pathspec `file` commits E_file (`other` excluded, pre-staged `s` kept).
    let repo1 = setup_interactive_repo();
    let ac1 = run_libra_command_with_stdin(
        &[
            "commit",
            "--no-verify",
            "-m",
            "foo",
            "--interactive",
            "file",
        ],
        repo1.path(),
        "2\n*\n\n7\n",
    );
    assert_cli_success(&ac1, "AC1 interactive update pathspec");
    let ac1_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], repo1.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(ac1_tree, tree_e_file, "AC1 tree must equal E_file");

    // AC2: `5\n\n7\n` with pathspec `file` -> patch candidate list ONLY lists `file`.
    let repo2 = setup_interactive_repo();
    let ac2 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-m", "p", "--interactive", "file"],
        repo2.path(),
        "5\n\n7\n",
    );
    assert_cli_success(&ac2, "AC2 interactive patch candidate list");
    let ac2_stdout = String::from_utf8_lossy(&ac2.stdout);
    let patch_section = ac2_stdout
        .split("Patch update>>")
        .next()
        .expect("Patch update prompt must appear")
        .rsplit("staged     unstaged path")
        .next()
        .expect("patch candidate list header must appear");
    assert!(
        patch_section.contains("[f]ile"),
        "AC2 patch candidate list must contain `[f]ile`:\n{patch_section}"
    );
    assert!(
        !patch_section.contains("other") && !patch_section.contains("[o]ther"),
        "AC2 patch candidate list must NOT list `other`:\n{patch_section}"
    );

    // AC3: `add untracked` (`4`) selects `new` then quit -> commit tree `new` blob == `N1\n`.
    let repo3 = setup_interactive_repo();
    let ac3 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-m", "u", "--interactive"],
        repo3.path(),
        "4\n1\n\n7\n",
    );
    assert_cli_success(&ac3, "AC3 interactive add untracked");
    let head_new = run_libra_command(&["cat-file", "-p", "HEAD:new"], repo3.path());
    assert_cli_success(&head_new, "cat-file HEAD:new");
    assert_eq!(
        String::from_utf8_lossy(&head_new.stdout),
        "N1\n",
        "AC3 HEAD:new mismatch"
    );

    // AC4: `patch` (`5`) selects `other` (item 2), picks first hunk (`y\nn\n`), quits.
    let repo4 = setup_interactive_repo();
    let ac4 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-m", "ph", "--interactive"],
        repo4.path(),
        "5\n2\n\ny\nn\n7\n",
    );
    assert_cli_success(&ac4, "AC4 interactive patch other hunk 1");
    let head_other = run_libra_command(&["cat-file", "-p", "HEAD:other"], repo4.path());
    assert_cli_success(&head_other, "cat-file HEAD:other");
    assert_eq!(
        String::from_utf8_lossy(&head_other.stdout),
        OTHER_FIRST_HUNK_ONLY,
        "AC4 HEAD:other must contain only first hunk"
    );

    // AC5 & AC6: `2\n1\n\n1\n6\n1\n7\n` -> status renders exact Git line AND diff renders `+F2`.
    let repo5 = setup_interactive_repo();
    let ac5 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-m", "s", "--interactive"],
        repo5.path(),
        "2\n1\n\n1\n6\n1\n7\n",
    );
    assert_cli_success(&ac5, "AC5/AC6 status and diff");
    let ac5_stdout = String::from_utf8_lossy(&ac5.stdout);
    assert!(
        ac5_stdout
            .lines()
            .any(|line| line == "  1:        +1/-1      nothing file"),
        "AC5 expected exact status line `  1:        +1/-1      nothing file`, got:\n{ac5_stdout}"
    );
    assert!(
        ac5_stdout.lines().any(|line| line == "+F2"),
        "AC6 expected exact staged diff line `+F2`, got:\n{ac5_stdout}"
    );

    // AC7 & AC8: `2\n*\n\n3\n2\n\n7\n` (update all -> revert `other` -> quit) -> E_file + SNAP-Δ.
    let repo7 = setup_interactive_repo();
    let root7 = repo7.path();
    #[cfg(feature = "storage-sqlite")]
    let snap_before7 = cs_capture_snap_if_sqlite(root7).await;

    let ac7 = run_libra_command_with_stdin(
        &["commit", "--no-verify", "-m", "v", "--interactive"],
        root7,
        "2\n*\n\n3\n2\n\n7\n",
    );
    assert_cli_success(&ac7, "AC7 update all then revert other");
    let ac7_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root7).stdout)
            .trim()
            .to_string();
    assert_eq!(ac7_tree, tree_e_file, "AC7 tree must equal E_file");

    #[cfg(feature = "storage-sqlite")]
    let head_file_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:file"], root7).stdout)
            .trim()
            .to_string();
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before7 {
        let after = super::snapshot::capture_snapshot(root7)
            .await
            .expect("AC8 snap after");
        assert_eq!(after.worktree, before.worktree, "AC8 worktree unchanged");
        assert_eq!(after.config_kv, before.config_kv);
        assert_eq!(after.notes, before.notes);
        assert_eq!(after.pack_files, before.pack_files);
        let before_idx = before.index.as_ref().expect("idx before");
        let after_idx = after.index.as_ref().expect("idx after");
        assert_eq!(after_idx.extensions, before_idx.extensions);
        let mut expected_entries = before_idx.entries.clone();
        for entry in &mut expected_entries {
            if entry.path == "file" {
                entry.oid = head_file_oid.clone();
            }
        }
        assert_eq!(
            after_idx.entries, expected_entries,
            "AC8 index delta must only update `file`'s OID (restoring `other` and preserving `s`)"
        );
    }
}

#[tokio::test]
async fn commit_interactive_abort_without_staging() {
    use std::{
        io::Write,
        time::{Duration, Instant},
    };

    fn setup_abort_repo() -> tempfile::TempDir {
        let repo = cs_init_unsigned_repo();
        let root = repo.path();
        fs::write(root.join("file"), "F1\n").unwrap();
        fs::write(root.join("keep"), "K1\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "file", "keep"], root),
            "add file keep",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
            "base commit",
        );
        fs::write(root.join("file"), "F2\n").unwrap();
        // Sync operation-log v2 with the fixture worktree without altering `file` or index.
        assert_cli_success(
            &run_libra_command(&["add", "keep"], root),
            "sync worktree op",
        );
        repo
    }

    fn run_with_timeout(
        args: &[&str],
        cwd: &std::path::Path,
        stdin_bytes: &[u8],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let home = crate::command::test_home_dir(cwd);
        let config_home = home.join(".config");
        let global_db = crate::command::test_global_config_db(cwd);
        let system_db = crate::command::test_system_config_db(cwd);
        fs::create_dir_all(&config_home).unwrap();
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        // Restore the private HOME last so no dynamic `extra_env` key can leak
        // the ambient host HOME/USERPROFILE into the launched child.
        cmd.env("HOME", &home).env("USERPROFILE", &home);
        let mut child = cmd.spawn().expect("spawn interactive commit");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_bytes);
        }
        let start = Instant::now();
        let limit = Duration::from_secs(30);
        loop {
            if child.try_wait().expect("try_wait").is_some() {
                return child.wait_with_output().expect("wait_with_output");
            }
            if start.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                panic!("interactive commit hung for >30s on args={args:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    // AC1: update `file` -> revert `file` -> quit -> LBR-REPO-003 + failed-command SNAP-EQ.
    let repo1 = setup_abort_repo();
    let root1 = repo1.path();
    #[cfg(feature = "storage-sqlite")]
    let snap1 = cs_capture_snap_if_sqlite(root1).await;
    let ac1 = run_with_timeout(
        &["commit", "--no-verify", "-m", "r", "--interactive"],
        root1,
        b"2\n1\n\n3\n1\n\n7\n",
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac1.status.success(),
        "AC1 must fail without staged content"
    );
    let (stderr1, report1) = parse_cli_error_stderr(&ac1.stderr);
    assert_eq!(
        report1.error_code, "LBR-REPO-003",
        "AC1 expected LBR-REPO-003, stderr:\n{stderr1}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root1,
        snap1.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC2: immediate EOF -> LBR-REPO-003 + SNAP-EQ.
    let repo2 = setup_abort_repo();
    let root2 = repo2.path();
    #[cfg(feature = "storage-sqlite")]
    let snap2 = cs_capture_snap_if_sqlite(root2).await;
    let ac2 = run_with_timeout(
        &["commit", "--no-verify", "-m", "e", "--interactive"],
        root2,
        b"",
        &[("LIBRA_ERROR_JSON", "1")],
    );
    assert!(!ac2.status.success(), "AC2 must fail on immediate EOF");
    let (stderr2, report2) = parse_cli_error_stderr(&ac2.stderr);
    assert_eq!(
        report2.error_code, "LBR-REPO-003",
        "AC2 expected LBR-REPO-003, stderr:\n{stderr2}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root2,
        snap2.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;

    // AC3: invalid menu choice `9` then EOF -> stderr contains `Huh (9)?` + SNAP-EQ.
    let repo3 = setup_abort_repo();
    let root3 = repo3.path();
    #[cfg(feature = "storage-sqlite")]
    let snap3 = cs_capture_snap_if_sqlite(root3).await;
    let ac3 = run_with_timeout(
        &["commit", "--no-verify", "-m", "h", "--interactive"],
        root3,
        b"9\n",
        &[],
    );
    assert!(!ac3.status.success(), "AC3 must fail when nothing staged");
    let stderr3 = String::from_utf8_lossy(&ac3.stderr);
    assert!(
        stderr3.contains("Huh (9)?"),
        "AC3 expected stderr containing `Huh (9)?`, got:\n{stderr3}"
    );
    #[cfg(feature = "storage-sqlite")]
    cs_assert_snap_eq_if_sqlite(
        root3,
        snap3.as_ref(),
        &super::snapshot::SnapCompareOptions::failed_command("commit"),
    )
    .await;
}

#[tokio::test]
async fn commit_date_approxidate() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("a.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );

    // AC1: TZ=UTC `midnight the 12th of october, anno domini 1979` -> `308534400 +0000`.
    let ac1 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "midnight the 12th of october, anno domini 1979",
        ],
        root,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&ac1, "AC1 approxidate 1979");
    let (ts1, tz1) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts1.as_str(), tz1.as_str()),
        ("308534400", "+0000"),
        "AC1 author date"
    );

    // AC2: TZ=UTC `noon the 1st of january anno domini 2000` (no comma) -> `946728000 +0000`.
    let ac2 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "noon the 1st of january anno domini 2000",
        ],
        root,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&ac2, "AC2 approxidate 2000");
    let (ts2, tz2) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts2.as_str(), tz2.as_str()),
        ("946728000", "+0000"),
        "AC2 author date"
    );

    // AC3: TZ=Asia/Shanghai `midnight the 23rd of february, anno domini 2021` -> `1614009600 +0800`.
    let ac3 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "midnight the 23rd of february, anno domini 2021",
        ],
        root,
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&ac3, "AC3 approxidate 2021 Asia/Shanghai");
    let (ts3, tz3) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts3.as_str(), tz3.as_str()),
        ("1614009600", "+0800"),
        "AC3 author date"
    );

    // AC4: bogus dates `seventeen` and `last funday` fail with LBR-CLI-002 + SNAP-EQ.
    for (label, bad_date) in [
        ("AC4 seventeen", "seventeen"),
        ("AC4 last funday", "last funday"),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = cs_capture_snap_if_sqlite(root).await;
        let out = run_libra_command_with_env(
            &[
                "commit",
                "--no-verify",
                "--amend",
                "--no-edit",
                "--date",
                bad_date,
            ],
            root,
            &[("TZ", "UTC"), ("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!out.status.success(), "{label} must fail");
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "{label} expected LBR-CLI-002, stderr:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        cs_assert_snap_eq_if_sqlite(
            root,
            snap_pre.as_ref(),
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        )
        .await;
    }

    // CSN-07 (`DEFER-CS-06`): `last friday` is now accepted by `commit --date`.
    let last_fri = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "last friday",
        ],
        root,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&last_fri, "CSN-07 last friday");
    let (_, tz_fri) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(tz_fri, "+0000");
}

#[tokio::test]
async fn commit_date_local_iso_and_dst() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("a.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "base commit",
    );

    // AC1: TZ=Asia/Shanghai `2024-05-01 12:30:00` -> `1714537800 +0800`.
    let ac1 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "2024-05-01 12:30:00",
        ],
        root,
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&ac1, "AC1 space ISO Asia/Shanghai");
    let (ts1, tz1) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts1.as_str(), tz1.as_str()),
        ("1714537800", "+0800"),
        "AC1 author date"
    );

    // AC2: TZ=Asia/Shanghai `2024-05-01T12:30:00` -> `1714537800 +0800`.
    let ac2 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "2024-05-01T12:30:00",
        ],
        root,
        &[("TZ", "Asia/Shanghai")],
    );
    assert_cli_success(&ac2, "AC2 T-separated ISO Asia/Shanghai");
    let (ts2, tz2) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts2.as_str(), tz2.as_str()),
        ("1714537800", "+0800"),
        "AC2 author date"
    );

    // AC3: TZ=America/New_York nonexistent local time `2024-03-10 02:30:00`
    // (Git `date.c` `mktime` with `tm_isdst=-1` + `local_tzoffset`: `1710055800 -0400`).
    let ac3 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "2024-03-10 02:30:00",
        ],
        root,
        &[("TZ", "America/New_York")],
    );
    assert_cli_success(&ac3, "AC3 DST spring-forward gap");
    let (ts3, tz3) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts3.as_str(), tz3.as_str()),
        ("1710055800", "-0400"),
        "AC3 DST gap author date"
    );

    // AC4: TZ=America/New_York repeated local time `2024-11-03 01:30:00`
    // (fresh-process Git `date.c` / glibc `mktime(tm_isdst=-1)` picks the first
    // occurrence: `1730611800 -0400`).
    let ac4 = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--amend",
            "--no-edit",
            "--date",
            "2024-11-03 01:30:00",
        ],
        root,
        &[("TZ", "America/New_York")],
    );
    assert_cli_success(&ac4, "AC4 DST fall-back fold");
    let (ts4, tz4) = extract_sig_ts_and_offset(root, "author ");
    assert_eq!(
        (ts4.as_str(), tz4.as_str()),
        ("1730611800", "-0400"),
        "AC4 DST fold author date"
    );
}

#[tokio::test]
async fn trace2_event_emission() {
    use serde_json::Value;

    fn read_trace2_objects(path: &std::path::Path) -> Vec<Value> {
        let content = fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("failed to read trace2 file {}: {err}", path.display()));
        let mut out = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            let parsed: Value = serde_json::from_str(line).unwrap_or_else(|err| {
                panic!(
                    "line {} of {} is not valid JSON: {err}\nline={line:?}",
                    idx + 1,
                    path.display()
                )
            });
            assert!(
                parsed.is_object(),
                "line {} of {} must be a JSON object, got: {parsed}",
                idx + 1,
                path.display()
            );
            out.push(parsed);
        }
        out
    }

    fn project_lifecycle_events(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|obj| {
                let ev = obj
                    .get("event")
                    .and_then(Value::as_str)
                    .expect("event field must be a string");
                if ev == "cmd_name" {
                    let name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .expect("cmd_name event must carry string `name`");
                    format!("cmd_name:{name}")
                } else {
                    ev.to_string()
                }
            })
            .collect()
    }

    fn sorted_dir_entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    let trace_dir = tempfile::tempdir().expect("exclusive trace2 dir");

    // Stage a file for AC1/AC2.
    fs::write(root.join("a.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");

    // AC1 & AC2: `GIT_TRACE2_EVENT=<path>` on `libra commit -m x` emits valid
    // JSON objects whose projected sequence equals ["version","start","cmd_name:commit","exit"].
    let commit_trace = trace_dir.path().join("commit.jsonl");
    let ac12 = run_libra_command_with_env(
        &["commit", "--no-verify", "-m", "x"],
        root,
        &[("GIT_TRACE2_EVENT", commit_trace.to_str().unwrap())],
    );
    assert_cli_success(&ac12, "AC1/AC2 commit with GIT_TRACE2_EVENT");
    let commit_events = read_trace2_objects(&commit_trace);
    assert_eq!(
        project_lifecycle_events(&commit_events),
        vec!["version", "start", "cmd_name:commit", "exit"],
        "AC2 projected lifecycle events for commit"
    );

    // AC3, AC4, AC5: spawning `true` and `false` through the `trace2` child API
    // emits `child_start` with `argv[0] == "git"` and matching `child_exit` with
    // `code == 0` (`true`) and `code == 1` (`false`).
    let child_trace = trace_dir.path().join("child.jsonl");
    let session = libra::utils::trace2::Trace2Session::for_path(&child_trace);

    #[cfg(unix)]
    let mut cmd_true = std::process::Command::new("true");
    #[cfg(windows)]
    let mut cmd_true = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "exit", "0"]);
        c
    };
    let status_true = session
        .run_git_child(&mut cmd_true, &["true"])
        .expect("spawn true");
    assert!(status_true.success(), "true subprocess must succeed");

    #[cfg(unix)]
    let mut cmd_false = std::process::Command::new("false");
    #[cfg(windows)]
    let mut cmd_false = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "exit", "1"]);
        c
    };
    let status_false = session
        .run_git_child(&mut cmd_false, &["false"])
        .expect("spawn false");
    assert_eq!(status_false.code(), Some(1), "false subprocess must exit 1");

    let child_events = read_trace2_objects(&child_trace);
    let child_starts: Vec<&Value> = child_events
        .iter()
        .filter(|e| e.get("event").and_then(Value::as_str) == Some("child_start"))
        .collect();
    let child_exits: Vec<&Value> = child_events
        .iter()
        .filter(|e| e.get("event").and_then(Value::as_str) == Some("child_exit"))
        .collect();
    assert_eq!(
        child_starts.len(),
        2,
        "AC3 expected 2 child_start events, got: {child_events:?}"
    );
    for start in &child_starts {
        let argv0 = start
            .get("argv")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str);
        assert_eq!(
            argv0,
            Some("git"),
            "AC3 child_start argv[0] must be \"git\": {start}"
        );
    }

    let true_start = child_starts
        .iter()
        .find(|e| {
            e["argv"]
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(Value::as_str)
                == Some("true")
        })
        .expect("AC4 true child_start event must exist");
    let true_id = true_start["child_id"].as_u64().expect("true child_id");
    let true_exit = child_exits
        .iter()
        .find(|e| e["child_id"].as_u64() == Some(true_id))
        .expect("AC4 matching true child_exit event must exist");
    assert_eq!(
        true_exit["code"].as_i64(),
        Some(0),
        "AC4 true child_exit code must be 0: {true_exit}"
    );

    let false_start = child_starts
        .iter()
        .find(|e| {
            e["argv"]
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(Value::as_str)
                == Some("false")
        })
        .expect("AC5 false child_start event must exist");
    let false_id = false_start["child_id"].as_u64().expect("false child_id");
    let false_exit = child_exits
        .iter()
        .find(|e| e["child_id"].as_u64() == Some(false_id))
        .expect("AC5 matching false child_exit event must exist");
    assert_eq!(
        false_exit["code"].as_i64(),
        Some(1),
        "AC5 false child_exit code must be 1: {false_exit}"
    );

    // AC6: without `GIT_TRACE2_EVENT`, running `libra commit` leaves the
    // exclusive directory untouched.
    let quiet_dir = tempfile::tempdir().expect("AC6 exclusive dir");
    let entries_before = sorted_dir_entries(quiet_dir.path());
    fs::write(root.join("a.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage two");
    let mut no_trace_cmd = base_libra_command(&["commit", "--no-verify", "-m", "no-trace"], root);
    no_trace_cmd.env_remove("GIT_TRACE2_EVENT");
    let ac6 = no_trace_cmd.output().expect("run commit without trace2");
    assert_cli_success(&ac6, "AC6 commit without GIT_TRACE2_EVENT");
    let entries_after = sorted_dir_entries(quiet_dir.path());
    assert_eq!(
        entries_after, entries_before,
        "AC6 exclusive trace directory must remain unchanged when GIT_TRACE2_EVENT is unset"
    );

    // AC7: unwritable `GIT_TRACE2_EVENT` path does not prevent `libra commit -m y`
    // from creating a commit.
    let head_before_ac7 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    fs::write(root.join("a.txt"), "three\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage three");
    let unwritable_trace = trace_dir
        .path()
        .join("nonexistent-parent-dir")
        .join("trace.jsonl");
    let ac7 = run_libra_command_with_env(
        &["commit", "--no-verify", "-m", "y"],
        root,
        &[("GIT_TRACE2_EVENT", unwritable_trace.to_str().unwrap())],
    );
    assert_cli_success(&ac7, "AC7 commit with unwritable GIT_TRACE2_EVENT");
    let head_after_ac7 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_ne!(
        head_after_ac7, head_before_ac7,
        "AC7 commit must advance HEAD even when GIT_TRACE2_EVENT target is unwritable"
    );
    let subject_ac7 =
        String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(subject_ac7, "y", "AC7 commit message must be 'y'");

    // AC8: `GIT_TRACE2_EVENT=<path>` on `libra status` emits lifecycle events
    // globally from `src/cli.rs`: ["version","start","cmd_name:status","exit"].
    let status_trace = trace_dir.path().join("status.jsonl");
    let ac8 = run_libra_command_with_env(
        &["status"],
        root,
        &[("GIT_TRACE2_EVENT", status_trace.to_str().unwrap())],
    );
    assert_cli_success(&ac8, "AC8 status with GIT_TRACE2_EVENT");
    let status_events = read_trace2_objects(&status_trace);
    assert_eq!(
        project_lifecycle_events(&status_events),
        vec!["version", "start", "cmd_name:status", "exit"],
        "AC8 projected lifecycle events for status"
    );
}

// ===========================================================================
// CS-19c / CS-19b / CS-19a / CS-22a verification tests
// ===========================================================================

#[cfg(feature = "storage-sqlite")]
fn collect_amend_oplog_metadata_oids(
    repo: &Path,
    before: &super::snapshot::RepoSnapshot,
    after: &super::snapshot::RepoSnapshot,
) -> std::collections::BTreeSet<String> {
    use std::str::FromStr;

    use libra::internal::operation::view::{RepoViewV2, WorkspaceSnapshotV2};

    let before_op_ids: std::collections::BTreeSet<&str> = before
        .operation_log
        .operations
        .iter()
        .map(|op| op.op_id.as_str())
        .collect();
    let storage =
        libra::utils::client_storage::ClientStorage::try_init(repo.join(".libra/objects"))
            .expect("open objects for op-log view inspection");
    let mut oids = std::collections::BTreeSet::new();
    for op in &after.operation_log.operations {
        if before_op_ids.contains(op.op_id.as_str()) {
            continue;
        }
        if let Some(pred) = &op.predecessor_map_oid {
            oids.insert(pred.clone());
        }
        for view_oid in [&op.pre_view_oid, &op.post_view_oid] {
            if view_oid.chars().all(|c| c == '0') {
                continue;
            }
            oids.insert(view_oid.clone());
            let Ok(oid) = git_internal::hash::ObjectHash::from_str(view_oid) else {
                continue;
            };
            let Ok(bytes) = storage.get(&oid) else {
                continue;
            };
            let Ok(view) = RepoViewV2::from_canonical_bytes(&bytes) else {
                continue;
            };
            oids.insert(view.refs_facet_oid.to_string());
            for facet_oid in view.extension_facets.values() {
                oids.insert(facet_oid.to_string());
            }
            for ws_oid in view.workspaces.values() {
                oids.insert(ws_oid.to_string());
                if let Ok(ws_bytes) = storage.get(ws_oid)
                    && let Ok(ws) = WorkspaceSnapshotV2::from_canonical_bytes(&ws_bytes)
                {
                    oids.insert(ws.raw_index_blob_oid.to_string());
                    oids.insert(ws.untracked_manifest_oid.to_string());
                    if let Some(sparse) = ws.sparse_facet_oid {
                        oids.insert(sparse.to_string());
                    }
                    if let Some(seq) = ws.sequencer_facet_oid {
                        oids.insert(seq.to_string());
                    }
                }
            }
        }
    }
    oids
}

#[cfg(feature = "storage-sqlite")]
fn assert_notes_amend_snap_delta(
    repo: &Path,
    before: &super::snapshot::RepoSnapshot,
    after: &super::snapshot::RepoSnapshot,
    new_commit_oid: &str,
    expected_notes: &[(&str, &str, &str)],
    label: &str,
) {
    use super::snapshot::{NoteRow, SnapCompareOptions, diff_snapshots};

    let mut normalized_after = after.clone();

    // ① Only `main` Branch ref moves to `new_commit_oid`.
    let mut expected_refs = before.refs.clone();
    let mut moved = false;
    for r in &mut expected_refs {
        if r.kind == "Branch" && r.name.as_deref() == Some("main") && r.remote.is_none() {
            r.commit = Some(new_commit_oid.to_string());
            moved = true;
        }
    }
    assert!(moved, "{label}: main branch row must exist");
    assert_eq!(after.refs, expected_refs, "{label}: ① refs delta mismatch");
    normalized_after.refs = before.refs.clone();

    // ② Reflog grows only with entries pointing to `new_commit_oid`.
    assert!(
        after.reflog.len() > before.reflog.len(),
        "{label}: ② reflog must grow"
    );
    assert_eq!(
        &after.reflog[..before.reflog.len()],
        before.reflog.as_slice(),
        "{label}: ② existing reflog entries must not change"
    );
    for entry in &after.reflog[before.reflog.len()..] {
        assert_eq!(
            entry.new_oid, new_commit_oid,
            "{label}: ② unexpected reflog entry: {entry:?}"
        );
    }
    normalized_after.reflog = before.reflog.clone();

    // ⑤ & ⑧ Only `new_commit_oid` (if newly created) + op-log view metadata blobs.
    let mut expected_new_oids = std::collections::BTreeSet::new();
    if !before.objects.contains_key(new_commit_oid) {
        expected_new_oids.insert(new_commit_oid.to_string());
    }
    for oid in collect_amend_oplog_metadata_oids(repo, before, after) {
        if !before.objects.contains_key(&oid) {
            assert_eq!(
                after.objects.get(&oid).map(|o| o.obj_type.as_str()),
                Some("blob"),
                "{label}: op-log metadata object {oid} must be a blob"
            );
            expected_new_oids.insert(oid);
        }
    }
    for (oid, info) in &before.objects {
        assert_eq!(
            after.objects.get(oid),
            Some(info),
            "{label}: ⑤ existing object {oid} mutated"
        );
    }
    let actual_new_oids: std::collections::BTreeSet<String> = after
        .objects
        .keys()
        .filter(|k| !before.objects.contains_key(*k))
        .cloned()
        .collect();
    assert_eq!(
        actual_new_oids, expected_new_oids,
        "{label}: ⑤ new objects set mismatch"
    );
    assert_eq!(
        after.objects[new_commit_oid].obj_type, "commit",
        "{label}: new commit object type"
    );
    assert_eq!(
        after.pack_files, before.pack_files,
        "{label}: ⑧ pack_files must not change"
    );
    for (rel, hash) in &before.loose_files {
        assert_eq!(
            after.loose_files.get(rel),
            Some(hash),
            "{label}: ⑧ existing loose file {rel} mutated"
        );
    }
    let actual_new_loose_oids: std::collections::BTreeSet<String> = after
        .loose_files
        .keys()
        .filter(|k| !before.loose_files.contains_key(*k))
        .map(|k| k.replace('/', ""))
        .collect();
    assert_eq!(
        actual_new_loose_oids, expected_new_oids,
        "{label}: ⑧ new loose files must correspond 1-to-1 with ⑤"
    );
    normalized_after.objects = before.objects.clone();
    normalized_after.loose_files = before.loose_files.clone();

    // ⑨ Exact notes table rows (ignoring autoincrement id).
    let mut actual_notes: Vec<(String, String, String)> = after
        .notes
        .iter()
        .map(|n: &NoteRow| (n.notes_ref.clone(), n.object.clone(), n.blob.clone()))
        .collect();
    actual_notes.sort();
    let mut want_notes: Vec<(String, String, String)> = expected_notes
        .iter()
        .map(|(r, o, b)| ((*r).to_string(), (*o).to_string(), (*b).to_string()))
        .collect();
    want_notes.sort();
    assert_eq!(actual_notes, want_notes, "{label}: ⑨ notes rows mismatch");
    normalized_after.notes = before.notes.clone();

    let diffs = diff_snapshots(
        before,
        &normalized_after,
        &SnapCompareOptions::succeeded_command("commit"),
    );
    assert!(
        diffs.is_empty(),
        "{label}: unexpected SNAP-Δ diffs:\n{}",
        diffs.join("\n")
    );
}

fn run_notes_iso(
    args: &[&str],
    cwd: &Path,
    env_root: &Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let home = env_root.join("home");
    let global_db = env_root.join("global.db");
    let system_db = env_root.join("system.db");
    let _ = fs::create_dir_all(&home);
    let home_s = home.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let mut env = vec![
        ("HOME", home_s.as_str()),
        ("XDG_CONFIG_HOME", home_s.as_str()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_s.as_str()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_s.as_str()),
        ("LIBRA_COMMITTER_NAME", "Notes Tester"),
        ("LIBRA_COMMITTER_EMAIL", "notes@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];
    env.extend_from_slice(extra_env);
    run_libra_command_with_env(args, cwd, &env)
}

/// CS-19c AC1–AC6 (#777): non-default `notes.rewriteMode` (`overwrite`,
/// `ignore`, `cat_sort_uniq`) warns and skips the entire amend notes rewrite
/// phase without mutating the `notes` table.
#[tokio::test]
async fn commit_amend_notes_rewrite_unsupported_modes() {
    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");

    fn build_base_repo(repo: &Path, env_root: &Path) -> (String, String) {
        fs::create_dir_all(repo).unwrap();
        assert_cli_success(&run_notes_iso(&["init"], repo, env_root, &[]), "init");
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.name", "Notes Tester"],
                repo,
                env_root,
                &[],
            ),
            "user.name",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.email", "notes@example.com"],
                repo,
                env_root,
                &[],
            ),
            "user.email",
        );
        fs::write(repo.join("f.txt"), "v0\n").unwrap();
        assert_cli_success(
            &run_notes_iso(&["add", "f.txt"], repo, env_root, &[]),
            "add v0",
        );
        assert_cli_success(
            &run_notes_iso(
                &["commit", "--no-gpg-sign", "-m", "base"],
                repo,
                env_root,
                &[],
            ),
            "commit c0",
        );
        let c0 = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "m1", &c0], repo, env_root, &[]),
            "add m1",
        );
        fs::write(repo.join("f.txt"), "v1\n").unwrap();
        assert_cli_success(
            &run_notes_iso(&["add", "f.txt"], repo, env_root, &[]),
            "add v1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["commit", "--no-gpg-sign", "-m", "orig"],
                repo,
                env_root,
                &[],
            ),
            "commit c1",
        );
        let c1 = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "n1", &c1], repo, env_root, &[]),
            "add n1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "notes.rewriteRef", "refs/notes/commits"],
                repo,
                env_root,
                &[],
            ),
            "set notes.rewriteRef",
        );
        (c0, c1)
    }

    for (mode, label) in [
        ("overwrite", "AC1-AC2"),
        ("ignore", "AC3-AC4"),
        ("cat_sort_uniq", "AC5-AC6"),
    ] {
        let repo = tmp.path().join(format!("repo-{mode}"));
        let (c0, c1) = build_base_repo(&repo, &env_root);
        // Materialize the deterministic amended commit object in the ODB first
        // (with rewriteRef unset) and reset HEAD back to `c1` so `notes add`
        // can attach pre-existing note `t1` to that exact future commit OID.
        assert_cli_success(
            &run_notes_iso(
                &["config", "--unset", "notes.rewriteRef"],
                &repo,
                &env_root,
                &[],
            ),
            "unset notes.rewriteRef for pre-seed",
        );
        assert_cli_success(
            &run_notes_iso(
                &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
                &repo,
                &env_root,
                &[],
            ),
            "materialize future amended commit OID",
        );
        let predicted_new_oid = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_notes_iso(&["reset", "--soft", &c1], &repo, &env_root, &[]),
            "reset soft back to c1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "notes.rewriteRef", "refs/notes/commits"],
                &repo,
                &env_root,
                &[],
            ),
            "restore notes.rewriteRef",
        );
        // Pre-seed note `t1` on the deterministic future amended commit OID.
        assert_cli_success(
            &run_notes_iso(
                &["notes", "add", "-m", "t1", &predicted_new_oid],
                &repo,
                &env_root,
                &[],
            ),
            "pre-seed t1 on predicted OID",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "notes.rewriteMode", mode],
                &repo,
                &env_root,
                &[],
            ),
            "set notes.rewriteMode",
        );

        #[cfg(feature = "storage-sqlite")]
        let snap_before = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap before"),
            )
        } else {
            None
        };

        let out = run_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
            &repo,
            &env_root,
            &[],
        );
        assert_cli_success(&out, &format!("{label} amend with mode={mode}"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        let expected_warn = format!("notes.rewriteMode '{mode}' is not supported");
        assert!(
            stderr.contains(&expected_warn),
            "{label}: expected warning {expected_warn:?} in stderr:\n{stderr}"
        );

        let actual_new_oid = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            actual_new_oid, predicted_new_oid,
            "{label}: deterministic OID"
        );

        // All three notes (`m1`, `n1`, `t1`) must remain untouched.
        assert_eq!(
            String::from_utf8_lossy(
                &run_notes_iso(&["notes", "show", &c0], &repo, &env_root, &[]).stdout
            ),
            "m1",
            "{label}: m1 preserved"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_notes_iso(&["notes", "show", &c1], &repo, &env_root, &[]).stdout
            ),
            "n1",
            "{label}: n1 preserved"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_notes_iso(&["notes", "show", &actual_new_oid], &repo, &env_root, &[]).stdout
            ),
            "t1",
            "{label}: pre-existing t1 preserved unchanged"
        );

        #[cfg(feature = "storage-sqlite")]
        if let Some(before) = snap_before {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap after");
            let expected_notes: Vec<(&str, &str, &str)> = before
                .notes
                .iter()
                .map(|n| (n.notes_ref.as_str(), n.object.as_str(), n.blob.as_str()))
                .collect();
            assert_notes_amend_snap_delta(
                &repo,
                &before,
                &after,
                &actual_new_oid,
                &expected_notes,
                label,
            );
        }
    }
}

/// CS-19b AC1–AC8 (#777): `notes.rewriteRef` supports multiple config values
/// and glob expansion over existing `notes_ref` namespaces in `notes`.
#[tokio::test]
async fn commit_amend_notes_rewrite_multi_and_glob() {
    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");

    fn build_multi_ref_repo(repo: &Path, env_root: &Path) -> (String, String) {
        fs::create_dir_all(repo).unwrap();
        assert_cli_success(&run_notes_iso(&["init"], repo, env_root, &[]), "init");
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.name", "Notes Tester"],
                repo,
                env_root,
                &[],
            ),
            "user.name",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.email", "notes@example.com"],
                repo,
                env_root,
                &[],
            ),
            "user.email",
        );
        fs::write(repo.join("f.txt"), "v0\n").unwrap();
        assert_cli_success(
            &run_notes_iso(&["add", "f.txt"], repo, env_root, &[]),
            "add v0",
        );
        assert_cli_success(
            &run_notes_iso(
                &["commit", "--no-gpg-sign", "-m", "base"],
                repo,
                env_root,
                &[],
            ),
            "commit c0",
        );
        let c0 = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "m1", &c0], repo, env_root, &[]),
            "add m1",
        );
        fs::write(repo.join("f.txt"), "v1\n").unwrap();
        assert_cli_success(
            &run_notes_iso(&["add", "f.txt"], repo, env_root, &[]),
            "add v1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["commit", "--no-gpg-sign", "-m", "orig"],
                repo,
                env_root,
                &[],
            ),
            "commit c1",
        );
        let c1 = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_notes_iso(
                &[
                    "notes",
                    "--ref",
                    "refs/notes/commits",
                    "add",
                    "-m",
                    "n1",
                    &c1,
                ],
                repo,
                env_root,
                &[],
            ),
            "add n1",
        );
        assert_cli_success(
            &run_notes_iso(
                &[
                    "notes",
                    "--ref",
                    "refs/notes/review",
                    "add",
                    "-m",
                    "r1",
                    &c1,
                ],
                repo,
                env_root,
                &[],
            ),
            "add r1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["notes", "--ref", "refs/notes/other", "add", "-m", "o1", &c1],
                repo,
                env_root,
                &[],
            ),
            "add o1",
        );
        (c0, c1)
    }

    // --- Fixture 1 (AC1–AC4): two multi-valued `notes.rewriteRef` entries ---
    let repo1 = tmp.path().join("multi");
    let (c0_1, c1_1) = build_multi_ref_repo(&repo1, &env_root);
    let _ = (&c0_1, &c1_1);
    assert_cli_success(
        &run_notes_iso(
            &["config", "--add", "notes.rewriteRef", "refs/notes/commits"],
            &repo1,
            &env_root,
            &[],
        ),
        "add rewriteRef commits",
    );
    assert_cli_success(
        &run_notes_iso(
            &["config", "--add", "notes.rewriteRef", "refs/notes/review"],
            &repo1,
            &env_root,
            &[],
        ),
        "add rewriteRef review",
    );

    #[cfg(feature = "storage-sqlite")]
    let snap_b1 = if repo1.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo1)
                .await
                .expect("snap_b1"),
        )
    } else {
        None
    };

    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
            &repo1,
            &env_root,
            &[],
        ),
        "Fixture 1 amend",
    );
    let new1 = String::from_utf8_lossy(
        &run_notes_iso(&["rev-parse", "HEAD"], &repo1, &env_root, &[]).stdout,
    )
    .trim()
    .to_string();

    // AC1: refs/notes/commits -> n1
    let show_c1 = run_notes_iso(
        &["notes", "--ref", "refs/notes/commits", "show", &new1],
        &repo1,
        &env_root,
        &[],
    );
    assert_cli_success(&show_c1, "AC1 show commits");
    assert_eq!(String::from_utf8_lossy(&show_c1.stdout), "n1");

    // AC2: refs/notes/review -> r1
    let show_r1 = run_notes_iso(
        &["notes", "--ref", "refs/notes/review", "show", &new1],
        &repo1,
        &env_root,
        &[],
    );
    assert_cli_success(&show_r1, "AC2 show review");
    assert_eq!(String::from_utf8_lossy(&show_r1.stdout), "r1");

    // AC3: refs/notes/other -> absent
    let show_o1 = run_notes_iso(
        &["notes", "--ref", "refs/notes/other", "show", &new1],
        &repo1,
        &env_root,
        &[],
    );
    assert!(
        !show_o1.status.success(),
        "AC3: refs/notes/other must NOT be copied on new commit"
    );

    // AC4: SNAP-Δ
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_b1 {
        let after = super::snapshot::capture_snapshot(&repo1)
            .await
            .expect("snap_a1");
        let blob_of = |r: &str, o: &str| -> String {
            before
                .notes
                .iter()
                .find(|n| n.notes_ref == r && n.object == o)
                .unwrap_or_else(|| panic!("missing baseline note ({r}, {o})"))
                .blob
                .clone()
        };
        let m1_blob = blob_of("refs/notes/commits", &c0_1);
        let n1_blob = blob_of("refs/notes/commits", &c1_1);
        let r1_blob = blob_of("refs/notes/review", &c1_1);
        let o1_blob = blob_of("refs/notes/other", &c1_1);
        assert_notes_amend_snap_delta(
            &repo1,
            &before,
            &after,
            &new1,
            &[
                ("refs/notes/commits", &c0_1, &m1_blob),
                ("refs/notes/commits", &c1_1, &n1_blob),
                ("refs/notes/review", &c1_1, &r1_blob),
                ("refs/notes/other", &c1_1, &o1_blob),
                ("refs/notes/commits", &new1, &n1_blob),
                ("refs/notes/review", &new1, &r1_blob),
            ],
            "AC4",
        );
    }

    // --- Fixture 2 (AC5–AC8): glob `refs/notes/*` ---
    let repo2 = tmp.path().join("glob");
    let (c0_2, c1_2) = build_multi_ref_repo(&repo2, &env_root);
    let _ = (&c0_2, &c1_2);
    assert_cli_success(
        &run_notes_iso(
            &["config", "notes.rewriteRef", "refs/notes/*"],
            &repo2,
            &env_root,
            &[],
        ),
        "set glob rewriteRef",
    );

    #[cfg(feature = "storage-sqlite")]
    let snap_b2 = if repo2.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo2)
                .await
                .expect("snap_b2"),
        )
    } else {
        None
    };

    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "y"],
            &repo2,
            &env_root,
            &[],
        ),
        "Fixture 2 amend",
    );
    let new2 = String::from_utf8_lossy(
        &run_notes_iso(&["rev-parse", "HEAD"], &repo2, &env_root, &[]).stdout,
    )
    .trim()
    .to_string();

    for (ref_name, expected, label) in [
        ("refs/notes/commits", "n1", "AC5"),
        ("refs/notes/review", "r1", "AC6"),
        ("refs/notes/other", "o1", "AC7"),
    ] {
        let show = run_notes_iso(
            &["notes", "--ref", ref_name, "show", &new2],
            &repo2,
            &env_root,
            &[],
        );
        assert_cli_success(&show, &format!("{label} show {ref_name}"));
        assert_eq!(String::from_utf8_lossy(&show.stdout), expected, "{label}");
    }

    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_b2 {
        let after = super::snapshot::capture_snapshot(&repo2)
            .await
            .expect("snap_a2");
        let blob_of = |r: &str, o: &str| -> String {
            before
                .notes
                .iter()
                .find(|n| n.notes_ref == r && n.object == o)
                .unwrap_or_else(|| panic!("missing baseline note ({r}, {o})"))
                .blob
                .clone()
        };
        let m1_blob = blob_of("refs/notes/commits", &c0_2);
        let n1_blob = blob_of("refs/notes/commits", &c1_2);
        let r1_blob = blob_of("refs/notes/review", &c1_2);
        let o1_blob = blob_of("refs/notes/other", &c1_2);
        assert_notes_amend_snap_delta(
            &repo2,
            &before,
            &after,
            &new2,
            &[
                ("refs/notes/commits", &c0_2, &m1_blob),
                ("refs/notes/commits", &c1_2, &n1_blob),
                ("refs/notes/review", &c1_2, &r1_blob),
                ("refs/notes/other", &c1_2, &o1_blob),
                ("refs/notes/commits", &new2, &n1_blob),
                ("refs/notes/review", &new2, &r1_blob),
                ("refs/notes/other", &new2, &o1_blob),
            ],
            "AC8",
        );
    }
}

/// CS-19a AC1–AC8 (#777): amend notes copy Phase 2 strict `repository -> worktree`
/// non-blocking lock ordering, held-lock baseline comparison, contention &
/// baseline-drift skip warning, op-log isolation, and immediate post-phase lease
/// release.
#[tokio::test]
async fn commit_amend_notes_rewrite_contention() {
    use std::process::{Command, Stdio};

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");

    fn build_contention_repo(repo: &Path, env_root: &Path) -> (String, String, String, String) {
        fs::create_dir_all(repo).unwrap();
        assert_cli_success(&run_notes_iso(&["init"], repo, env_root, &[]), "init");
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.name", "Notes Tester"],
                repo,
                env_root,
                &[],
            ),
            "user.name",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "user.email", "notes@example.com"],
                repo,
                env_root,
                &[],
            ),
            "user.email",
        );
        let mut commits = Vec::new();
        for (idx, content) in ["c0", "c2", "c3", "c1"].iter().enumerate() {
            fs::write(repo.join("f.txt"), format!("{content}\n")).unwrap();
            assert_cli_success(
                &run_notes_iso(&["add", "f.txt"], repo, env_root, &[]),
                "add",
            );
            let date = format!("{} +0000", 1_700_000_000 + idx * 60);
            assert_cli_success(
                &run_notes_iso(
                    &["commit", "--no-gpg-sign", "-m", content],
                    repo,
                    env_root,
                    &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
                ),
                "commit",
            );
            let oid = String::from_utf8_lossy(
                &run_notes_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
            )
            .trim()
            .to_string();
            commits.push(oid);
        }
        let (c0, c2, c3, c1) = (
            commits[0].clone(),
            commits[1].clone(),
            commits[2].clone(),
            commits[3].clone(),
        );
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "m1", &c0], repo, env_root, &[]),
            "add m1",
        );
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "m2", &c2], repo, env_root, &[]),
            "add m2",
        );
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "n1", &c1], repo, env_root, &[]),
            "add n1",
        );
        assert_cli_success(
            &run_notes_iso(
                &["config", "notes.rewriteRef", "refs/notes/commits"],
                repo,
                env_root,
                &[],
            ),
            "set notes.rewriteRef",
        );
        (c0, c2, c3, c1)
    }

    fn spawn_notes_iso(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> std::process::Child {
        let home = env_root.join("home");
        let global_db = env_root.join("global.db");
        let system_db = env_root.join("system.db");
        let _ = fs::create_dir_all(&home);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(cwd)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LIBRA_COMMITTER_NAME", "Notes Tester")
            .env("LIBRA_COMMITTER_EMAIL", "notes@example.com")
            .env("GIT_AUTHOR_DATE", "1700001000 +0000")
            .env("GIT_COMMITTER_DATE", "1700001000 +0000")
            .env("LIBRA_TEST", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        // Restore the private HOME last so no dynamic `extra_env` key can leak
        // the ambient host HOME into the launched child.
        cmd.env("HOME", &home);
        cmd.spawn().expect("spawn libra")
    }

    async fn wait_for_file(path: &Path, label: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for rendezvous file {label}: {}",
                path.display()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[cfg(feature = "storage-sqlite")]
    fn assert_amend_oplog_only_changed_head_and_main(
        repo: &Path,
        before: &super::snapshot::RepoSnapshot,
        after: &super::snapshot::RepoSnapshot,
        new_head: &str,
        label: &str,
    ) {
        use std::str::FromStr;

        use libra::internal::operation::view::RepoViewV2;

        let before_ids: std::collections::BTreeSet<&str> = before
            .operation_log
            .operations
            .iter()
            .map(|o| o.op_id.as_str())
            .collect();
        let amend_op = after
            .operation_log
            .operations
            .iter()
            .find(|o| {
                !before_ids.contains(o.op_id.as_str())
                    && o.command_name.as_deref() == Some("commit")
            })
            .unwrap_or_else(|| panic!("{label}: missing amend operation row"));
        let storage =
            libra::utils::client_storage::ClientStorage::try_init(repo.join(".libra/objects"))
                .expect("open objects");
        let load_view = |oid_str: &str| -> (RepoViewV2, serde_json::Value) {
            let oid = git_internal::hash::ObjectHash::from_str(oid_str).expect("view oid");
            let view = RepoViewV2::from_canonical_bytes(&storage.get(&oid).expect("view bytes"))
                .expect("decode view");
            let refs_json: serde_json::Value =
                serde_json::from_slice(&storage.get(&view.refs_facet_oid).expect("refs blob"))
                    .expect("decode refs facet");
            (view, refs_json)
        };
        let (pre_view, pre_refs) = load_view(&amend_op.pre_view_oid);
        let (post_view, post_refs) = load_view(&amend_op.post_view_oid);
        // Workspace snapshots (index/worktree) must be unchanged on this message-only amend.
        assert_eq!(
            pre_view.workspaces, post_view.workspaces,
            "{label}: amend op-log before/after workspaces should be unchanged"
        );
        // Only the `main` branch commit moved to `new_head`.
        let pre_arr = pre_refs["references"].as_array().expect("pre references");
        let post_arr = post_refs["references"].as_array().expect("post references");
        assert_eq!(pre_arr.len(), post_arr.len(), "{label}: ref row count");
        let mut changed_count = 0usize;
        for (pre_r, post_r) in pre_arr.iter().zip(post_arr.iter()) {
            if pre_r != post_r {
                assert_eq!(
                    pre_r["kind"], "Branch",
                    "{label}: only branch ref may change"
                );
                assert_eq!(
                    pre_r["name"], "main",
                    "{label}: only main branch may change"
                );
                assert_eq!(
                    post_r["commit"].as_str(),
                    Some(new_head),
                    "{label}: post commit OID must equal new HEAD"
                );
                changed_count += 1;
            }
        }
        assert_eq!(
            changed_count, 1,
            "{label}: exactly one branch ref change expected"
        );
    }

    // --- Scenario A (AC1, AC2, AC5, AC6): repository lease held before Phase 2 ---
    {
        let repo = tmp.path().join("repo-lock-busy");
        let (_c0, _c2, c3, _c1) = build_contention_repo(&repo, &env_root);
        #[cfg(feature = "storage-sqlite")]
        let snap_before = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap_before A"),
            )
        } else {
            None
        };

        let ready = tmp.path().join("a-pre-phase2.ready");
        let go = tmp.path().join("a-pre-phase2.go");
        let child = spawn_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "x"],
            &repo,
            &env_root,
            &[
                (
                    "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_READY_PATH",
                    ready.to_str().unwrap(),
                ),
                (
                    "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_GO_PATH",
                    go.to_str().unwrap(),
                ),
            ],
        );
        wait_for_file(&ready, "A pre-phase2").await;

        let scope = libra::internal::worktree_scope::RequestScope {
            scope: libra::internal::worktree_scope::WorktreeScope::Main,
            workdir: repo.clone(),
            gitdir: repo.join(".libra"),
            storage: repo.join(".libra"),
            worktree_root: repo.clone(),
        };
        let held_repo_lease =
            libra::internal::operation::ScopeLease::acquire_repository(&scope, "test-repo", None)
                .await
                .expect("acquire repository lease before phase 2");
        fs::write(&go, "go").unwrap();
        let out = child.wait_with_output().expect("wait amend A");
        drop(held_repo_lease);

        assert_cli_success(&out, "AC1 amend under repo lease contention");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning: notes rewrite skipped"),
            "AC1: expected 'warning: notes rewrite skipped', got stderr:\n{stderr}"
        );
        let new_head = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert!(
            !run_notes_iso(&["notes", "show", &new_head], &repo, &env_root, &[])
                .status
                .success(),
            "AC2: new HEAD must have no note when phase 2 was skipped"
        );

        #[cfg(feature = "storage-sqlite")]
        if let Some(before) = snap_before {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap_after A");
            let expected_notes: Vec<(&str, &str, &str)> = before
                .notes
                .iter()
                .map(|n| (n.notes_ref.as_str(), n.object.as_str(), n.blob.as_str()))
                .collect();
            assert_notes_amend_snap_delta(
                &repo,
                &before,
                &after,
                &new_head,
                &expected_notes,
                "AC2",
            );
            assert_amend_oplog_only_changed_head_and_main(
                &repo, &before, &after, &new_head, "AC5-A",
            );
        }

        // AC6: immediately subsequent `libra notes add` must succeed.
        assert_cli_success(
            &run_notes_iso(
                &["notes", "add", "-m", "after-a", &c3],
                &repo,
                &env_root,
                &[],
            ),
            "AC6 notes add after skipped phase 2",
        );
    }

    // --- Scenario B (AC3, AC4, AC5, AC6, AC8): concurrent `notes add` mutates baseline ---
    {
        let repo = tmp.path().join("repo-baseline-drift");
        let (c0, c2, c3, c1) = build_contention_repo(&repo, &env_root);
        #[cfg(feature = "storage-sqlite")]
        let snap_pre_amend = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap_pre_amend B"),
            )
        } else {
            None
        };

        let ready = tmp.path().join("b-pre-phase2.ready");
        let go = tmp.path().join("b-pre-phase2.go");
        let child = spawn_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "y"],
            &repo,
            &env_root,
            &[
                (
                    "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_READY_PATH",
                    ready.to_str().unwrap(),
                ),
                (
                    "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_GO_PATH",
                    go.to_str().unwrap(),
                ),
            ],
        );
        wait_for_file(&ready, "B pre-phase2").await;

        // Concurrent `libra notes add` adds `m3` to `c3` on the same `refs/notes/commits`.
        assert_cli_success(
            &run_notes_iso(&["notes", "add", "-m", "m3", &c3], &repo, &env_root, &[]),
            "concurrent notes add m3",
        );

        #[cfg(feature = "storage-sqlite")]
        let snap_sc = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap S_c"),
            )
        } else {
            None
        };

        fs::write(&go, "go").unwrap();
        let out = child.wait_with_output().expect("wait amend B");
        assert_cli_success(&out, "AC8 amend exits 0 despite baseline drift");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning: notes rewrite skipped"),
            "AC3: expected 'warning: notes rewrite skipped', got stderr:\n{stderr}"
        );

        let new_head = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_ne!(new_head, c1, "AC8: HEAD must point to amended commit");
        let subj = String::from_utf8_lossy(
            &run_notes_iso(&["log", "-1", "--format=%s"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            subj, "y",
            "AC8: HEAD must be the amend commit with message y"
        );

        // All existing + concurrent notes (`n1`, `m1`, `m2`, `m3`) preserved; new_head has none.
        for (oid, want) in [(&c0, "m1"), (&c2, "m2"), (&c3, "m3"), (&c1, "n1")] {
            assert_eq!(
                String::from_utf8_lossy(
                    &run_notes_iso(&["notes", "show", oid], &repo, &env_root, &[]).stdout
                ),
                want,
                "AC4: preserved note on {oid}"
            );
        }
        assert!(
            !run_notes_iso(&["notes", "show", &new_head], &repo, &env_root, &[])
                .status
                .success(),
            "AC4: new_head must not receive rewritten note after baseline drift"
        );

        #[cfg(feature = "storage-sqlite")]
        if let Some(sc) = snap_sc {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap_after B");
            super::snapshot::assert_snap_eq(
                &sc,
                &after,
                &super::snapshot::SnapCompareOptions::strict(),
            );
            if let Some(pre) = snap_pre_amend {
                assert_amend_oplog_only_changed_head_and_main(
                    &repo, &pre, &after, &new_head, "AC5-B",
                );
            }
        }

        // AC6: immediately subsequent `libra notes add` succeeds.
        assert_cli_success(
            &run_notes_iso(
                &["notes", "add", "-m", "after-b", &new_head],
                &repo,
                &env_root,
                &[],
            ),
            "AC6 notes add after baseline drift skip",
        );
    }

    // --- Scenario C (AC7, AC6): Phase 2 holds repository lease across baseline -> write ---
    {
        let repo = tmp.path().join("repo-held-lock");
        let (_c0, _c2, c3, _c1) = build_contention_repo(&repo, &env_root);

        let ready = tmp.path().join("c-post-baseline.ready");
        let go = tmp.path().join("c-post-baseline.go");
        let child = spawn_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "z"],
            &repo,
            &env_root,
            &[
                (
                    "LIBRA_TEST_NOTES_REWRITE_POST_BASELINE_READY_PATH",
                    ready.to_str().unwrap(),
                ),
                (
                    "LIBRA_TEST_NOTES_REWRITE_POST_BASELINE_GO_PATH",
                    go.to_str().unwrap(),
                ),
            ],
        );
        wait_for_file(&ready, "C post-baseline").await;

        // While Phase 2 holds repository+worktree leases, concurrent `libra notes add` must fail.
        let racing = run_notes_iso(
            &["notes", "add", "-m", "racing", &c3],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !racing.status.success(),
            "AC7: concurrent notes add during phase 2 critical section must fail"
        );
        let racing_stderr = String::from_utf8_lossy(&racing.stderr);
        assert!(
            racing_stderr.contains("operation scope lease is already held"),
            "AC7: expected 'operation scope lease is already held', got:\n{racing_stderr}"
        );

        fs::write(&go, "go").unwrap();
        let out = child.wait_with_output().expect("wait amend C");
        assert_cli_success(&out, "AC7 amend completes cleanly after unpause");

        let new_head = String::from_utf8_lossy(
            &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            String::from_utf8_lossy(
                &run_notes_iso(&["notes", "show", &new_head], &repo, &env_root, &[]).stdout
            ),
            "n1",
            "AC7: phase 2 successfully copied note n1"
        );

        // AC6: immediately subsequent `libra notes add` succeeds.
        assert_cli_success(
            &run_notes_iso(
                &["notes", "add", "-m", "after-c", &c3],
                &repo,
                &env_root,
                &[],
            ),
            "AC6 notes add after successful phase 2",
        );
    }
}

/// CS-22a AC1–AC6 (#767, #778): `prepare-commit-msg` hook receives Git-aligned
/// message-source precedence (`-m`/`-F` -> `message` over `--amend`,
/// `-t` -> `template`, `--amend` without message source -> `commit HEAD` with
/// literal `HEAD` instead of the parent commit OID).
#[cfg(unix)]
#[test]
fn commit_prepare_commit_msg_hook_args() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_notes_iso(&["init"], &repo, &env_root, &[]), "init");
    assert_cli_success(
        &run_notes_iso(
            &["config", "user.name", "Hook Tester"],
            &repo,
            &env_root,
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_notes_iso(
            &["config", "user.email", "hooks@example.com"],
            &repo,
            &env_root,
            &[],
        ),
        "user.email",
    );

    let args_log = repo.join("hook_args.txt");
    let hook_path = repo.join(".libra/hooks/prepare-commit-msg");
    fs::write(
        &hook_path,
        "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$#\" \"$2\" \"$3\" > \"$LIBRA_WORK_TREE/hook_args.txt\"\n",
    )
    .unwrap();
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

    // AC1: `libra commit -m x` -> $2 == "message"
    fs::write(repo.join("a.txt"), "1\n").unwrap();
    assert_cli_success(
        &run_notes_iso(&["add", "a.txt"], &repo, &env_root, &[]),
        "add a",
    );
    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "-m", "x"],
            &repo,
            &env_root,
            &[],
        ),
        "AC1 commit -m x",
    );
    assert_eq!(
        fs::read_to_string(&args_log).unwrap().trim(),
        "2|message|",
        "AC1: -m x must pass source 'message' with no third arg"
    );

    // AC2: `echo y | libra commit -F -` -> $2 == "message"
    fs::write(repo.join("a.txt"), "2\n").unwrap();
    assert_cli_success(
        &run_notes_iso(&["add", "a.txt"], &repo, &env_root, &[]),
        "add a2",
    );
    let home = env_root.join("home");
    let global_db = env_root.join("global.db");
    let system_db = env_root.join("system.db");
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(["commit", "--no-gpg-sign", "-F", "-"])
        .current_dir(&repo)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LIBRA_TEST", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("spawn commit -F -");
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"y\n")
            .expect("write stdin");
    }
    let ac2_out = child.wait_with_output().expect("wait commit -F -");
    assert_cli_success(&ac2_out, "AC2 commit -F -");
    assert_eq!(
        fs::read_to_string(&args_log).unwrap().trim(),
        "2|message|",
        "AC2: -F - must pass source 'message' with no third arg"
    );

    // AC3: `libra commit --amend -m z` -> $2 == "message" (message wins over --amend)
    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "-m", "z"],
            &repo,
            &env_root,
            &[],
        ),
        "AC3 commit --amend -m z",
    );
    assert_eq!(
        fs::read_to_string(&args_log).unwrap().trim(),
        "2|message|",
        "AC3: --amend -m z must pass source 'message' (not 'commit')"
    );

    // AC4: `libra commit -t <tmpl>` (editor modifies body) -> $2 == "template"
    fs::write(repo.join("a.txt"), "3\n").unwrap();
    assert_cli_success(
        &run_notes_iso(&["add", "a.txt"], &repo, &env_root, &[]),
        "add a3",
    );
    let tmpl = tmp.path().join("template.txt");
    fs::write(&tmpl, "template seed\n").unwrap();
    let editor = tmp.path().join("ed.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'edited template body\\n' > \"$1\"\n",
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "-t", tmpl.to_str().unwrap()],
            &repo,
            &env_root,
            &[("GIT_EDITOR", editor.to_str().unwrap())],
        ),
        "AC4 commit -t",
    );
    assert_eq!(
        fs::read_to_string(&args_log).unwrap().trim(),
        "2|template|",
        "AC4: -t <tmpl> must pass source 'template'"
    );

    // AC5 & AC6: `libra commit --amend --no-edit` -> $2 == "commit", $3 == "HEAD" (literal!)
    let head_before = String::from_utf8_lossy(
        &run_notes_iso(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_notes_iso(
            &["commit", "--no-gpg-sign", "--amend", "--no-edit"],
            &repo,
            &env_root,
            &[],
        ),
        "AC5-AC6 commit --amend --no-edit",
    );
    let ac56_raw = fs::read_to_string(&args_log).unwrap();
    assert_eq!(
        ac56_raw.trim(),
        "3|commit|HEAD",
        "AC5/AC6: --amend --no-edit must pass 'commit' and literal 'HEAD' (not parent OID {head_before})"
    );
}

// ===========================================================================
// CS-25a / CS-25i / CS-25e / CS-25b: Post-commit automatic maintenance
// ===========================================================================

mod commit_auto_maint_helpers {
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        process::{Child, Command, Output, Stdio},
        time::{Duration, Instant, SystemTime},
    };

    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::object::types::ObjectType,
    };
    use libra::utils::storage::{Storage, local::LocalStorage};
    use serde_json::Value;
    use tempfile::TempDir;

    const TWO_WEEKS_PLUS_SECS: u64 = 15 * 24 * 60 * 60;

    pub struct IsolatedAutoMaintEnv {
        pub _dir: TempDir,
        pub root: PathBuf,
    }

    impl IsolatedAutoMaintEnv {
        pub fn new() -> Self {
            let dir = TempDir::new().expect("create isolated auto-maint env");
            let root = dir.path().to_path_buf();
            fs::create_dir_all(root.join("home/.config")).expect("create isolated home");
            Self { _dir: dir, root }
        }
    }

    /// Build a direct `libra` child command with FX-BASE isolation and WITHOUT
    /// `LIBRA_NO_AUTO_MAINTENANCE` or `NEXTEST_RUN_ID` unless explicitly given
    /// in `extra_env`.
    pub fn build_direct_libra_command(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> Command {
        let home = env_root.join("home");
        let config_home = home.join(".config");
        let global_db = env_root.join("global.db");
        let system_db = env_root.join("system.db");
        let _ = fs::create_dir_all(&config_home);

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env_remove("LIBRA_NO_AUTO_MAINTENANCE")
            .env_remove("NEXTEST_RUN_ID")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_COMMITTER_NAME", "Commit Auto Maint")
            .env("LIBRA_COMMITTER_EMAIL", "commit-maint@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        crate::command::apply_windows_runtime_env(&mut cmd);
        if let Some(llvm_profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", llvm_profile);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        // Restore the private HOME last so no dynamic `extra_env` key can leak
        // the ambient host HOME/USERPROFILE into the launched child.
        cmd.env("HOME", &home).env("USERPROFILE", &home);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub fn run_direct(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> Output {
        build_direct_libra_command(args, cwd, env_root, extra_env)
            .output()
            .expect("execute direct libra command")
    }

    pub fn spawn_direct(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> Child {
        build_direct_libra_command(args, cwd, env_root, extra_env)
            .spawn()
            .expect("spawn direct libra command")
    }

    pub fn init_repo_with_identity(env_root: &Path) -> TempDir {
        let repo = TempDir::new().expect("create repo tempdir");
        let out = run_direct(
            &["init"],
            repo.path(),
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(
            out.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for (key, val) in [
            ("user.name", "Commit Auto Maint"),
            ("user.email", "commit-maint@example.com"),
        ] {
            let out = run_direct(
                &["config", key, val],
                repo.path(),
                env_root,
                &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
            );
            assert!(
                out.status.success(),
                "config {key} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        repo
    }

    pub fn set_config(repo: &Path, env_root: &Path, key: &str, value: &str) {
        let out = run_direct(
            &["config", key, value],
            repo,
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(
            out.status.success(),
            "config {key}={value} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn rev_parse_head(repo: &Path, env_root: &Path) -> String {
        let out = run_direct(
            &["rev-parse", "HEAD"],
            repo,
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(
            out.status.success(),
            "rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub fn head_subject(repo: &Path, env_root: &Path) -> String {
        let out = run_direct(
            &["log", "-1", "--format=%s"],
            repo,
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(
            out.status.success(),
            "log -1 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub fn read_trace2_events(path: &Path) -> Vec<Value> {
        let content = fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("failed to read trace2 file '{}': {e}", path.display()));
        content
            .lines()
            .enumerate()
            .map(|(idx, line)| {
                serde_json::from_str::<Value>(line).unwrap_or_else(|e| {
                    panic!(
                        "invalid JSONL on line {} of '{}': {e}\nline={line:?}",
                        idx + 1,
                        path.display()
                    )
                })
            })
            .collect()
    }

    pub fn maintenance_child_starts(events: &[Value]) -> Vec<&Value> {
        events
            .iter()
            .filter(|ev| {
                ev.get("event").and_then(Value::as_str) == Some("child_start")
                    && ev
                        .get("argv")
                        .and_then(Value::as_array)
                        .is_some_and(|argv| {
                            argv.iter()
                                .filter_map(Value::as_str)
                                .any(|arg| arg == "maintenance")
                        })
            })
            .collect()
    }

    pub fn child_start_argv_strings(event: &Value) -> Vec<String> {
        event
            .get("argv")
            .and_then(Value::as_array)
            .expect("child_start must carry argv array")
            .iter()
            .map(|v| {
                v.as_str()
                    .expect("child_start argv item must be string")
                    .to_string()
            })
            .collect()
    }

    pub fn matching_child_exit<'a>(events: &'a [Value], start: &Value) -> Option<&'a Value> {
        let sid = start.get("sid").and_then(Value::as_str)?;
        let child_id = start.get("child_id").and_then(Value::as_u64)?;
        events.iter().find(|ev| {
            ev.get("event").and_then(Value::as_str) == Some("child_exit")
                && ev.get("sid").and_then(Value::as_str) == Some(sid)
                && ev.get("child_id").and_then(Value::as_u64) == Some(child_id)
        })
    }

    pub fn loose_object_path(repo_root: &Path, oid: &str) -> PathBuf {
        repo_root
            .join(".libra")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..])
    }

    pub fn list_loose_object_map(repo_root: &Path) -> BTreeMap<String, PathBuf> {
        let objects_dir = repo_root.join(".libra").join("objects");
        let mut out = BTreeMap::new();
        let Ok(entries) = fs::read_dir(&objects_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if dir_name.len() != 2 || dir_name == "pack" || dir_name == "info" {
                continue;
            }
            if let Ok(subs) = fs::read_dir(&path) {
                for sub in subs.flatten() {
                    let sub_path = sub.path();
                    if sub_path.is_file()
                        && let Some(file_name) = sub_path.file_name().and_then(|n| n.to_str())
                    {
                        out.insert(format!("{dir_name}{file_name}"), sub_path);
                    }
                }
            }
        }
        out
    }

    fn set_file_mtime(path: &Path, mtime: SystemTime) {
        #[cfg(unix)]
        let orig_mode = {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(path)
                .expect("stat loose file for mtime")
                .permissions()
                .mode();
            if mode & 0o200 == 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o200))
                    .expect("make loose file temporarily writable");
            }
            mode
        };
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open loose file for set_modified");
        file.set_modified(mtime).expect("set loose file mtime");
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if orig_mode & 0o200 == 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(orig_mode))
                    .expect("restore original loose file mode");
            }
        }
    }

    pub struct OverThresholdFixture {
        pub repo: TempDir,
        pub aged_oids: Vec<String>,
    }

    /// Build a fresh repo with `total_loose` loose objects, of which `aged_count`
    /// have mtime backdated more than 2 weeks.
    pub async fn build_over_threshold_fixture(
        env_root: &Path,
        total_loose: usize,
        aged_count: usize,
        seed: &str,
    ) -> OverThresholdFixture {
        let repo = init_repo_with_identity(env_root);
        let existing = list_loose_object_map(repo.path()).len();
        assert!(
            total_loose >= existing + aged_count,
            "total_loose={total_loose} must accommodate existing={existing} + aged={aged_count}"
        );
        let to_create = total_loose - existing;
        let storage =
            LocalStorage::try_new(repo.path().join(".libra/objects")).expect("open LocalStorage");
        let aged_mtime = SystemTime::now() - Duration::from_secs(TWO_WEEKS_PLUS_SECS);
        let mut aged_oids = Vec::with_capacity(aged_count);
        for idx in 0..to_create {
            let payload = format!("commit-auto-maint-{seed}-{idx:04}\n").into_bytes();
            let oid =
                ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &payload)
                    .expect("hash fixture blob");
            let oid_hex = oid.to_string();
            storage
                .put(&oid, &payload, ObjectType::Blob)
                .await
                .expect("write loose fixture blob");
            let path = loose_object_path(repo.path(), &oid_hex);
            assert!(path.exists(), "written loose object must exist");
            if idx < aged_count {
                set_file_mtime(&path, aged_mtime);
                aged_oids.push(oid_hex);
            }
        }
        assert_eq!(
            list_loose_object_map(repo.path()).len(),
            total_loose,
            "fixture loose object count must match target"
        );
        OverThresholdFixture { repo, aged_oids }
    }

    use crate::command::maintenance_test::auto_maint_helpers::is_pid_alive;

    pub fn wait_for_pid_file(pid_path: &Path, timeout: Duration) -> u32 {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = fs::read_to_string(pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pause pid file '{}'",
                pid_path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn wait_for_pid_exit(pid: u32, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while is_pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for process {pid} to exit"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    pub fn wait_for_child_with_timeout(child: &mut Child, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if child
                .try_wait()
                .expect("poll child process status")
                .is_some()
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for child process to exit"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// RAII guard for `<p>` / `<p>.pid` pause hooks: ensures the pause file is
    /// removed and any paused maintenance worker finishes before tempdir drop.
    pub struct PauseGuard {
        pub pause_path: PathBuf,
        pub pid_path: PathBuf,
    }

    impl PauseGuard {
        pub fn new(dir: &Path, name: &str) -> Self {
            let pause_path = dir.join(name);
            let mut pid_os = pause_path.as_os_str().to_os_string();
            pid_os.push(".pid");
            let pid_path = PathBuf::from(pid_os);
            fs::write(&pause_path, b"paused\n").expect("create pause file");
            Self {
                pause_path,
                pid_path,
            }
        }

        pub fn release(&self) {
            let _ = fs::remove_file(&self.pause_path);
        }
    }

    impl Drop for PauseGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.pause_path);
            if let Ok(text) = fs::read_to_string(&self.pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                let deadline = Instant::now() + Duration::from_secs(10);
                while is_pid_alive(pid) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                #[cfg(unix)]
                if is_pid_alive(pid) {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
    }

    /// Backend-agnostic preview snapshot (V-6 FAIL-ATOMIC): verifies full
    /// SNAP ①–⑨ on SQLite repos AND verifies refs, index, loose/pack objects,
    /// and op-log bytes on both SQLite and pure-Redb repos.
    #[derive(Debug, PartialEq, Eq)]
    pub struct PortablePreviewSnap {
        pub head: String,
        pub refs_stdout: Vec<u8>,
        pub index_bytes: Option<Vec<u8>>,
        pub loose_files: BTreeMap<String, Vec<u8>>,
        pub pack_files: BTreeMap<String, Vec<u8>>,
        pub op_log_stdout: Vec<u8>,
    }

    pub struct PreviewSnap {
        #[cfg(feature = "storage-sqlite")]
        pub sqlite: Option<super::super::snapshot::RepoSnapshot>,
        pub portable: PortablePreviewSnap,
    }

    pub async fn capture_preview_snap(repo: &Path, env_root: &Path) -> PreviewSnap {
        #[cfg(feature = "storage-sqlite")]
        let sqlite = super::cs_capture_snap_if_sqlite(repo).await;

        let head = rev_parse_head(repo, env_root);
        let refs_out = run_direct(
            &["show-ref"],
            repo,
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(refs_out.status.success(), "show-ref failed");
        let op_out = run_direct(
            &["op", "log", "--json"],
            repo,
            env_root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert!(
            op_out.status.success(),
            "op log --json failed: {}",
            String::from_utf8_lossy(&op_out.stderr)
        );
        let index_bytes = fs::read(repo.join(".libra/index")).ok();
        let loose_files = list_loose_object_map(repo)
            .into_iter()
            .map(|(oid, path)| (oid, fs::read(path).expect("read loose file")))
            .collect();
        let mut pack_files = BTreeMap::new();
        let pack_dir = repo.join(".libra/objects/pack");
        if pack_dir.exists() {
            for entry in fs::read_dir(&pack_dir).expect("read pack dir").flatten() {
                let path = entry.path();
                if path.is_file() {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    pack_files.insert(name, fs::read(&path).expect("read pack file"));
                }
            }
        }
        PreviewSnap {
            #[cfg(feature = "storage-sqlite")]
            sqlite,
            portable: PortablePreviewSnap {
                head,
                refs_stdout: refs_out.stdout,
                index_bytes,
                loose_files,
                pack_files,
                op_log_stdout: op_out.stdout,
            },
        }
    }

    pub fn assert_preview_snap_eq(before: &PreviewSnap, after: &PreviewSnap, context: &str) {
        #[cfg(feature = "storage-sqlite")]
        if let (Some(b), Some(a)) = (&before.sqlite, &after.sqlite) {
            super::super::snapshot::assert_snap_eq(
                b,
                a,
                &super::super::snapshot::SnapCompareOptions::strict(),
            );
        }
        assert_eq!(
            before.portable, after.portable,
            "{context}: preview command must preserve repository state (SNAP-EQ)"
        );
    }
}

/// CS-25a AC1–AC8 (#759): `libra commit` spawns post-commit automatic
/// maintenance after releasing the shared maintenance lock, following Git's
/// `maintenance.auto` / `gc.auto` enable rules, synchronous foreground waiting
/// under `maintenance.autoDetach=false`, trace2 `child_start`/`child_exit`, and
/// non-propagation of maintenance child failures.
#[tokio::test]
async fn commit_auto_maintenance_trace2() {
    use std::time::Duration;

    use commit_auto_maint_helpers::*;

    let env = IsolatedAutoMaintEnv::new();
    let trace_dir = tempdir().expect("create trace dir");
    let pause_dir = tempdir().expect("create pause dir");

    // AC1: default config -> `libra commit --quiet --allow-empty -m 1` emits
    // `child_start` with exact argv `["git","maintenance","run","--auto","--quiet","--detach"]`.
    {
        let repo = init_repo_with_identity(&env.root);
        let trace = trace_dir.path().join("ac1.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "1"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC1 commit --quiet --allow-empty -m 1");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(
            starts.len(),
            1,
            "AC1 expected exactly one maintenance child_start, got: {events:?}"
        );
        assert_eq!(
            child_start_argv_strings(starts[0]),
            vec!["git", "maintenance", "run", "--auto", "--quiet", "--detach"],
            "AC1 child_start argv must match Git t7900"
        );
        let exit = matching_child_exit(&events, starts[0]).expect("AC1 matching child_exit");
        assert_eq!(exit["code"].as_i64(), Some(0), "AC1 child_exit code == 0");
    }

    // AC2: `maintenance.auto=false` -> trace contains NO `maintenance` `child_start`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "maintenance.auto", "false");
        let trace = trace_dir.path().join("ac2.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "1"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC2 commit with maintenance.auto=false");
        let events = read_trace2_events(&trace);
        assert!(
            maintenance_child_starts(&events).is_empty(),
            "AC2 maintenance.auto=false must not spawn maintenance: {events:?}"
        );
    }

    // AC3: `maintenance.auto` unset and `gc.auto=0` -> trace contains NO `maintenance` `child_start`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "gc.auto", "0");
        let trace = trace_dir.path().join("ac3.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "1"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC3 commit with gc.auto=0");
        let events = read_trace2_events(&trace);
        assert!(
            maintenance_child_starts(&events).is_empty(),
            "AC3 gc.auto=0 with unset maintenance.auto must not spawn maintenance: {events:?}"
        );
    }

    // AC4: `maintenance.auto=true` and `gc.auto=0` -> trace contains AC1's `child_start`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "maintenance.auto", "true");
        set_config(repo.path(), &env.root, "gc.auto", "0");
        let trace = trace_dir.path().join("ac4.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "1"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC4 commit with maintenance.auto=true gc.auto=0");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(
            starts.len(),
            1,
            "AC4 maintenance.auto=true must override gc.auto=0: {events:?}"
        );
        assert_eq!(
            child_start_argv_strings(starts[0]),
            vec!["git", "maintenance", "run", "--auto", "--quiet", "--detach"],
            "AC4 child_start argv must match AC1"
        );
    }

    // AC5 & AC6: Over-threshold repo (120 loose objects, 60 aged) with
    // `maintenance.autoDetach=false` and pause hook -> `commit` blocks until
    // pause file is removed, then returns 0 with all 60 aged objects packed.
    {
        let fixture = build_over_threshold_fixture(&env.root, 120, 60, "cs25a-fg").await;
        set_config(
            fixture.repo.path(),
            &env.root,
            "maintenance.autoDetach",
            "false",
        );
        let pause = PauseGuard::new(pause_dir.path(), "cs25a-ac5-pause");
        let pause_str = pause.pause_path.to_string_lossy().into_owned();

        let mut commit_child = spawn_direct(
            &["commit", "--allow-empty", "-m", "2"],
            fixture.repo.path(),
            &env.root,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause_str),
            ],
        );

        let _maint_pid = wait_for_pid_file(&pause.pid_path, Duration::from_secs(30));

        // AC5: while `<p>` exists after `<p>.pid` appeared, `commit` must still be running.
        assert!(
            commit_child
                .try_wait()
                .expect("poll commit child")
                .is_none(),
            "AC5: commit must wait synchronously for foreground maintenance when maintenance.autoDetach=false"
        );

        // AC6: release pause, wait for commit to finish (exit 0), verify all 60 aged objects packed.
        pause.release();
        wait_for_child_with_timeout(&mut commit_child, Duration::from_secs(30));
        let commit_out = commit_child
            .wait_with_output()
            .expect("collect commit output");
        assert_cli_success(&commit_out, "AC6 foreground auto-maintenance commit");
        for oid in &fixture.aged_oids {
            assert!(
                !loose_object_path(fixture.repo.path(), oid).exists(),
                "AC6: aged object {oid} must no longer exist as loose after foreground commit returns"
            );
        }
    }

    // AC7 & AC8: Forced maintenance failure (`LIBRA_TEST_MAINTENANCE_FORCE_FAIL=1`)
    // emits non-zero `child_exit` for the maintenance `child_id`, while `commit`
    // still exits 0 and advances HEAD.
    {
        let repo = init_repo_with_identity(&env.root);
        let seed_out = run_direct(
            &["commit", "--allow-empty", "-m", "seed"],
            repo.path(),
            &env.root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert_cli_success(&seed_out, "seed commit for AC7/AC8");
        let head_before = rev_parse_head(repo.path(), &env.root);
        set_config(repo.path(), &env.root, "maintenance.autoDetach", "false");

        let trace = trace_dir.path().join("ac78.jsonl");
        let out = run_direct(
            &["commit", "--allow-empty", "-m", "4"],
            repo.path(),
            &env.root,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_MAINTENANCE_FORCE_FAIL", "1"),
                ("GIT_TRACE2_EVENT", trace.to_str().unwrap()),
            ],
        );

        // AC8: commit exits 0 and HEAD points to the newly created commit.
        assert_cli_success(&out, "AC8 commit must succeed despite maintenance failure");
        let head_after = rev_parse_head(repo.path(), &env.root);
        assert_ne!(
            head_after, head_before,
            "AC8: HEAD must advance to new commit"
        );
        assert_eq!(
            head_subject(repo.path(), &env.root),
            "4",
            "AC8: HEAD must point to commit '4'"
        );

        // AC7: trace has matching `child_exit` with non-zero `code`.
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(
            starts.len(),
            1,
            "AC7 expected maintenance child_start, got: {events:?}"
        );
        let exit = matching_child_exit(&events, starts[0])
            .expect("AC7 matching child_exit event must exist");
        let code = exit["code"]
            .as_i64()
            .expect("AC7 child_exit must carry integer code");
        assert_ne!(
            code, 0,
            "AC7 maintenance child_exit code must be non-zero under LIBRA_TEST_MAINTENANCE_FORCE_FAIL=1: {exit}"
        );
    }
}

/// CS-25i AC1–AC6 (#759): default detached auto-maintenance returns immediately
/// without waiting for the detached background worker, and spawn failure emits
/// `child_start` + `child_exit` with `code: -1` while `commit` still exits 0
/// with HEAD pointing to the new commit.
#[tokio::test]
async fn commit_auto_maintenance_detach_and_spawn_failure() {
    use std::time::Duration;

    use commit_auto_maint_helpers::*;

    let env = IsolatedAutoMaintEnv::new();
    let trace_dir = tempdir().expect("create trace dir");
    let pause_dir = tempdir().expect("create pause dir");

    // AC1–AC3: Default detach (`maintenance.autoDetach` & `gc.autoDetach` unset)
    // on an over-threshold repo (120 loose objects, 60 aged).
    {
        let fixture = build_over_threshold_fixture(&env.root, 120, 60, "cs25i-detach").await;
        let pause = PauseGuard::new(pause_dir.path(), "cs25i-ac1-pause");
        let pause_str = pause.pause_path.to_string_lossy().into_owned();

        let mut commit_child = spawn_direct(
            &["commit", "--allow-empty", "-m", "d"],
            fixture.repo.path(),
            &env.root,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause_str),
            ],
        );

        // AC1: `commit` returns with exit code 0 while `<p>` still exists.
        wait_for_child_with_timeout(&mut commit_child, Duration::from_secs(30));
        let commit_out = commit_child
            .wait_with_output()
            .expect("collect detached commit output");
        assert_cli_success(
            &commit_out,
            "AC1 detached commit must return 0 without deleting pause file",
        );

        // AC2: once `<p>.pid` appears, all 60 aged objects are still loose.
        let worker_pid = wait_for_pid_file(&pause.pid_path, Duration::from_secs(30));
        for oid in &fixture.aged_oids {
            assert!(
                loose_object_path(fixture.repo.path(), oid).exists(),
                "AC2: aged object {oid} must still be loose while detached maintenance worker is paused"
            );
        }

        // AC3: delete `<p>` and wait for detached worker to exit -> all 60 aged objects packed.
        pause.release();
        wait_for_pid_exit(worker_pid, Duration::from_secs(30));
        for oid in &fixture.aged_oids {
            assert!(
                !loose_object_path(fixture.repo.path(), oid).exists(),
                "AC3: aged object {oid} must no longer be loose after detached maintenance worker exits"
            );
        }
    }

    // AC4–AC6: Spawn failure via `LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM` under
    // `LIBRA_TEST=1` does not fail `commit` and records `child_start` +
    // matching `child_exit` with `code: -1`.
    {
        let repo = init_repo_with_identity(&env.root);
        let seed_out = run_direct(
            &["commit", "--allow-empty", "-m", "seed"],
            repo.path(),
            &env.root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert_cli_success(&seed_out, "seed commit for AC4-AC6");
        let head_before = rev_parse_head(repo.path(), &env.root);

        let missing_program = trace_dir.path().join("definitely-nonexistent-maint-binary");
        assert!(!missing_program.exists());
        let trace = trace_dir.path().join("spawn-fail.jsonl");

        let out = run_direct(
            &["commit", "--allow-empty", "-m", "s"],
            repo.path(),
            &env.root,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM",
                    missing_program.to_str().unwrap(),
                ),
                ("GIT_TRACE2_EVENT", trace.to_str().unwrap()),
            ],
        );

        // AC4: commit exits 0 and HEAD points to the new commit.
        assert_cli_success(&out, "AC4 commit must exit 0 when maintenance spawn fails");
        let head_after = rev_parse_head(repo.path(), &env.root);
        assert_ne!(
            head_after, head_before,
            "AC4: HEAD must advance on spawn failure"
        );
        assert_eq!(
            head_subject(repo.path(), &env.root),
            "s",
            "AC4: HEAD must point to commit 's'"
        );

        // AC5: trace contains `child_start` for `maintenance`.
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(
            starts.len(),
            1,
            "AC5 spawn failure trace must contain maintenance child_start: {events:?}"
        );

        // AC6: matching `child_exit` has `code == -1`.
        let exit = matching_child_exit(&events, starts[0])
            .expect("AC6 matching child_exit event must exist on spawn failure");
        assert_eq!(
            exit["code"].as_i64(),
            Some(-1),
            "AC6 spawn failure child_exit code must be -1: {exit}"
        );

        // Production safety: without `LIBRA_TEST=1`, `LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM`
        // is ignored and real maintenance runs with exit code 0.
        let prod_trace = trace_dir.path().join("spawn-prod-ignores-hook.jsonl");
        let prod_out = run_direct(
            &["commit", "--allow-empty", "-m", "prod-check"],
            repo.path(),
            &env.root,
            &[
                (
                    "LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM",
                    missing_program.to_str().unwrap(),
                ),
                ("GIT_TRACE2_EVENT", prod_trace.to_str().unwrap()),
            ],
        );
        assert_cli_success(&prod_out, "production commit ignores spawn hook");
        let prod_events = read_trace2_events(&prod_trace);
        let prod_starts = maintenance_child_starts(&prod_events);
        assert_eq!(prod_starts.len(), 1);
        let prod_exit = matching_child_exit(&prod_events, prod_starts[0]).expect("prod child_exit");
        assert_eq!(
            prod_exit["code"].as_i64(),
            Some(0),
            "without LIBRA_TEST=1, spawn program hook must be ignored"
        );
    }
}

/// CS-25e AC1–AC4 (#759): post-commit auto-maintenance argument mapping for
/// `--no-quiet` and `maintenance.autoDetach` -> `gc.autoDetach` fallback.
#[tokio::test]
async fn commit_auto_maintenance_autodetach_fallback() {
    use commit_auto_maint_helpers::*;

    let env = IsolatedAutoMaintEnv::new();
    let trace_dir = tempdir().expect("create trace dir");

    // AC1: `maintenance.autoDetach` unset & `gc.autoDetach=false` -> last argv item is `--no-detach`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "gc.autoDetach", "false");
        let trace = trace_dir.path().join("ac1.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "a"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC1 gc.autoDetach=false");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(starts.len(), 1, "AC1 expected maintenance child_start");
        let argv = child_start_argv_strings(starts[0]);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("--no-detach"),
            "AC1 last argv item must be --no-detach: {argv:?}"
        );
        assert_eq!(
            argv,
            vec![
                "git",
                "maintenance",
                "run",
                "--auto",
                "--quiet",
                "--no-detach"
            ]
        );
    }

    // AC2: `maintenance.autoDetach=false` & `gc.autoDetach=true` -> last argv item is `--no-detach`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "maintenance.autoDetach", "false");
        set_config(repo.path(), &env.root, "gc.autoDetach", "true");
        let trace = trace_dir.path().join("ac2.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "a2"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC2 maintenance.autoDetach=false wins");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(starts.len(), 1, "AC2 expected maintenance child_start");
        let argv = child_start_argv_strings(starts[0]);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("--no-detach"),
            "AC2 last argv item must be --no-detach: {argv:?}"
        );
    }

    // AC3: `maintenance.autoDetach=true` & `gc.autoDetach=false` -> last argv item is `--detach`.
    {
        let repo = init_repo_with_identity(&env.root);
        set_config(repo.path(), &env.root, "maintenance.autoDetach", "true");
        set_config(repo.path(), &env.root, "gc.autoDetach", "false");
        let trace = trace_dir.path().join("ac3.jsonl");
        let out = run_direct(
            &["commit", "--quiet", "--allow-empty", "-m", "a3"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC3 maintenance.autoDetach=true wins");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(starts.len(), 1, "AC3 expected maintenance child_start");
        let argv = child_start_argv_strings(starts[0]);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("--detach"),
            "AC3 last argv item must be --detach: {argv:?}"
        );
    }

    // AC4: `commit` without `--quiet` -> `child_start` argv contains `--no-quiet`.
    {
        let repo = init_repo_with_identity(&env.root);
        let trace = trace_dir.path().join("ac4.jsonl");
        let out = run_direct(
            &["commit", "--allow-empty", "-m", "b"],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, "AC4 commit without --quiet");
        let events = read_trace2_events(&trace);
        let starts = maintenance_child_starts(&events);
        assert_eq!(starts.len(), 1, "AC4 expected maintenance child_start");
        let argv = child_start_argv_strings(starts[0]);
        assert!(
            argv.iter().any(|a| a == "--no-quiet"),
            "AC4 argv must contain --no-quiet: {argv:?}"
        );
        assert_eq!(
            argv,
            vec![
                "git",
                "maintenance",
                "run",
                "--auto",
                "--no-quiet",
                "--detach"
            ]
        );
    }
}

/// CS-25b AC1–AC7 (#759) + V-6 SNAP-EQ: post-commit auto-maintenance is
/// suppressed by `LIBRA_NO_AUTO_MAINTENANCE=1`, `NEXTEST_RUN_ID`, and all
/// preview modes (`--dry-run`, `--porcelain`, `--short`, `--long`).
#[tokio::test]
async fn commit_auto_maintenance_isolation() {
    use commit_auto_maint_helpers::*;

    let env = IsolatedAutoMaintEnv::new();
    let repo = init_repo_with_identity(&env.root);
    let trace_dir = tempdir().expect("create trace dir");

    let stage_file = |name: &str, body: &str| {
        fs::write(repo.path().join(name), body).expect("write fixture file");
        let add_out = run_direct(
            &["add", name],
            repo.path(),
            &env.root,
            &[("LIBRA_NO_AUTO_MAINTENANCE", "1")],
        );
        assert_cli_success(&add_out, &format!("add {name}"));
    };

    // AC1: Only `LIBRA_NO_AUTO_MAINTENANCE=1` set -> NO maintenance `child_start`.
    stage_file("ac1.txt", "ac1\n");
    let trace1 = trace_dir.path().join("ac1.jsonl");
    let out1 = run_direct(
        &["commit", "--no-verify", "-m", "x"],
        repo.path(),
        &env.root,
        &[
            ("LIBRA_NO_AUTO_MAINTENANCE", "1"),
            ("GIT_TRACE2_EVENT", trace1.to_str().unwrap()),
        ],
    );
    assert_cli_success(&out1, "AC1 commit with LIBRA_NO_AUTO_MAINTENANCE=1");
    let events1 = read_trace2_events(&trace1);
    assert!(
        maintenance_child_starts(&events1).is_empty(),
        "AC1 LIBRA_NO_AUTO_MAINTENANCE=1 must suppress maintenance: {events1:?}"
    );

    // AC2: Only `NEXTEST_RUN_ID` set -> NO maintenance `child_start`.
    stage_file("ac2.txt", "ac2\n");
    let trace2 = trace_dir.path().join("ac2.jsonl");
    let out2 = run_direct(
        &["commit", "--no-verify", "-m", "y"],
        repo.path(),
        &env.root,
        &[
            ("NEXTEST_RUN_ID", "test-nextest-run-id"),
            ("GIT_TRACE2_EVENT", trace2.to_str().unwrap()),
        ],
    );
    assert_cli_success(&out2, "AC2 commit with NEXTEST_RUN_ID");
    let events2 = read_trace2_events(&trace2);
    assert!(
        maintenance_child_starts(&events2).is_empty(),
        "AC2 NEXTEST_RUN_ID must suppress maintenance: {events2:?}"
    );

    // AC3: Neither set -> maintenance `child_start` IS present (control).
    stage_file("ac3.txt", "ac3\n");
    let trace3 = trace_dir.path().join("ac3.jsonl");
    let out3 = run_direct(
        &["commit", "--no-verify", "-m", "z"],
        repo.path(),
        &env.root,
        &[("GIT_TRACE2_EVENT", trace3.to_str().unwrap())],
    );
    assert_cli_success(&out3, "AC3 control commit without suppression vars");
    let events3 = read_trace2_events(&trace3);
    assert_eq!(
        maintenance_child_starts(&events3).len(),
        1,
        "AC3 control commit must spawn maintenance: {events3:?}"
    );

    // AC4–AC7: Stage a change and run each preview mode without suppression vars;
    // every preview mode must emit NO maintenance `child_start` AND preserve SNAP-EQ (V-6).
    stage_file("preview.txt", "preview content\n");
    for (label, flag) in [
        ("AC4 --dry-run", "--dry-run"),
        ("AC5 --porcelain", "--porcelain"),
        ("AC6 --short", "--short"),
        ("AC7 --long", "--long"),
    ] {
        let snap_before = capture_preview_snap(repo.path(), &env.root).await;
        let trace = trace_dir
            .path()
            .join(format!("preview-{}.jsonl", flag.trim_start_matches('-')));
        let out = run_direct(
            &["commit", flag],
            repo.path(),
            &env.root,
            &[("GIT_TRACE2_EVENT", trace.to_str().unwrap())],
        );
        assert_cli_success(&out, label);
        let events = read_trace2_events(&trace);
        assert!(
            maintenance_child_starts(&events).is_empty(),
            "{label} must not spawn maintenance: {events:?}"
        );
        let snap_after = capture_preview_snap(repo.path(), &env.root).await;
        assert_preview_snap_eq(&snap_before, &snap_after, label);
    }
}

/// CS-25b AC8 (#759): commits spawned through the shared `base_libra_command`
/// test harness suppress auto-maintenance even when `NEXTEST_RUN_ID` is
/// explicitly removed (simulating standalone `cargo test`).
#[test]
fn commit_auto_maintenance_isolation_harness_without_nextest() {
    use commit_auto_maint_helpers::*;

    let repo = tempdir().expect("create repo tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("w.txt"), "harness\n").expect("write w.txt");
    assert_cli_success(
        &run_libra_command(&["add", "w.txt"], repo.path()),
        "add w.txt",
    );

    let trace_dir = tempdir().expect("create trace dir");
    let trace_path = trace_dir.path().join("harness-ac8.jsonl");

    // Caller explicitly removes `NEXTEST_RUN_ID` and does NOT set
    // `LIBRA_NO_AUTO_MAINTENANCE`; suppression must come from `base_libra_command`.
    let mut cmd = base_libra_command(&["commit", "--no-verify", "-m", "w"], repo.path());
    cmd.env_remove("NEXTEST_RUN_ID")
        .env("GIT_TRACE2_EVENT", trace_path.to_str().unwrap());
    let output = cmd.output().expect("execute commit via base_libra_command");
    assert_cli_success(&output, "AC8 commit via base_libra_command");

    let events = read_trace2_events(&trace_path);
    assert!(
        events
            .iter()
            .any(|ev| ev["event"] == "cmd_name" && ev["name"] == "commit"),
        "AC8 trace must contain cmd_name=commit: {events:?}"
    );
    assert!(
        maintenance_child_starts(&events).is_empty(),
        "AC8 base_libra_command must inject LIBRA_NO_AUTO_MAINTENANCE=1 to suppress maintenance: {events:?}"
    );
}

/// CSN-01 AC4 (#673 / `t5003-archive-zip.sh` #21/#22/#44/#54, `TC-0123/0125/0126/0140`):
/// timezone-less `GIT_COMMITTER_DATE="2005-05-27 22:00"` commit setup followed by
/// `archive --format=zip --output=d2.zip HEAD`, `core.bigfilethreshold=1` large-file zip,
/// `--add-file=untracked`, and `--output=d3.zip` format inference matching `d.zip` byte-for-byte.
#[test]
fn date_t5003_archive_zip_sequence_tc0123_0125_0126_0140() {
    let repo = tempdir().expect("create repo tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("a/bin")).expect("mkdir a/bin");
    fs::write(p.join("a/a"), "simple textfile\n").expect("write a/a");
    fs::write(p.join("a/bin/sh"), "hello\n").expect("write a/bin/sh");
    fs::write(p.join("untracked"), "extra file content\n").expect("write untracked");

    assert_cli_success(&run_libra_command(&["add", "a"], p), "add a");
    let env = [
        ("TZ", "UTC"),
        ("GIT_AUTHOR_DATE", "2005-05-27 22:00"),
        ("GIT_COMMITTER_DATE", "2005-05-27 22:00"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "initial", "--no-verify"], p, &env),
        "commit with timezone-less GIT_COMMITTER_DATE",
    );

    // Baseline zip written to stdout (`d.zip`) and via `--output=d2.zip` (`TC-0123`).
    let d_zip = run_libra_command(&["archive", "--format=zip", "HEAD"], p);
    assert_cli_success(&d_zip, "archive --format=zip HEAD");
    assert!(
        d_zip.stdout.starts_with(b"PK\x03\x04"),
        "zip output must start with PK local header"
    );
    fs::write(p.join("d.zip"), &d_zip.stdout).expect("write d.zip");

    assert_cli_success(
        &run_libra_command(&["archive", "--format=zip", "--output=d2.zip", "HEAD"], p),
        "archive --format=zip --output=d2.zip HEAD",
    );
    assert_eq!(
        fs::read(p.join("d2.zip")).expect("read d2.zip"),
        d_zip.stdout,
        "d2.zip must match d.zip byte-for-byte"
    );

    // Format inference from `.zip` extension (`TC-0140`): `--output=d3.zip` matches `d.zip`.
    assert_cli_success(
        &run_libra_command(&["archive", "--output=d3.zip", "HEAD"], p),
        "archive --output=d3.zip HEAD (format inference)",
    );
    assert_eq!(
        fs::read(p.join("d3.zip")).expect("read d3.zip"),
        d_zip.stdout,
        "d3.zip inferred format must match d.zip byte-for-byte"
    );

    // `core.bigfilethreshold=1` large-file zip path (`TC-0125`).
    let big_zip = run_libra_command(
        &[
            "-c",
            "core.bigfilethreshold=1",
            "archive",
            "--format=zip",
            "--output=big.zip",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(
        &big_zip,
        "archive --format=zip with core.bigfilethreshold=1",
    );
    let big_bytes = fs::read(p.join("big.zip")).expect("read big.zip");
    assert!(
        big_bytes.starts_with(b"PK\x03\x04"),
        "big.zip must be a valid zip archive"
    );

    // `--add-file=untracked` (`TC-0126`).
    let add_file_zip = run_libra_command(
        &[
            "archive",
            "--format=zip",
            "--add-file=untracked",
            "--output=with_untracked.zip",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&add_file_zip, "archive --format=zip --add-file=untracked");
    let with_untracked_bytes = fs::read(p.join("with_untracked.zip")).expect("read zip");
    assert!(
        with_untracked_bytes.starts_with(b"PK\x03\x04"),
        "with_untracked.zip must be a valid zip archive"
    );
    assert!(
        with_untracked_bytes
            .windows(b"untracked".len())
            .any(|w| w == b"untracked"),
        "with_untracked.zip must include the added untracked filename"
    );
}

/// CSN-06 (#767 / `t7505-prepare-commit-msg-hook.sh`): `.git/hooks/prepare-commit-msg`,
/// `core.hooksPath` (relative, absolute, tilde, empty), `GIT_EDITOR` visibility (`:` vs
/// resolved editor), atomic `mv "$1.tmp" "$1"` rewrite inside sandbox, and `--no-verify`
/// still invoking `prepare-commit-msg` (while `LIBRA_NO_HOOKS=1` disables all hooks).
#[cfg(unix)]
#[test]
fn commit_prepare_commit_msg_git_hooks_path_editor_and_no_verify_t7505() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("create repo tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("base.txt"), "base\n").expect("write base.txt");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base commit", "--no-verify"], p),
        "commit base",
    );
    let base_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Install `.git/hooks/prepare-commit-msg` (compatibility fallback when absent in `.libra/hooks`)
    // that uses atomic `mv "$1.tmp" "$1"` and records `$2`, `$3`, and `$GIT_EDITOR`.
    let git_hooks_dir = p.join(".git/hooks");
    fs::create_dir_all(&git_hooks_dir).expect("mkdir .git/hooks");
    let hook_path = git_hooks_dir.join("prepare-commit-msg");
    fs::write(
        &hook_path,
        "#!/bin/sh\n\
         printf 'src=%s sha=%s ed=%s\\n' \"$2\" \"$3\" \"$GIT_EDITOR\" >> \"$LIBRA_WORK_TREE/prepare.log\"\n\
         { printf 'HOOK(%s,%s,%s): ' \"$2\" \"$3\" \"$GIT_EDITOR\"; cat \"$1\"; } > \"$1.tmp\"\n\
         mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write .git/hooks/prepare-commit-msg");
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod hook");

    let editor_script = p.join("noop-editor.sh");
    fs::write(&editor_script, "#!/bin/sh\nexit 0\n").expect("write editor");
    fs::set_permissions(&editor_script, fs::Permissions::from_mode(0o755)).expect("chmod editor");
    let editor_str = editor_script.to_str().expect("utf8 editor").to_string();

    // 1. `-F <file>` (`TC-0788`): source=`message`, GIT_EDITOR=`:`
    let msg_file = p.join("msg.txt");
    fs::write(&msg_file, "from file\n").expect("write msg.txt");
    fs::write(p.join("f1.txt"), "1\n").expect("write f1");
    assert_cli_success(&run_libra_command(&["add", "f1.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-F", msg_file.to_str().expect("utf8")],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -F",
    );
    let m1 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m1, "HOOK(message,,:): from file");

    // 2. `-e -F <file>` (`TC-0789`): source=`message`, GIT_EDITOR=resolved editor
    fs::write(p.join("f2.txt"), "2\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-e", "-F", msg_file.to_str().expect("utf8")],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -e -F",
    );
    let m2 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m2, format!("HOOK(message,,{editor_str}): from file"));

    // 3. `-m` (`TC-0901`) and `-e -m` (`TC-0902`)
    fs::write(p.join("f3.txt"), "3\n").expect("write f3");
    assert_cli_success(&run_libra_command(&["add", "f3.txt"], p), "add f3");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "inline"],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -m",
    );
    let m3 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m3, "HOOK(message,,:): inline");

    fs::write(p.join("f4.txt"), "4\n").expect("write f4");
    assert_cli_success(&run_libra_command(&["add", "f4.txt"], p), "add f4");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-e", "-m", "inline-edit"],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -e -m",
    );
    let m4 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m4, format!("HOOK(message,,{editor_str}): inline-edit"));

    // 4. `-c <commit>` (`TC-0945`) and `-C <commit>` (`TC-0955`) and `--amend` (`TC-1027`)
    fs::write(p.join("f5.txt"), "5\n").expect("write f5");
    assert_cli_success(&run_libra_command(&["add", "f5.txt"], p), "add f5");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-c", &base_oid],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -c",
    );
    let m5 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(
        m5,
        format!("HOOK(commit,{base_oid},{editor_str}): base commit")
    );

    fs::write(p.join("f6.txt"), "6\n").expect("write f6");
    assert_cli_success(&run_libra_command(&["add", "f6.txt"], p), "add f6");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-C", &base_oid],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit -C",
    );
    let m6 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m6, format!("HOOK(commit,{base_oid},:): base commit"));

    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--amend", "--no-edit"],
            p,
            &[("GIT_EDITOR", &editor_str)],
        ),
        "commit --amend --no-edit",
    );
    let m7 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert!(
        m7.starts_with("HOOK(commit,HEAD,:): "),
        "amend hook must receive commit + HEAD + GIT_EDITOR=:, got: {m7}"
    );

    // 5. Failing `prepare-commit-msg` aborts commit EVEN WITH `--no-verify` (`TC-0946` & `TC-0947`).
    fs::write(&hook_path, "#!/bin/sh\nexit 17\n").expect("write failing hook");
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod failing hook");
    let head_before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    fs::write(p.join("f7.txt"), "7\n").expect("write f7");
    assert_cli_success(&run_libra_command(&["add", "f7.txt"], p), "add f7");

    let fail_normal = run_libra_command_with_env(
        &["commit", "-c", &base_oid],
        p,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        !fail_normal.status.success(),
        "failing hook must abort commit"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        head_before
    );

    let fail_no_verify = run_libra_command_with_env(
        &["commit", "--no-verify", "-c", &base_oid],
        p,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        !fail_no_verify.status.success(),
        "TC-0947: --no-verify must still invoke prepare-commit-msg and abort on failure"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        head_before
    );

    // 6. `core.hooksPath` overrides `.git/hooks` and `.libra/hooks` (relative, `-c`, and empty).
    let custom_hooks = p.join("custom-hooks");
    fs::create_dir_all(&custom_hooks).expect("mkdir custom-hooks");
    let custom_hook = custom_hooks.join("prepare-commit-msg");
    fs::write(
        &custom_hook,
        "#!/bin/sh\nprintf 'FROM_HOOKS_PATH\\n' > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write custom hook");
    fs::set_permissions(&custom_hook, fs::Permissions::from_mode(0o755))
        .expect("chmod custom hook");

    assert_cli_success(
        &run_libra_command(
            &["-c", "core.hooksPath=custom-hooks", "commit", "-m", "orig"],
            p,
        ),
        "commit with -c core.hooksPath=custom-hooks",
    );
    let m8 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m8, "FROM_HOOKS_PATH");

    // Empty `core.hooksPath=""` disables hooks without falling back to failing `.git/hooks`.
    assert_cli_success(
        &run_libra_command(
            &[
                "-c",
                "core.hooksPath=",
                "commit",
                "--allow-empty",
                "-m",
                "disabled-by-empty-hooks-path",
            ],
            p,
        ),
        "commit with empty core.hooksPath",
    );
    let m9 = String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(m9, "disabled-by-empty-hooks-path");
}

/// RBT-02 AC1 (TC-0796 / TC-0969): `libra commit -a` and `--reset-author`
/// respect an explicit `update-ref CHERRY_PICK_HEAD <oid>` plus `MERGE_MSG`,
/// preserving the picked commit's author by default, resetting it under
/// `--reset-author`, and cleaning up `CHERRY_PICK_HEAD` and `MERGE_MSG` on commit.
#[test]
fn rbt02_commit_respects_update_ref_cherry_pick_head_and_merge_msg_tc0796_tc0969() {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Current User"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "cur@example.com"], p),
        "user.email",
    );
    fs::write(p.join("f.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "orig picked commit", "--no-verify"],
            p,
            &[
                ("GIT_AUTHOR_NAME", "Orig Author"),
                ("GIT_AUTHOR_EMAIL", "orig@example.com"),
            ],
        ),
        "initial commit with custom author",
    );
    let orig_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // 1. `update-ref CHERRY_PICK_HEAD` + `MERGE_MSG` + `commit -a --no-edit`:
    //    preserves `Orig Author` and uses `MERGE_MSG`, then cleans up both.
    fs::write(p.join("f.txt"), "v2\n").expect("write v2");
    assert_cli_success(
        &run_libra_command(&["update-ref", "CHERRY_PICK_HEAD", &orig_oid], p),
        "update-ref CHERRY_PICK_HEAD",
    );
    fs::write(p.join(".libra/MERGE_MSG"), "custom merge msg\n").expect("write MERGE_MSG");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "--no-edit", "--no-verify"], p),
        "commit -a --no-edit with CHERRY_PICK_HEAD + MERGE_MSG",
    );
    let log1 = String::from_utf8_lossy(
        &run_libra_command(&["log", "-1", "--format=%an <%ae> | %s"], p).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(log1, "Orig Author <orig@example.com> | custom merge msg");
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "CHERRY_PICK_HEAD"], p)
            .status
            .success(),
        "CHERRY_PICK_HEAD must be removed after commit"
    );
    assert!(
        !p.join(".libra/MERGE_MSG").exists(),
        "MERGE_MSG must be removed after commit"
    );

    // 2. `update-ref CHERRY_PICK_HEAD` + `MERGE_MSG` + `commit -a --reset-author --no-edit`:
    //    resets author to `Current User`.
    fs::write(p.join("f.txt"), "v3\n").expect("write v3");
    assert_cli_success(
        &run_libra_command(&["update-ref", "CHERRY_PICK_HEAD", &orig_oid], p),
        "update-ref CHERRY_PICK_HEAD #2",
    );
    fs::write(p.join(".libra/MERGE_MSG"), "reset author msg\n").expect("write MERGE_MSG #2");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-a", "--reset-author", "--no-edit", "--no-verify"],
            p,
        ),
        "commit -a --reset-author --no-edit with CHERRY_PICK_HEAD",
    );
    let log2 = String::from_utf8_lossy(
        &run_libra_command(&["log", "-1", "--format=%an <%ae> | %s"], p).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(log2, "Current User <cur@example.com> | reset author msg");
}

/// SAA-05 AC2 (`t7512#42` / TC-2807, `DEFER-SA-21`): when `libra revert old new`
/// stops on a conflict, `GIT_EDITOR=true libra commit -a` and `libra commit --no-edit`
/// receive the default revert message (honoring `--signoff` and `--reference`),
/// conclude/advance the stopped revert, and clean up `MERGE_MSG`.
#[test]
fn saa05_revert_conflict_commit_a_default_message_t7512_42() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("a.txt"), "L1\nbase\nL3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    fs::write(p.join("a.txt"), "L1\nold-change\nL3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "old commit", "--no-verify"], p),
        "commit old",
    );
    let old_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("b.txt"), "new-file\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add new");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new commit", "--no-verify"], p),
        "commit new",
    );
    let new_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("a.txt"), "L1\nhead-diverge\nL3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add diverge");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "diverge", "--no-verify"], p),
        "commit diverge",
    );

    // 1. Multi-commit `revert old new` stops on conflict in `a.txt` with `MERGE_MSG`.
    let conflict = run_libra_command(&["revert", "--no-edit", &old_oid, &new_oid], p);
    assert!(!conflict.status.success(), "revert old new must conflict");
    assert!(p.join(".libra/MERGE_MSG").exists(), "MERGE_MSG written");

    fs::write(p.join("a.txt"), "L1\nresolved\nL3\n").unwrap();
    let commit_out = run_libra_command_with_env(
        &["commit", "-a", "--no-verify"],
        p,
        &[("GIT_EDITOR", "true")],
    );
    assert_cli_success(
        &commit_out,
        "GIT_EDITOR=true commit -a after revert conflict",
    );
    let msg = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert_eq!(
        msg,
        format!("Revert \"old commit\"\n\nThis reverts commit {old_oid}.\n"),
        "commit -a must receive default revert message with # Conflicts stripped"
    );
    assert!(
        !p.join(".libra/MERGE_MSG").exists(),
        "MERGE_MSG must be cleared after commit -a"
    );
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "remaining `new` commit keeps revert-state.json with stop_concluded=true"
    );

    // Continuing now drains `new_oid` cleanly.
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "revert --continue drains remaining new commit",
    );
    assert!(!p.join("b.txt").exists(), "new commit reverted");
    assert!(!p.join(".libra/revert-state.json").exists());

    // 2. Single-commit `revert --reference --signoff` conflict -> `GIT_EDITOR=true commit -a`
    //    preserves both `--reference` and `--signoff` and clears `revert-state.json` + `MERGE_MSG`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~2"], p),
        "reset back to diverge",
    );
    let conflict2 = run_libra_command(
        &["revert", "--reference", "--signoff", "--no-edit", &old_oid],
        p,
    );
    assert!(!conflict2.status.success(), "revert --reference conflicts");
    fs::write(p.join("a.txt"), "L1\nresolved-ref\nL3\n").unwrap();
    let commit_ref = run_libra_command_with_env(
        &["commit", "-a", "--no-verify"],
        p,
        &[("GIT_EDITOR", "true")],
    );
    assert_cli_success(&commit_ref, "commit -a after revert --reference --signoff");
    let msg_ref = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        msg_ref.contains(&format!(
            "This reverts commit {} (old commit, ",
            &old_oid[..7]
        )),
        "commit -a must preserve --reference format: {msg_ref:?}"
    );
    assert!(
        msg_ref.contains("Signed-off-by: "),
        "commit -a must preserve --signoff trailer: {msg_ref:?}"
    );
    assert!(!p.join(".libra/MERGE_MSG").exists());
    assert!(!p.join(".libra/revert-state.json").exists());

    // 3. `libra commit --no-edit` after revert conflict also succeeds without editor.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD^"], p),
        "reset back to diverge #2",
    );
    let conflict3 = run_libra_command(&["revert", "--no-edit", &old_oid], p);
    assert!(!conflict3.status.success(), "revert conflicts #3");
    fs::write(p.join("a.txt"), "L1\nresolved-no-edit\nL3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add resolved");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-edit", "--no-verify"], p),
        "commit --no-edit after revert conflict",
    );
    let msg_no_edit = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        msg_no_edit.contains("Revert \"old commit\"")
            && msg_no_edit.contains(&format!("This reverts commit {old_oid}.")),
        "commit --no-edit must receive default revert message: {msg_no_edit:?}"
    );
    assert!(!p.join(".libra/MERGE_MSG").exists());
    assert!(!p.join(".libra/revert-state.json").exists());
}

/// DFP-04 AC5 (`t7524-commit-summary.sh#2`): `libra commit` prints Git-compatible
/// `1 file changed, X insertions(+), Y deletions(-)` ignoring `-B` rewrites.
#[test]
fn commit_summary_ignores_rewrites_t7524() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let original: String = (1..=40).map(|i| format!("orig-line-{i:02}\n")).collect();
    fs::write(root.join("file.txt"), &original).expect("write original");
    assert_cli_success(&run_libra_command(&["add", "file.txt"], root), "add orig");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add file", "--no-verify"], root),
        "commit orig",
    );

    // Completely rewrite the file (30 unrelated lines).
    let rewritten: String = (1..=30)
        .map(|i| format!("completely-different-line-{i:02}\n"))
        .collect();
    fs::write(root.join("file.txt"), &rewritten).expect("write rewritten");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], root),
        "add rewritten",
    );

    let stat_plain = run_libra_command(&["diff", "--cached", "--stat"], root);
    assert_cli_success(&stat_plain, "diff --cached --stat");
    let stat_plain_summary = String::from_utf8_lossy(&stat_plain.stdout)
        .lines()
        .find(|line| line.contains("file changed"))
        .expect("diff --cached --stat must emit summary line")
        .to_string();

    let stat_break = run_libra_command(&["diff", "--cached", "--stat", "--summary", "-B"], root);
    assert_cli_success(&stat_break, "diff --cached --stat --summary -B");
    let stat_break_out = String::from_utf8_lossy(&stat_break.stdout);
    assert!(
        stat_break_out.contains("rewrite file.txt"),
        "expected -B --summary rewrite line:\n{stat_break_out}"
    );

    let commit_out = run_libra_command(&["commit", "-m", "rewrite", "--no-verify"], root);
    assert_cli_success(&commit_out, "commit rewrite");
    let commit_stdout = String::from_utf8_lossy(&commit_out.stdout);
    let commit_summary = commit_stdout
        .lines()
        .find(|line| line.contains("file changed"))
        .expect("commit must emit Git-compatible summary line")
        .to_string();
    assert_eq!(
        commit_summary, stat_plain_summary,
        "commit summary must match plain diff --cached --stat (ignoring rewrites):\n{commit_stdout}"
    );
}

/// CSN-07 (#769 / `DEFER-CS-06`, `TC-2288`, `t/t3400-rebase.sh#29`):
/// verifies `@<unix> <+HHMM>` across `--date`/`GIT_AUTHOR_DATE`/`GIT_COMMITTER_DATE`
/// plus rebase preservation, bare `@<unix>` local offset resolution, remaining
/// `DEFER-CS-06` approxidate forms, invalid `@` rejection (`LBR-CLI-002`, exit 129),
/// and `config --type=expiry-date` isolation.
#[test]
fn commit_date_raw_at_timestamp_and_defer_cs06_approxidate() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], root),
        "commit base",
    );

    // Create a side branch to test `t3400-rebase.sh#29` (`TC-2288`) preservation.
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], root),
        "create topic",
    );
    fs::write(root.join("main.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], root), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "main move"], root),
        "commit main move",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "topic"], root),
        "switch topic",
    );
    fs::write(root.join("old.txt"), "old\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], root), "add old");
    let old_one = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--date=@12345 +0400",
            "-m",
            "Old one",
        ],
        root,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&old_one, "TC-2288 commit --date=@12345 +0400");
    assert_eq!(
        extract_sig_ts_and_offset(root, "author "),
        ("12345".to_string(), "+0400".to_string()),
        "TC-2288 author date must be exact 12345 +0400"
    );

    // Rebase `topic` onto `main` and confirm author timestamp/offset `12345 +0400` survives.
    let rebase = run_libra_command(&["rebase", "main"], root);
    assert_cli_success(&rebase, "TC-2288 rebase onto main");
    assert_eq!(
        extract_sig_ts_and_offset(root, "author "),
        ("12345".to_string(), "+0400".to_string()),
        "TC-2288 rebased commit must preserve 12345 +0400"
    );

    // `GIT_AUTHOR_DATE` and `GIT_COMMITTER_DATE` with `@12345 +0400`.
    let env_at = run_libra_command_with_env(
        &["commit", "--no-verify", "--allow-empty", "-m", "env at"],
        root,
        &[
            ("TZ", "UTC"),
            ("GIT_AUTHOR_DATE", "@12345 +0400"),
            ("GIT_COMMITTER_DATE", "@54321 -0230"),
        ],
    );
    assert_cli_success(&env_at, "GIT_*_DATE @<unix> <tz>");
    assert_eq!(
        extract_sig_ts_and_offset(root, "author "),
        ("12345".to_string(), "+0400".to_string())
    );
    assert_eq!(
        extract_sig_ts_and_offset(root, "committer "),
        ("54321".to_string(), "-0230".to_string())
    );

    // Bare `@12345` resolves local timezone offset at that epoch.
    let bare_sh = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--allow-empty",
            "--date=@12345",
            "-m",
            "bare shanghai",
        ],
        root,
        &[("TZ", "Asia/Shanghai"), ("GIT_COMMITTER_DATE", "@12345")],
    );
    assert_cli_success(&bare_sh, "bare @12345 under Asia/Shanghai");
    assert_eq!(
        extract_sig_ts_and_offset(root, "author "),
        ("12345".to_string(), "+0800".to_string())
    );
    assert_eq!(
        extract_sig_ts_and_offset(root, "committer "),
        ("12345".to_string(), "+0800".to_string())
    );

    // AC3: `DEFER-CS-06` approxidate forms (`Oct 12 1979 00:00:00` exact check + relative/keywords/weekdays).
    let oct = run_libra_command_with_env(
        &[
            "commit",
            "--no-verify",
            "--allow-empty",
            "--date=Oct 12 1979 00:00:00",
            "-m",
            "oct",
        ],
        root,
        &[("TZ", "UTC")],
    );
    assert_cli_success(&oct, "Oct 12 1979 00:00:00");
    assert_eq!(
        extract_sig_ts_and_offset(root, "author "),
        ("308534400".to_string(), "+0000".to_string())
    );

    for expr in [
        "2.weeks.ago",
        "2 weeks ago",
        "yesterday",
        "today",
        "now",
        "noon",
        "midnight",
        "last friday",
        "friday",
        "12 Oct 1979",
    ] {
        let out = run_libra_command_with_env(
            &[
                "commit",
                "--no-verify",
                "--allow-empty",
                "--date",
                expr,
                "-m",
                expr,
            ],
            root,
            &[("TZ", "UTC")],
        );
        assert_cli_success(&out, &format!("approxidate --date='{expr}'"));
        let (_, tz) = extract_sig_ts_and_offset(root, "author ");
        assert_eq!(tz, "+0000", "expected UTC offset for {expr}");
    }

    // Malformed `@` dates must fail closed with LBR-CLI-002 (exit 129) and zero HEAD change.
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    for bad in ["@abc +0400", "@12345 +9999", "@", "@abc"] {
        let out = run_libra_command_with_env(
            &[
                "commit",
                "--no-verify",
                "--allow-empty",
                "--date",
                bad,
                "-m",
                "bad",
            ],
            root,
            &[("TZ", "UTC"), ("LIBRA_ERROR_JSON", "1")],
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "malformed date {bad:?} must exit 129"
        );
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "malformed date {bad:?} must emit LBR-CLI-002, got:\n{stderr}"
        );
    }
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_before, head_after, "invalid dates must not move HEAD");

    // `config --type=expiry-date` must NOT be widened by `commit --date` forms.
    assert_cli_success(
        &run_libra_command(&["config", "gc.testExpiry", "last friday"], root),
        "set gc.testExpiry",
    );
    let expiry_out = run_libra_command(
        &["config", "--get", "--type=expiry-date", "gc.testExpiry"],
        root,
    );
    assert!(
        !expiry_out.status.success(),
        "config --type=expiry-date must reject 'last friday'"
    );
}

/// CSN-08 (#773 / `REL-CS-02`, `TC-0917`, `t/t7514-commit-patch.sh#3`):
/// verifies `commit --dry-run -p`, `--short -p`, `--porcelain -p`, `--long -p`,
/// and `--dry-run --interactive` invoke interactive staging/hunk editing,
/// render preview status, skip hooks, leave live `.libra/index`/worktree/HEAD
/// byte-for-byte unchanged, and leave no temporary index files in `.libra/`.
#[cfg(unix)]
#[test]
fn commit_patch_and_interactive_dry_run_preview_tc0917() {
    use std::os::unix::fs::PermissionsExt;

    let repo = cs_init_unsigned_repo();
    let root = repo.path();
    fs::write(root.join("file"), "a\nb\nc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "initial"], root),
        "initial commit",
    );
    fs::write(root.join("file"), "a\nB\nc\n").unwrap();

    // Install a failing pre-commit hook to confirm dry-run interactive never invokes hooks.
    let hooks_dir = root.join(".libra/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let pre_commit = hooks_dir.join("pre-commit");
    fs::write(&pre_commit, "#!/bin/sh\nexit 99\n").unwrap();
    let mut perms = fs::metadata(&pre_commit).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&pre_commit, perms).unwrap();

    let index_before = fs::read(root.join(".libra/index")).unwrap();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();

    // AC1 & AC2: `t7514#3` (`TC-0917`): `echo e | GIT_EDITOR=": >editor_was_started" libra commit --dry-run -p -m commit3 file`.
    let tc0917 = run_libra_command_with_stdin_and_env(
        &["commit", "--dry-run", "-p", "-m", "commit3", "file"],
        root,
        "e\n",
        &[("GIT_EDITOR", ": >editor_was_started")],
    );
    assert_cli_success(&tc0917, "TC-0917 commit --dry-run -p edit hunk");
    assert!(
        root.join("editor_was_started").exists(),
        "TC-0917: $GIT_EDITOR must have been started for hunk edit"
    );
    let tc0917_stdout = String::from_utf8_lossy(&tc0917.stdout);
    assert!(
        tc0917_stdout.contains("Changes to be committed:") && tc0917_stdout.contains("file"),
        "TC-0917 dry-run status preview must include staged 'file':\n{tc0917_stdout}"
    );
    fs::remove_file(root.join("editor_was_started")).unwrap();

    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_before,
        "AC2: live .libra/index must be byte-for-byte unchanged after --dry-run -p"
    );
    assert_eq!(
        fs::read_to_string(root.join("file")).unwrap(),
        "a\nB\nc\n",
        "AC2: worktree file must be unchanged"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before,
        "AC2: HEAD must be unchanged"
    );
    let leftover_temp_files: Vec<String> = fs::read_dir(root.join(".libra"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".tmp") || name.contains("ADD_EDIT"))
        .collect();
    assert!(
        leftover_temp_files.is_empty(),
        "AC2: no leftover temporary index or patch file may remain in .libra/: {leftover_temp_files:?}"
    );

    // AC1 negative: rejecting hunk (`n`) means nothing would be committed -> non-zero exit + live state unchanged.
    let dry_none = run_libra_command_with_stdin(
        &["commit", "--dry-run", "-p", "-m", "commit3", "file"],
        root,
        "n\n",
    );
    assert!(
        !dry_none.status.success(),
        "dry-run -p with no selected hunks must exit non-zero"
    );
    assert_eq!(fs::read(root.join(".libra/index")).unwrap(), index_before);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before
    );

    // AC2: `--short -p`, `--porcelain -p`, and `--long -p` preview selected hunks without mutating index/HEAD.
    for flag in ["--short", "--porcelain", "--long"] {
        let out = run_libra_command_with_stdin(
            &["commit", flag, "-p", "-m", "preview", "file"],
            root,
            "y\n",
        );
        assert_cli_success(&out, &format!("commit {flag} -p"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        if flag == "--long" {
            assert!(
                stdout.contains("Changes to be committed:") && stdout.contains("file"),
                "{flag} -p preview missing staged file:\n{stdout}"
            );
        } else {
            assert!(
                stdout.lines().any(|l| l == "M  file"),
                "{flag} -p preview expected 'M  file':\n{stdout}"
            );
        }
        assert_eq!(fs::read(root.join(".libra/index")).unwrap(), index_before);
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
            head_before
        );
    }

    // AC2: `--dry-run --interactive` stages via menu (`2`, `1`, empty, `7`) and previews without mutating live index/HEAD.
    let interactive_dry = run_libra_command_with_stdin(
        &[
            "commit",
            "--dry-run",
            "--interactive",
            "-m",
            "preview",
            "file",
        ],
        root,
        "2\n1\n\n7\n",
    );
    assert_cli_success(&interactive_dry, "commit --dry-run --interactive");
    let inter_stdout = String::from_utf8_lossy(&interactive_dry.stdout);
    assert!(
        inter_stdout.contains("Changes to be committed:") && inter_stdout.contains("file"),
        "--dry-run --interactive preview missing staged file:\n{inter_stdout}"
    );
    assert_eq!(fs::read(root.join(".libra/index")).unwrap(), index_before);
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before
    );

    // AC4: `--json` with `-p`/`--interactive` remains cleanly rejected (`LBR-CLI-002`).
    for flag in ["-p", "--interactive"] {
        let json_err = run_libra_command_with_env(
            &["commit", "--json", "--dry-run", flag, "-m", "preview"],
            root,
            &[("LIBRA_ERROR_JSON", "1")],
        );
        assert!(!json_err.status.success(), "--json {flag} must fail");
        let (_, report) = parse_cli_error_stderr(&json_err.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }
}

/// CSN-04 (#762 / TC-0757, TC-0758, TC-0792):
/// verifies non-UTF-8 commit message warning (exact count = 1), signed non-UTF-8
/// `verify-commit HEAD`, `i18n.commitEncoding=ISO-8859-1` writing `encoding ISO-8859-1`
/// without false warnings, and `show` honoring `i18n.logOutputEncoding`.
#[test]
fn csn04_i18n_commit_encoding_non_utf8_warnings_and_verify_commit() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // 1. TC-0757 (UTF-8 surrogate bytes ED A0 80) + TC-0758 (overlong UTF-8 C0 AF)
    //    both trigger Git's exact 1 non-UTF-8 warning when i18n.commitEncoding is unset.
    for (idx, (label, raw_msg)) in [
        (
            "TC-0757-surrogate",
            b"surrogate \xed\xa0\x80 msg\n".as_slice(),
        ),
        ("TC-0758-overlong", b"overlong \xc0\xaf msg\n".as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let msg_path = root.join(format!("msg-{idx}.txt"));
        fs::write(&msg_path, raw_msg).expect("write non-utf8 msg");
        let out = run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "--no-verify",
                "-F",
                msg_path.to_str().expect("utf8 path"),
            ],
            root,
        );
        assert_cli_success(&out, label);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let warn_count = stderr
            .matches("commit message did not conform to UTF-8")
            .count();
        assert_eq!(
            warn_count, 1,
            "{label}: expected exact warning count = 1; stderr={stderr}"
        );
    }

    // 2. TC-0792: signed commit with raw non-UTF-8 bytes emits exact 1 warning and
    //    `libra verify-commit HEAD` succeeds!
    let latin1_msg = root.join("latin1-unsigned-enc.txt");
    fs::write(&latin1_msg, b"signed caf\xe9 body\n").expect("write latin1 msg");
    let signed_non_utf8 = run_libra_command(
        &[
            "commit",
            "--allow-empty",
            "--no-verify",
            "-S",
            "-F",
            latin1_msg.to_str().expect("utf8 path"),
        ],
        root,
    );
    assert_cli_success(&signed_non_utf8, "TC-0792 commit -S -F non-utf8");
    let signed_stderr = String::from_utf8_lossy(&signed_non_utf8.stderr);
    assert_eq!(
        signed_stderr
            .matches("commit message did not conform to UTF-8")
            .count(),
        1,
        "TC-0792: expected exact warning count = 1; stderr={signed_stderr}"
    );
    let verify_non_utf8 = run_libra_command(&["verify-commit", "HEAD"], root);
    assert_cli_success(&verify_non_utf8, "TC-0792 verify-commit HEAD");

    // 3. `i18n.commitEncoding=ISO-8859-1`: writes `encoding ISO-8859-1` header, emits
    //    ZERO UTF-8 warnings, signs cleanly (`verify-commit HEAD` passes), and `show`
    //    transcodes to UTF-8 by default or ISO-8859-1 when `i18n.logOutputEncoding` is set.
    let iso_msg = root.join("iso8859-1.txt");
    fs::write(&iso_msg, b"caf\xe9 ISO-8859-1 subject\n").expect("write iso msg");
    let iso_commit = run_libra_command(
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-S",
            "-F",
            iso_msg.to_str().expect("utf8 path"),
        ],
        root,
    );
    assert_cli_success(
        &iso_commit,
        "signed commit with i18n.commitEncoding=ISO-8859-1",
    );
    let iso_stderr = String::from_utf8_lossy(&iso_commit.stderr);
    assert!(
        !iso_stderr.contains("did not conform to UTF-8"),
        "non-UTF-8 i18n.commitEncoding must not emit false UTF-8 warning; stderr={iso_stderr}"
    );

    let raw_obj = run_libra_command(&["cat-file", "-p", "HEAD"], root);
    assert_cli_success(&raw_obj, "cat-file -p HEAD");
    assert!(
        raw_obj
            .stdout
            .windows(b"\nencoding ISO-8859-1\n".len())
            .any(|w| w == b"\nencoding ISO-8859-1\n"),
        "commit object must carry `encoding ISO-8859-1` header:\n{}",
        String::from_utf8_lossy(&raw_obj.stdout)
    );
    assert!(
        raw_obj
            .stdout
            .windows(b"caf\xe9 ISO-8859-1 subject".len())
            .any(|w| w == b"caf\xe9 ISO-8859-1 subject"),
        "commit object must preserve raw ISO-8859-1 payload bytes"
    );

    let verify_iso = run_libra_command(&["verify-commit", "HEAD"], root);
    assert_cli_success(
        &verify_iso,
        "verify-commit HEAD on ISO-8859-1 signed commit",
    );

    let show_utf8 = run_libra_command(&["show", "-s", "HEAD"], root);
    assert_cli_success(&show_utf8, "show -s HEAD default UTF-8");
    assert!(
        String::from_utf8_lossy(&show_utf8.stdout).contains("caf\u{00e9} ISO-8859-1 subject"),
        "show -s HEAD must transcode ISO-8859-1 to UTF-8:\n{}",
        String::from_utf8_lossy(&show_utf8.stdout)
    );

    let show_iso = run_libra_command(
        &[
            "-c",
            "i18n.logOutputEncoding=ISO-8859-1",
            "show",
            "-s",
            "HEAD",
        ],
        root,
    );
    assert_cli_success(
        &show_iso,
        "show -s HEAD with i18n.logOutputEncoding=ISO-8859-1",
    );
    assert!(
        show_iso
            .stdout
            .windows(b"caf\xe9 ISO-8859-1 subject".len())
            .any(|w| w == b"caf\xe9 ISO-8859-1 subject"),
        "show -s HEAD with i18n.logOutputEncoding=ISO-8859-1 must emit raw ISO-8859-1 bytes"
    );
}

/// GIC-02 (#557 / TC-0971..TC-0984): `commit --trailer` honors cascaded `trailer.*`
/// config (`trailer.ifexists`, `trailer.where`, `trailer.ifmissing`, `trailer.separators`,
/// and `trailer.<token>.{key,ifexists,where,ifmissing,command}`).
#[test]
fn gic02_tc0971_to_tc0984_commit_trailer_config() {
    let repo = cs_init_unsigned_repo();
    let root = repo.path();

    let commit_body = |args: &[&str], label: &str| -> String {
        let out = run_libra_command(args, root);
        assert_cli_success(&out, label);
        let raw = run_libra_command(&["cat-file", "-p", "HEAD"], root);
        assert_cli_success(&raw, "cat-file -p HEAD");
        let text = String::from_utf8_lossy(&raw.stdout).into_owned();
        text.split_once("\n\n")
            .map(|(_, body)| body.trim_end_matches('\n').to_string())
            .unwrap_or_else(|| text.trim_end_matches('\n').to_string())
    };

    // 1. `trailer.ifexists=replace` replaces existing trailer at `trailer.where=end`.
    let body = commit_body(
        &[
            "-c",
            "trailer.ifexists=replace",
            "-c",
            "trailer.where=end",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-m",
            "subj\n\nSigned-off-by: Alice <a@example.com>\nAcked-by: Bob <b@example.com>",
            "--trailer",
            "Signed-off-by: Carol <c@example.com>",
        ],
        "trailer.ifexists=replace",
    );
    assert_eq!(
        body,
        "subj\n\nAcked-by: Bob <b@example.com>\nSigned-off-by: Carol <c@example.com>"
    );

    // 2. `trailer.ifexists=doNothing` keeps original trailer untouched.
    let body = commit_body(
        &[
            "-c",
            "trailer.ifexists=doNothing",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-m",
            "subj\n\nSigned-off-by: Alice <a@example.com>",
            "--trailer",
            "Signed-off-by: Carol <c@example.com>",
        ],
        "trailer.ifexists=doNothing",
    );
    assert_eq!(body, "subj\n\nSigned-off-by: Alice <a@example.com>");

    // 3. `trailer.ifmissing=doNothing` skips trailer when key is absent.
    let body = commit_body(
        &[
            "-c",
            "trailer.ifmissing=doNothing",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-m",
            "subj\n\nSigned-off-by: Alice <a@example.com>",
            "--trailer",
            "Fixes: #99",
        ],
        "trailer.ifmissing=doNothing",
    );
    assert_eq!(body, "subj\n\nSigned-off-by: Alice <a@example.com>");

    // 4. `trailer.where=start` + `trailer.separators` + `trailer.<token>.{key,command}`
    let body = commit_body(
        &[
            "-c",
            "trailer.where=start",
            "-c",
            "trailer.separators=:#",
            "-c",
            "trailer.bug.key=Bug #",
            "-c",
            "trailer.auto.key=Auto-by",
            "-c",
            "trailer.auto.command=echo Bot",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-m",
            "subj\n\nSigned-off-by: Alice <a@example.com>",
            "--trailer",
            "bug=77",
        ],
        "trailer token key + command + separators",
    );
    assert!(
        body.lines().any(|l| l == "Auto-by: Bot") && body.lines().any(|l| l == "Bug #77"),
        "expected Auto-by + Bug #77 trailers:\n{body}"
    );
    let bug_pos = body.find("Bug #77").expect("Bug #77");
    let sob_pos = body.find("Signed-off-by:").expect("Signed-off-by");
    assert!(
        bug_pos < sob_pos,
        "trailer.where=start must place new trailer before existing trailers:\n{body}"
    );

    // 5. Invalid `trailer.ifexists` fails closed before creating a commit.
    let bad = run_libra_command(
        &[
            "-c",
            "trailer.ifexists=bogus",
            "commit",
            "--allow-empty",
            "--no-verify",
            "-m",
            "bad trailer cfg",
            "--trailer",
            "Key: Val",
        ],
        root,
    );
    assert!(!bad.status.success(), "invalid trailer.ifexists must fail");
}
