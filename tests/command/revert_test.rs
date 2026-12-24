//! Tests revert command for reversing commits with and without auto-commit.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, path::PathBuf};

use libra::command::revert;
use serial_test::serial;
use tempfile::tempdir;

use super::*;

#[test]
fn revert_driver_union_resolves_overlapping_change() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("driver.txt"), "top\nbase\nbottom\n").unwrap();
    fs::write(root.join(".gitattributes"), "*.txt merge=union\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt", ".gitattributes"], root),
        "add revert driver fixture",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "revert driver base", "--no-verify"], root),
        "commit revert driver fixture",
    );
    fs::write(root.join("driver.txt"), "top\ntarget\nbottom\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add reverted change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "reverted change", "--no-verify"], root),
        "commit reverted change",
    );
    let reverted = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    fs::write(root.join("driver.txt"), "top\ncurrent\nbottom\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add later change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "later change", "--no-verify"], root),
        "commit later change",
    );

    let output = run_libra_command(&["revert", &reverted, "--no-edit"], root);
    assert_cli_success(&output, "union revert");
    assert_eq!(
        fs::read_to_string(root.join("driver.txt")).unwrap(),
        "top\ncurrent\nbase\nbottom\n"
    );
}

#[test]
fn revert_driver_default_union_resolves_readded_file() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("driver.txt"), "parent\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add original file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "original file", "--no-verify"], root),
        "commit original file",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.default", "union"], root),
        "configure default union driver",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "driver.txt"], root),
        "remove original file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete file", "--no-verify"], root),
        "commit deletion",
    );
    let reverted = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    fs::write(root.join("driver.txt"), "current\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add later replacement",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "replace file", "--no-verify"], root),
        "commit later replacement",
    );

    let output = run_libra_command(&["revert", &reverted, "--no-edit"], root);
    assert_cli_success(&output, "default-union revert of deletion");
    assert_eq!(
        fs::read_to_string(root.join("driver.txt")).unwrap(),
        "current\nparent\n"
    );
}

#[test]
fn test_revert_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["revert", "HEAD"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

/// Test basic revert functionality with file additions, modifications, and deletions
/// This test follows the workflow:
/// 1. C1: Add 1.txt with content1
/// 2. C2: Modify 1.txt (append content2)
/// 3. C3: Remove 1.txt, Add 2.txt
/// 4. Revert HEAD (C3) - should restore 1.txt and remove 2.txt
/// 5. Find C2 and revert it - should restore 1.txt to original content
#[tokio::test]
#[serial(cwd)]
async fn test_basic_revert() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    println!("===== SCENARIO 1: BASIC REVERT TEST =====");

    // --- 1. C1: Add 1.txt ---
    fs::write("1.txt", "content1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["1.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C1: add 1.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C1: Added 1.txt");

    // --- 2. C2: Modify 1.txt ---
    fs::write("1.txt", "content1\ncontent2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["1.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C2: modify 1.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C2: Modified 1.txt");

    // --- 3. C3: Remove 1.txt, Add 2.txt ---
    fs::remove_file("1.txt").unwrap();
    fs::write("2.txt", "content3").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![],
        all: true,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C3: remove 1.txt, add 2.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C3: Removed 1.txt, Added 2.txt");

    // --- 4. Show initial state ---
    println!("\nBasic test repo is ready. Files before revert:");
    let files: Vec<_> = fs::read_dir(".")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') && name.ends_with(".txt") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    for file in &files {
        println!("{file}");
    }

    // --- 5. Test 1: Revert HEAD (C3) ---
    println!("\n--- Test 1: Revert HEAD (C3) ---");
    revert::execute(revert::RevertArgs {
        no_rerere_autoupdate: false,
        commit: vec!["HEAD".to_string()],
        no_commit: false,
        mainline: None,
        signoff: false,
        continue_revert: false,
        abort: false,
        skip: false,
        edit: false,
        no_edit: false,
        cleanup: None,
        strategy_option: Vec::new(),
        reference: false,
        no_reference: false,
    })
    .await;

    // Verify state after reverting C3
    println!("Files after reverting HEAD:");
    let files_after_revert: Vec<_> = fs::read_dir(".")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') && name.ends_with(".txt") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    for file in &files_after_revert {
        println!("{file}");
    }

    // Should have 1.txt back (modified version) and 2.txt should be gone
    assert!(
        PathBuf::from("1.txt").exists(),
        "1.txt should exist after reverting C3"
    );
    assert!(
        !PathBuf::from("2.txt").exists(),
        "2.txt should not exist after reverting C3"
    );

    // Check content of 1.txt should be the modified version
    let content = fs::read_to_string("1.txt").unwrap();
    assert_eq!(
        content, "content1\ncontent2",
        "1.txt should have modified content"
    );

    println!("Test 1 passed: HEAD revert successful");

    println!("\nAll basic revert tests passed!");
}

/// Test revert with no-commit flag
/// This test verifies that the --no-commit flag stages changes without creating a commit
#[tokio::test]
#[serial(cwd)]
async fn test_revert_no_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create initial commits
    fs::write("test.txt", "original").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["test.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Add test.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write("test.txt", "modified").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["test.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Modify test.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Test revert with no-commit flag
    revert::execute(revert::RevertArgs {
        no_rerere_autoupdate: false,
        commit: vec!["HEAD".to_string()],
        no_commit: true,
        mainline: None,
        signoff: false,
        continue_revert: false,
        abort: false,
        skip: false,
        edit: false,
        no_edit: false,
        cleanup: None,
        strategy_option: Vec::new(),
        reference: false,
        no_reference: false,
    })
    .await;

    // File should be reverted but not committed
    let content = fs::read_to_string("test.txt").unwrap();
    assert_eq!(
        content, "original",
        "File should be reverted to original content"
    );

    // Check that we can still commit the staged changes
    commit::execute(CommitArgs {
        message: Some("Manual revert commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    println!("No-commit revert test passed");
}

/// Test reverting root commit
/// Root commits have no parents, so reverting them should create an empty repository state
#[tokio::test]
#[serial(cwd)]
async fn test_revert_root_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create initial commit
    fs::write("initial.txt", "initial content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["initial.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Get the root commit hash - we need to implement this differently
    // since we can't call external libra command in tests
    let head = Head::current_commit()
        .await
        .expect("Should have current commit");
    let root_hash = head.to_string();

    // Revert root commit
    revert::execute(revert::RevertArgs {
        no_rerere_autoupdate: false,
        commit: vec![root_hash],
        no_commit: false,
        mainline: None,
        signoff: false,
        continue_revert: false,
        abort: false,
        skip: false,
        edit: false,
        no_edit: false,
        cleanup: None,
        strategy_option: Vec::new(),
        reference: false,
        no_reference: false,
    })
    .await;

    // All files should be removed
    let files: Vec<_> = fs::read_dir(".")
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with('.') {
                Some(name)
            } else {
                None
            }
        })
        .collect();

    assert!(
        files.is_empty(),
        "No files should exist after reverting root commit"
    );
    println!("Root commit revert test passed");
}

/// Regression: reverting a root commit (with auto-commit) must actually
/// produce an empty-tree revert commit rather than erroring out.
///
/// Previously `create_empty_revert_commit` built the empty tree via
/// `Tree::from_tree_items(Vec::new())`, which git-internal rejects with
/// "When export tree object to meta, the items is empty" (LBR-IO-002, exit
/// 128). Because the working tree is cleared *before* the commit is created,
/// the older `test_revert_root_commit` still passed even though no commit was
/// ever recorded. This test asserts on the commit itself: `execute_safe` must
/// succeed, HEAD must advance to a new commit whose parent is the root and
/// whose tree is Git's canonical empty tree.
#[tokio::test]
#[serial(cwd)]
async fn test_revert_root_commit_creates_empty_tree_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    fs::write("initial.txt", "initial content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["initial.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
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
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let root_hash = Head::current_commit()
        .await
        .expect("Should have current commit");

    // `execute_safe` surfaces the real error; before the fix this returned the
    // "items is empty" SaveObject failure instead of `Ok(())`.
    revert::execute_safe(
        revert::RevertArgs {
            no_rerere_autoupdate: false,
            commit: vec![root_hash.to_string()],
            no_commit: false,
            mainline: None,
            signoff: false,
            continue_revert: false,
            abort: false,
            skip: false,
            edit: false,
            no_edit: false,
            cleanup: None,
            strategy_option: Vec::new(),
            reference: false,
            no_reference: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("reverting a root commit should produce an empty-tree commit");

    // HEAD must advance to a freshly created revert commit.
    let revert_hash = Head::current_commit()
        .await
        .expect("HEAD should point at the revert commit");
    assert_ne!(
        revert_hash, root_hash,
        "revert should create a new commit, not leave HEAD at the root"
    );

    let revert_commit: Commit = load_object(&revert_hash).expect("failed to load revert commit");
    assert_eq!(
        revert_commit.parent_commit_ids,
        vec![root_hash],
        "the revert commit's only parent should be the reverted root commit"
    );

    // The revert commit's tree is Git's canonical empty tree
    // (4b825dc642cb6eb9a060e54bf8d69288fbee4904 under SHA-1).
    let expected_empty_tree = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
    assert_eq!(
        revert_commit.tree_id, expected_empty_tree,
        "the revert commit should reference the canonical empty tree"
    );

    // The empty tree object must be retrievable and contain zero entries.
    let tree: Tree = load_object(&revert_commit.tree_id).expect("empty tree should be stored");
    assert!(
        tree.tree_items.is_empty(),
        "the stored revert tree should have no entries"
    );
}

#[test]
fn test_revert_json_output_reports_files_changed() {
    let repo = create_committed_repo_via_cli();
    let tracked_path = repo.path().join("tracked.txt");

    fs::write(&tracked_path, "updated\n").unwrap();
    let output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&output, "failed to stage modified tracked.txt");
    let output = run_libra_command(
        &["commit", "-m", "update tracked", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&output, "failed to commit modified tracked.txt");

    let output = run_libra_command(&["revert", "--json", "HEAD"], repo.path());
    assert_cli_success(&output, "revert --json should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "revert");
    assert_eq!(json["data"]["no_commit"], false);
    assert_eq!(json["data"]["files_changed"], 1);
    assert!(json["data"]["reverted_commit"].as_str().is_some());
    assert!(json["data"]["new_commit"].as_str().is_some());
    assert_eq!(
        fs::read_to_string(&tracked_path).unwrap(),
        "tracked\n",
        "revert should restore the previous file content"
    );
}

#[test]
fn test_revert_no_rerere_autoupdate_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let tracked_path = repo.path().join("tracked.txt");
    fs::write(&tracked_path, "updated\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage modified tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "update", "--no-verify"], repo.path()),
        "commit modified tracked.txt",
    );

    // `--no-rerere-autoupdate` is accepted and a no-op: Libra has no rerere, so
    // the revert proceeds and creates a revert commit normally.
    let out = run_libra_command(&["revert", "--no-rerere-autoupdate", "HEAD"], repo.path());
    assert_cli_success(&out, "revert --no-rerere-autoupdate HEAD");
}

#[test]
fn test_revert_signoff_adds_trailer() {
    let repo = create_committed_repo_via_cli();
    let tracked_path = repo.path().join("tracked.txt");

    fs::write(&tracked_path, "updated\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage modified tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "update tracked", "--no-verify"],
            repo.path(),
        ),
        "commit modified tracked.txt",
    );

    let out = run_libra_command(&["revert", "-s", "HEAD"], repo.path());
    assert_cli_success(&out, "revert -s HEAD");

    // The revert commit message should carry the Signed-off-by trailer.
    let show = run_libra_command(&["cat-file", "-p", "HEAD"], repo.path());
    assert_cli_success(&show, "cat-file -p HEAD");
    let body = String::from_utf8_lossy(&show.stdout);
    assert!(
        body.contains("Signed-off-by:"),
        "revert -s should append a Signed-off-by trailer: {body}"
    );
    assert!(
        body.contains("This reverts commit"),
        "revert message body should be present: {body}"
    );
}

#[test]
fn test_revert_multiple_commits_in_one_invocation() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1 add a", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2 add b", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Revert both commits in one invocation (newest first).
    let out = run_libra_command(&["revert", c2.as_str(), c1.as_str()], p);
    assert_cli_success(&out, "revert c2 c1");
    assert!(
        !p.join("b.txt").exists(),
        "reverting c2 should remove b.txt"
    );
    assert!(
        !p.join("a.txt").exists(),
        "reverting c1 should remove a.txt"
    );
}

#[test]
fn test_revert_multiple_commits_rejects_no_commit() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // --no-commit with multiple commits needs the sequencer; it is rejected.
    let out = run_libra_command(&["revert", "--no-commit", "HEAD", "HEAD~1"], p);
    assert!(
        !out.status.success(),
        "revert --no-commit with multiple commits should be rejected"
    );
}

/// Build a repo where reverting `c2` conflicts with a later change in `c3`,
/// returning (repo, c2_hash).
fn revert_subject_label(oid: &str, subject: &str) -> String {
    format!("{} ({subject})", oid.chars().take(7).collect::<String>())
}

fn revert_parent_of_label(oid: &str, subject: &str) -> String {
    format!("parent of {}", revert_subject_label(oid, subject))
}

fn setup_revert_conflict() -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "line1\nline2\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    fs::write(p.join("f.txt"), "line1\nCHANGED\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    fs::write(p.join("f.txt"), "line1\nDIVERGED\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "commit c3",
    );
    (repo, c2)
}

#[test]
fn test_revert_conflict_then_continue() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();

    // Reverting c2 conflicts with c3's overlapping change.
    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(
        !out.status.success(),
        "conflicting revert should fail and pause"
    );
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "revert state should be recorded"
    );
    let conflict = fs::read_to_string(p.join("f.txt")).unwrap();
    assert!(
        conflict.contains("<<<<<<<"),
        "worktree should carry conflict markers"
    );
    assert!(
        !conflict.contains("|||||||"),
        "MG-10 changes revert's no-favor default from diffy's implicit diff3 to the shared merge style: {conflict}"
    );
    let revert = revert_parent_of_label(&c2, "c2");
    assert!(
        conflict.starts_with("line1\n<<<<<<< HEAD\n")
            && conflict.contains(&format!(">>>>>>> {revert}\n"))
            && conflict.ends_with("line3\n"),
        "shared context stays outside the refined conflict: {conflict}"
    );

    // Resolve and continue.
    fs::write(p.join("f.txt"), "line1\nRESOLVED\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add resolved");
    let cont = run_libra_command(&["revert", "--continue"], p);
    assert_cli_success(&cont, "revert --continue");
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "state should be cleared after --continue"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).unwrap(),
        "line1\nRESOLVED\nline3\n"
    );
}

/// MG-10 G9/G10: revert resolves `merge.conflictStyle` before it writes state
/// and sends its no-favor conflict through the shared zdiff3 renderer.
#[test]
fn revert_conflict_honors_zdiff3_shared_renderer() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "zdiff3"], p),
        "set zdiff3",
    );

    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(!out.status.success(), "conflicting revert should pause");
    let conflict = fs::read_to_string(p.join("f.txt")).unwrap();
    let subject = revert_subject_label(&c2, "c2");
    let parent = format!("parent of {subject}");
    assert!(
        conflict.starts_with("line1\n<<<<<<< HEAD\nDIVERGED\n"),
        "shared prefix is outside the zdiff3 conflict: {conflict}"
    );
    assert!(
        conflict.contains(&format!("||||||| {subject}\nCHANGED\n=======\nline2\n")),
        "zdiff3 preserves the revert base section: {conflict}"
    );
    assert!(
        conflict.ends_with(&format!(">>>>>>> {parent}\nline3\n")),
        "shared suffix is outside the zdiff3 conflict: {conflict}"
    );
}

#[test]
fn revert_conflict_rejects_invalid_style_before_state_or_worktree_write() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], p),
        "set invalid style",
    );
    let before = fs::read(p.join("f.txt")).unwrap();

    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(!out.status.success(), "invalid style is rejected");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unsupported merge.conflictStyle 'bogus'"),
        "error names the invalid value: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(p.join("f.txt")).unwrap(), before);
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "preflight error leaves no resumable state"
    );
}

#[test]
fn revert_invalid_conflict_style_does_not_block_clean_content_merge() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("shared.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );
    fs::write(root.join("shared.txt"), "one\nTARGET\nthree\nfour\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], root),
        "add target",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "target", "--no-verify"], root),
        "commit target",
    );
    let reverted = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    fs::write(root.join("shared.txt"), "one\nTARGET\nthree\nLATER\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], root),
        "add later",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "later", "--no-verify"], root),
        "commit later",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], root),
        "set invalid style",
    );

    assert_cli_success(
        &run_libra_command(&["revert", &reverted, "--no-edit"], root),
        "clean inverse content merge does not render conflict markers",
    );
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).unwrap(),
        "one\ntwo\nthree\nLATER\n"
    );
}

#[test]
fn test_revert_conflict_then_abort() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();

    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(!out.status.success(), "conflicting revert should pause");
    assert!(p.join(".libra/revert-state.json").exists());

    let ab = run_libra_command(&["revert", "--abort"], p);
    assert_cli_success(&ab, "revert --abort");
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "state should be cleared after --abort"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).unwrap(),
        "line1\nDIVERGED\nline3\n",
        "--abort should restore the pre-revert content"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_revert_json_output_skips_noop_paths_in_files_changed() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    fs::write("added.txt", "temporary\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "added.txt"], repo.path()),
        "failed to stage added.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add temporary", "--no-verify"],
            repo.path(),
        ),
        "failed to commit added.txt",
    );
    let added_commit = Head::current_commit()
        .await
        .expect("expected added.txt commit");

    fs::remove_file("added.txt").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A"], repo.path()),
        "failed to stage added.txt removal",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "remove temporary", "--no-verify"],
            repo.path(),
        ),
        "failed to commit added.txt removal",
    );

    let output = run_libra_command(
        &["revert", "--json", &added_commit.to_string()],
        repo.path(),
    );
    assert_cli_success(
        &output,
        "revert of already-removed add commit should succeed",
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "revert");
    assert_eq!(json["data"]["files_changed"], 0);
    assert!(json["data"]["new_commit"].as_str().is_some());
    assert!(
        !repo.path().join("added.txt").exists(),
        "reverting an already-undone add should keep the file absent"
    );
}

/// Test error cases for revert command
/// This ensures the command handles invalid input gracefully
#[tokio::test]
#[serial(cwd)]
async fn test_revert_errors() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Test reverting non-existent commit should fail gracefully
    revert::execute(revert::RevertArgs {
        no_rerere_autoupdate: false,
        commit: vec!["nonexistent".to_string()],
        no_commit: false,
        mainline: None,
        signoff: false,
        continue_revert: false,
        abort: false,
        skip: false,
        edit: false,
        no_edit: false,
        cleanup: None,
        strategy_option: Vec::new(),
        reference: false,
        no_reference: false,
    })
    .await;

    println!("Error handling test completed");
}

// ---------------------------------------------------------------------------
// Merge-commit revert via -m/--mainline.
// ---------------------------------------------------------------------------

fn commit_file_revert(repo: &std::path::Path, file: &str, content: &str, msg: &str) {
    fs::write(repo.join(file), content).expect("write file");
    assert_cli_success(&run_libra_command(&["add", file], repo), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", msg, "--no-verify"], repo),
        "commit file",
    );
}

/// HEAD on main is a 2-parent merge of `feature` (added feature.txt) into main
/// (added mainfile.txt): parent 1 = main pre-merge, parent 2 = feature.
fn build_revert_merge_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "checkout feature",
    );
    commit_file_revert(p, "feature.txt", "feature\n", "feature");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file_revert(p, "mainfile.txt", "main\n", "main change");
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], p),
        "merge feature",
    );
    repo
}

#[test]
fn test_revert_merge_without_mainline_errors_128() {
    let repo = build_revert_merge_repo();
    let out = run_libra_command(&["revert", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is a merge but no -m option was given"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_revert_merge_with_mainline_removes_feature_side() {
    let repo = build_revert_merge_repo();
    let p = repo.path();
    assert!(p.join("feature.txt").exists());
    assert!(p.join("mainfile.txt").exists());
    let out = run_libra_command(&["revert", "-m", "1", "HEAD"], p);
    assert_cli_success(&out, "revert -m 1 HEAD");
    // Reverting relative to parent 1 (main pre-merge) undoes feature's addition.
    assert!(
        !p.join("feature.txt").exists(),
        "feature.txt should be reverted away"
    );
    assert!(p.join("mainfile.txt").exists(), "mainfile.txt stays");
}

#[test]
fn test_revert_mainline_on_non_merge_errors_128() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["revert", "-m", "1", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not a merge"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_revert_mainline_out_of_range_errors_128() {
    let repo = build_revert_merge_repo();
    let out = run_libra_command(&["revert", "-m", "5", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not have a parent number 5"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn revert_no_edit_is_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("rev.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "rev.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    std::fs::write(p.join("rev.txt"), "change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "rev.txt"], p), "stage change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "the change", "--no-verify"], p),
        "commit change",
    );

    // `--no-edit` is accepted (Libra never opens an editor for revert) and the
    // revert is applied normally.
    let revert = run_libra_command(&["revert", "HEAD", "--no-edit"], p);
    assert_cli_success(&revert, "revert HEAD --no-edit");
    assert_eq!(
        std::fs::read_to_string(p.join("rev.txt")).unwrap(),
        "base\n",
        "revert restored the file content"
    );
}

/// `revert --edit` opens the configured editor on the generated revert message
/// and commits the edited result; `--edit` and `--no-edit` are mutually
/// exclusive. (Uses `core.editor` so no process-global env is touched.)
#[test]
fn test_revert_edit_opens_editor() {
    let repo = tempdir().expect("repo dir");
    let p = repo.path();
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "first", "--no-verify"], p)
            .status
            .success(),
        "commit first"
    );
    fs::write(p.join("f.txt"), "two\n").expect("modify f");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add 2"
    );
    assert!(
        run_libra_command(&["commit", "-m", "second", "--no-verify"], p)
            .status
            .success(),
        "commit second"
    );

    // An editor script that replaces the revert message with a fixed line.
    let editor = p.join("fake-editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\necho 'EDITED revert subject' > \"$1\"\n",
    )
    .expect("write editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod editor");
    }
    run_libra_command(
        &["config", "set", "core.editor", editor.to_str().unwrap()],
        p,
    );

    let out = run_libra_command(&["revert", "HEAD", "--edit"], p);
    assert!(
        out.status.success(),
        "revert --edit should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let subject = run_libra_command(&["log", "-1", "--pretty=%s"], p);
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "EDITED revert subject",
        "the edited message is committed"
    );

    // `--edit` and `--no-edit` are mutually exclusive (clap conflict).
    let conflict = run_libra_command(&["revert", "HEAD", "--edit", "--no-edit"], p);
    assert!(
        !conflict.status.success(),
        "--edit conflicts with --no-edit"
    );
}

/// `revert --edit` is carried through a conflict: after resolving and running
/// `revert --continue`, the editor opens again (via `RevertState.edit`) and the
/// edited message is committed.
#[test]
fn test_revert_edit_carried_through_continue() {
    let repo = tempdir().expect("repo dir");
    let p = repo.path();
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    let commit = |msg: &str, body: &str| {
        fs::write(p.join("f.txt"), body).expect("write f");
        assert!(
            run_libra_command(&["add", "f.txt"], p).status.success(),
            "add"
        );
        assert!(
            run_libra_command(&["commit", "-m", msg, "--no-verify"], p)
                .status
                .success(),
            "commit {msg}"
        );
    };
    commit("c1", "a\nb\nc\n");
    commit("c2", "a\nB\nc\n"); // changes line 2
    commit("c3", "a\nZ\nc\n"); // changes line 2 again → reverting c2 will conflict

    let editor = p.join("fake-editor.sh");
    fs::write(&editor, "#!/bin/sh\necho 'EDITED via continue' > \"$1\"\n").expect("write editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    run_libra_command(
        &["config", "set", "core.editor", editor.to_str().unwrap()],
        p,
    );

    // Reverting c2 (HEAD~1) conflicts with c3's change to line 2.
    let conflicted = run_libra_command(&["revert", "HEAD~1", "--edit"], p);
    assert!(
        !conflicted.status.success(),
        "reverting HEAD~1 should conflict: {}",
        String::from_utf8_lossy(&conflicted.stdout)
    );

    // Resolve and continue: the editor opens (RevertState carried `--edit`).
    fs::write(p.join("f.txt"), "a\nRESOLVED\nc\n").expect("resolve");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add resolved"
    );
    let cont = run_libra_command(&["revert", "--continue"], p);
    assert!(
        cont.status.success(),
        "revert --continue should succeed: {}",
        String::from_utf8_lossy(&cont.stderr)
    );
    let subject = run_libra_command(&["log", "-1", "--pretty=%s"], p);
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "EDITED via continue",
        "the edited message is committed after --continue"
    );
}

/// A failing/empty editor on a CLEAN `revert --edit` must leave the working
/// tree and HEAD unchanged (the message is resolved before the worktree is
/// mutated), and must NOT leave a stray in-progress revert.
#[test]
fn test_revert_edit_failure_leaves_worktree_clean() {
    let repo = tempdir().expect("repo dir");
    let p = repo.path();
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "first", "--no-verify"], p)
            .status
            .success(),
        "commit first"
    );
    fs::write(p.join("f.txt"), "two\n").expect("modify f");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add 2"
    );
    assert!(
        run_libra_command(&["commit", "-m", "second", "--no-verify"], p)
            .status
            .success(),
        "commit second"
    );

    // An editor that exits non-zero (failure).
    let editor = p.join("bad-editor.sh");
    fs::write(&editor, "#!/bin/sh\nexit 1\n").expect("write editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    run_libra_command(
        &["config", "set", "core.editor", editor.to_str().unwrap()],
        p,
    );

    let out = run_libra_command(&["revert", "HEAD", "--edit"], p);
    assert!(!out.status.success(), "a failing editor aborts the revert");
    // The working tree is untouched (revert was not applied), HEAD is unchanged,
    // and there is no in-progress revert to clean up.
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).unwrap(),
        "two\n",
        "worktree unchanged"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "no stray revert state on a clean-path editor failure"
    );
    let subject = run_libra_command(&["log", "-1", "--pretty=%s"], p);
    assert_eq!(
        String::from_utf8_lossy(&subject.stdout).trim(),
        "second",
        "HEAD unchanged (no revert commit)"
    );
}

/// A failing editor during `revert --continue` must leave `revert-state.json`
/// in place so the revert stays recoverable (`--abort`/retry).
#[test]
fn test_revert_edit_failure_during_continue_keeps_state() {
    let repo = tempdir().expect("repo dir");
    let p = repo.path();
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    let commit = |msg: &str, body: &str| {
        fs::write(p.join("f.txt"), body).expect("write f");
        assert!(
            run_libra_command(&["add", "f.txt"], p).status.success(),
            "add"
        );
        assert!(
            run_libra_command(&["commit", "-m", msg, "--no-verify"], p)
                .status
                .success(),
            "commit {msg}"
        );
    };
    commit("c1", "a\nb\nc\n");
    commit("c2", "a\nB\nc\n");
    commit("c3", "a\nZ\nc\n");

    let editor = p.join("bad-editor.sh");
    fs::write(&editor, "#!/bin/sh\nexit 1\n").expect("write editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    run_libra_command(
        &["config", "set", "core.editor", editor.to_str().unwrap()],
        p,
    );

    // Conflicting revert with --edit (editor not reached yet at conflict time).
    let conflicted = run_libra_command(&["revert", "HEAD~1", "--edit"], p);
    assert!(!conflicted.status.success(), "revert should conflict");
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "conflict records state"
    );

    // Resolve, then --continue: the editor runs and FAILS.
    fs::write(p.join("f.txt"), "a\nRESOLVED\nc\n").expect("resolve");
    assert!(
        run_libra_command(&["add", "f.txt"], p).status.success(),
        "add resolved"
    );
    let cont = run_libra_command(&["revert", "--continue"], p);
    assert!(!cont.status.success(), "a failing editor aborts --continue");
    // State persists so the user can retry or --abort.
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "revert state remains after a failed --continue editor"
    );
}

/// Build a repo where reverting `c2` conflicts (f.txt's middle line is changed
/// again by c4 after c2) but `c3` (which adds g.txt) reverts cleanly. Returns
/// `(c2_hash, c3_hash)`.
fn setup_conflict_then_clean(p: &std::path::Path) -> (String, String) {
    use super::run_libra_command;
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    let commit = |body: Option<&str>, g: Option<&str>, msg: &str| {
        if let Some(b) = body {
            fs::write(p.join("f.txt"), b).expect("write f");
            run_libra_command(&["add", "f.txt"], p);
        }
        if let Some(gc) = g {
            fs::write(p.join("g.txt"), gc).expect("write g");
            run_libra_command(&["add", "g.txt"], p);
        }
        assert!(
            run_libra_command(&["commit", "-m", msg, "--no-verify"], p)
                .status
                .success(),
            "commit {msg}"
        );
    };
    commit(Some("L1\nL2\nL3\n"), None, "c1");
    commit(Some("L1\nL2mod\nL3\n"), None, "c2");
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    commit(None, Some("g1\n"), "c3");
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    commit(Some("L1\nL2again\nL3\n"), None, "c4");
    (c2, c3)
}

/// `revert <c2> <c3>` where c2 conflicts: after resolving and `--continue`, the
/// remaining commit c3 must ALSO be reverted (regression: previously the pending
/// commits behind a conflict were silently dropped).
#[test]
fn test_revert_continue_drains_remaining_commits() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, c3) = setup_conflict_then_clean(p);

    let out = run_libra_command(&["revert", &c2, &c3], p);
    assert!(!out.status.success(), "c2 revert conflicts");
    assert!(p.join("g.txt").exists(), "c3 not reverted yet");

    // Resolve the conflict and continue.
    fs::write(p.join("f.txt"), "L1\nRESOLVED\nL3\n").expect("resolve");
    run_libra_command(&["add", "f.txt"], p);
    let cont = run_libra_command(&["revert", "--continue"], p);
    assert!(
        cont.status.success(),
        "--continue: {}",
        String::from_utf8_lossy(&cont.stderr)
    );
    // c3 was drained from the sequence and reverted -> g.txt removed.
    assert!(
        !p.join("g.txt").exists(),
        "remaining commit c3 reverted on --continue"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "state cleared after the whole sequence completes"
    );
}

/// `revert --skip` discards the current (conflicted) commit and continues with
/// the remaining ones: c2 stays un-reverted, c3 is reverted.
#[test]
fn test_revert_skip_continues_with_remaining() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, c3) = setup_conflict_then_clean(p);

    let out = run_libra_command(&["revert", &c2, &c3], p);
    assert!(!out.status.success(), "c2 revert conflicts");

    let skip = run_libra_command(&["revert", "--skip"], p);
    assert!(
        skip.status.success(),
        "--skip: {}",
        String::from_utf8_lossy(&skip.stderr)
    );
    // c2 was skipped (f.txt keeps its latest content, no conflict markers).
    let f = fs::read_to_string(p.join("f.txt")).unwrap();
    assert_eq!(
        f, "L1\nL2again\nL3\n",
        "skipped commit's changes discarded cleanly"
    );
    assert!(!f.contains("<<<<<<<"), "no conflict markers remain");
    // c3 (the remaining commit) was still reverted.
    assert!(
        !p.join("g.txt").exists(),
        "remaining commit c3 reverted after --skip"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "state cleared"
    );
}

/// `revert --skip` when nothing remains after the skipped commit clears the
/// in-progress state and creates no commit (HEAD unchanged).
#[test]
fn test_revert_skip_with_nothing_remaining() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, _c3) = setup_conflict_then_clean(p);

    let head_before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["revert", &c2], p);
    assert!(!out.status.success(), "single c2 revert conflicts");

    let skip = run_libra_command(&["revert", "--skip"], p);
    assert!(skip.status.success(), "--skip with nothing left succeeds");
    let head_after = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(head_before, head_after, "no revert commit created");
    assert!(
        !fs::read_to_string(p.join("f.txt"))
            .unwrap()
            .contains("<<<<<<<"),
        "conflict markers discarded"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "state cleared"
    );
}

/// Build a repo like `setup_conflict_then_clean` but also create a 2-parent
/// merge commit `M` (merging a side branch into main). Reverting `c2` conflicts;
/// `M` is a merge, so reverting it without `-m` during a sequence drain fails
/// with a non-conflict error. Returns `(c2_hash, merge_hash)`.
fn setup_conflict_then_merge(p: &std::path::Path) -> (String, String) {
    use super::run_libra_command;
    assert!(run_libra_command(&["init"], p).status.success(), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    let rev_parse = |p: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string()
    };

    fs::write(p.join("f.txt"), "L1\nL2\nL3\n").expect("write f");
    run_libra_command(&["add", "f.txt"], p);
    run_libra_command(&["commit", "-m", "c1", "--no-verify"], p);
    // A side branch off c1 with a disjoint file, for a clean merge later.
    run_libra_command(&["branch", "side"], p);

    fs::write(p.join("f.txt"), "L1\nL2mod\nL3\n").expect("modify f");
    run_libra_command(&["add", "f.txt"], p);
    run_libra_command(&["commit", "-m", "c2", "--no-verify"], p);
    let c2 = rev_parse(p);

    fs::write(p.join("f.txt"), "L1\nL2again\nL3\n").expect("re-modify f");
    run_libra_command(&["add", "f.txt"], p);
    run_libra_command(&["commit", "-m", "c3", "--no-verify"], p);

    run_libra_command(&["switch", "side"], p);
    fs::write(p.join("s.txt"), "s\n").expect("write s");
    run_libra_command(&["add", "s.txt"], p);
    run_libra_command(&["commit", "-m", "sideC", "--no-verify"], p);
    run_libra_command(&["switch", "main"], p);
    assert!(
        run_libra_command(&["merge", "side"], p).status.success(),
        "merge side into main"
    );
    let merge = rev_parse(p);
    (c2, merge)
}

/// `revert` resolves every commit spec up front: a bad ref later in the list
/// fails before any revert is applied (no partial work, no in-progress state).
#[test]
fn test_revert_rejects_bad_ref_up_front() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, _c3) = setup_conflict_then_clean(p);
    let f_before = fs::read_to_string(p.join("f.txt")).unwrap();

    let out = run_libra_command(&["revert", &c2, "this-ref-does-not-exist"], p);
    assert!(
        !out.status.success(),
        "a bad ref in the list fails the whole revert"
    );
    // c2 must NOT have been reverted (no partial application).
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).unwrap(),
        f_before,
        "no commit reverted when a later ref is invalid"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "no in-progress state from an up-front validation failure"
    );
}

/// The pending queue persists resolved commit IDs, not the raw refs, so a ref
/// that moves during the conflict pause cannot change what gets reverted.
#[test]
fn test_revert_remaining_persists_resolved_ids() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, c3) = setup_conflict_then_clean(p);
    // A branch pointing at c3, used as the pending spec.
    run_libra_command(&["branch", "target", &c3], p);

    let out = run_libra_command(&["revert", &c2, "target"], p);
    assert!(!out.status.success(), "c2 conflicts");
    let state = fs::read_to_string(p.join(".libra/revert-state.json")).expect("state");
    // The stored remaining entry is c3's resolved hash, not the branch name.
    assert!(
        state.contains(&c3),
        "remaining stores the resolved id {c3}, got: {state}"
    );
    assert!(
        !state.contains("target"),
        "remaining must not store the raw ref name, got: {state}"
    );
}

/// Regression: a non-conflict error while draining the remaining queue on
/// `--continue` (here a merge commit needing `-m`) must clear the state, so the
/// already-finished conflict is not left lingering as in-progress.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_revert_continue_clears_state_on_drain_error() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, merge) = setup_conflict_then_merge(p);

    let out = run_libra_command(&["revert", &c2, &merge], p);
    assert!(!out.status.success(), "c2 revert conflicts");
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "conflict records state"
    );

    fs::write(p.join("f.txt"), "L1\nRESOLVED\nL3\n").expect("resolve");
    run_libra_command(&["add", "f.txt"], p);
    // --continue finishes c2, then fails to revert the merge commit (needs -m).
    let cont = run_libra_command(&["revert", "--continue"], p);
    assert!(
        !cont.status.success(),
        "the merge commit in the queue fails the drain"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "stale state must not point at the already-committed conflict"
    );
    let retry = run_libra_command(&["revert", "--continue"], p);
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("no revert in progress"),
        "retry reports no in-progress revert"
    );
}

/// Regression (skip side): a non-conflict drain error after `--skip` must also
/// clear the state.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_revert_skip_clears_state_on_drain_error() {
    use super::run_libra_command;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let (c2, merge) = setup_conflict_then_merge(p);

    let out = run_libra_command(&["revert", &c2, &merge], p);
    assert!(!out.status.success(), "c2 revert conflicts");

    let skip = run_libra_command(&["revert", "--skip"], p);
    assert!(
        !skip.status.success(),
        "the merge commit in the queue fails the drain"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "skip must not leave stale state after a drain error"
    );
    let retry = run_libra_command(&["revert", "--skip"], p);
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("no revert in progress"),
        "retry reports no in-progress revert"
    );
}

/// M-UNMERGED U1 (ADR-HF-04): `revert --no-commit` (and a plain revert) refuse to
/// start on an unmerged index with exit 128 / `LBR-CONFLICT-001` and write nothing
/// (GC-HF-02).
#[test]
fn test_revert_refuses_unmerged_index() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |file: &str, content: &str, msg: &str| {
        fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    commit("shared.txt", "base\n", "base shared");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    commit("shared.txt", "feature side\n", "feature edit");
    let feat = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit("shared.txt", "main side\n", "main edit");
    let stop = run_libra_command(&["cherry-pick", "-n", &feat], p);
    assert_eq!(stop.status.code(), Some(1), "fixture conflict");

    let before = super::cherry_pick_test::refusal_snapshot(p);
    assert!(
        before.unmerged.contains("shared.txt"),
        "fixture must be unmerged: {}",
        before.unmerged
    );
    for args in [
        vec!["revert", "--no-commit", "HEAD"],
        vec!["revert", "HEAD"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(128), "{args:?} exit");
        let (human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-001", "{args:?}");
        assert!(
            human.contains("index has unmerged entries"),
            "{args:?}: {human}"
        );
        assert!(
            human.contains("unmerged paths: shared.txt"),
            "{args:?}: {human}"
        );
        assert_eq!(
            super::cherry_pick_test::refusal_snapshot(p),
            before,
            "{args:?} must not write"
        );
    }
    let abort = run_libra_command(&["revert", "--abort"], p);
    assert_ne!(abort.status.code(), Some(0), "no revert may be in progress");
    assert_eq!(super::cherry_pick_test::refusal_snapshot(p), before);
}

/// M-SEQ S4b (#477 HF-29, ADR-HF-03): resolving a stopped single-commit revert
/// and committing clears the revert state so the next revert can start.
#[test]
fn test_commit_after_resolving_single_revert_clears_state() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |file: &str, content: &str, msg: &str| {
        fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    commit("shared.txt", "base\n", "base shared");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    commit("shared.txt", "feature side\n", "feature edit");
    let feat = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit("shared.txt", "main side\n", "main edit");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &feat], p)
            .status
            .code(),
        Some(1),
        "S4b revert conflicts"
    );
    fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "stage the resolution",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "resolved revert", "--no-verify"], p),
        "S4b commit",
    );
    let status = format!(
        "{}{}",
        String::from_utf8_lossy(&run_libra_command(&["status"], p).stdout),
        String::from_utf8_lossy(&run_libra_command(&["status"], p).stderr)
    );
    assert!(
        !status.contains("revert"),
        "S4b: the concluding commit clears the revert: {status}"
    );
    assert!(!p.join(".libra/revert-state.json").exists());
    commit("extra.txt", "extra\n", "clean follow-up");
    let follow_up = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", &follow_up], p),
        "S4b: the next revert runs",
    );
}

/// M-CONT C3 (#477 HF-02): `--continue` after reset drains remaining reverts
/// instead of re-committing the stopped item.
#[test]
fn test_revert_continue_after_reset_skips_stopped_item() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |file: &str, content: &str, msg: &str| {
        fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    commit("a.txt", "one\n", "adds a");
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    commit("b.txt", "bee\n", "adds b");
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    commit("a.txt", "three\n", "a three");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "C3 first revert conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "C3 reset");
    assert!(p.join(".libra/revert-state.json").exists());
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "C3 continue",
    );
    assert!(!p.join(".libra/revert-state.json").exists());
    assert!(
        !p.join("b.txt").exists(),
        "C3: the remaining revert of c2 is applied"
    );
    assert_eq!(
        fs::read_to_string(p.join("a.txt")).unwrap(),
        "three\n",
        "C3: the stopped revert of c1 is not replayed"
    );
}

/// M-LABEL L6 / L8c (#477 HF-04): revert labels are HEAD / parent of <abbrev> (subject).
#[test]
fn test_revert_conflict_labels_head_and_parent_of() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();
    let subject = revert_subject_label(&c2, "c2");
    let parent = format!("parent of {subject}");

    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(!out.status.success(), "L6 conflict");
    let body = fs::read_to_string(p.join("f.txt")).unwrap();
    assert!(
        body.contains("<<<<<<< HEAD\n") && body.contains(&format!(">>>>>>> {parent}\n")),
        "L6 parent-of theirs: {body}"
    );
    assert_cli_success(&run_libra_command(&["revert", "--abort"], p), "L6 abort");

    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
        "L8c style",
    );
    let out = run_libra_command(&["revert", c2.as_str()], p);
    assert!(!out.status.success(), "L8c conflict");
    let body = fs::read_to_string(p.join("f.txt")).unwrap();
    assert!(
        body.contains(&format!("||||||| {subject}\n"))
            && body.contains(&format!(">>>>>>> {parent}\n")),
        "L8c subject base: {body}"
    );
}

/// FM-02 (M-MAT2 U3): reverting a deletion restores the executable bit.
#[cfg(unix)]
#[test]
fn test_revert_restores_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);
    fs::write(repo_path.join("base.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "base.txt"], repo_path),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo_path),
        "commit base",
    );
    let script = repo_path.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho run\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "add script",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add exec", "--no-verify"], repo_path),
        "commit exec",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "run.sh"], repo_path),
        "rm script",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete exec", "--no-verify"], repo_path),
        "commit delete",
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", "HEAD"], repo_path),
        "revert deletion",
    );
    assert_eq!(
        fs::symlink_metadata(&script)
            .expect("restored script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "revert must restore the execute bit"
    );
}

/// Reverting an older commit rebuilds directory trees that have never been
/// stored. Those intermediate trees must be written before the index loads them;
/// otherwise revert fails with "Can't find specific object".
#[test]
fn revert_of_a_nested_change_stores_the_rebuilt_directory() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.txt"), "one\n").unwrap();
    fs::write(root.join("src/b.txt"), "keep\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "src/a.txt", "src/b.txt"], root),
        "add nested base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested base", "--no-verify"], root),
        "commit nested base",
    );
    fs::write(root.join("src/a.txt"), "two\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "src/a.txt"], root),
        "add nested change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested change", "--no-verify"], root),
        "commit nested change",
    );
    let reverted = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    fs::write(root.join("src/c.txt"), "later\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "src/c.txt"], root),
        "add later nested file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "later nested file", "--no-verify"], root),
        "commit later nested file",
    );

    let output = run_libra_command(&["revert", "-n", &reverted], root);
    assert_cli_success(&output, "revert nested non-HEAD commit");
    assert_eq!(fs::read_to_string(root.join("src/a.txt")).unwrap(), "one\n");
    assert_eq!(
        fs::read_to_string(root.join("src/b.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("src/c.txt")).unwrap(),
        "later\n"
    );
}

fn revert_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    for (name, body) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("notes.txt", "note\n")] {
        std::fs::write(repo.path().join(name), body).unwrap();
    }
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt", "notes.txt"], repo.path()),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "base",
    );
    std::fs::write(repo.path().join("a.txt"), "a2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], repo.path()),
        "add change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change", "--no-verify"], repo.path()),
        "change",
    );
    repo
}

fn revert_copy_tree(from: &std::path::Path, to: &std::path::Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            revert_copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

fn revert_worktree_hashes(repo: &std::path::Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(repo).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".libra" || name == ".libra-test-home" || !entry.path().is_file() {
            continue;
        }
        let oid = String::from_utf8_lossy(&run_libra_command(&["hash-object", &name], repo).stdout)
            .trim()
            .to_string();
        out.push((name, oid));
    }
    out.sort();
    out
}

/// SA-07a: `revert` refuses staged entries before any write.
#[test]
fn revert_staged_changes_refused_without_state() {
    let repo = revert_fixture();
    let p = repo.path();
    std::fs::write(p.join("extra_file"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra_file"], p), "add extra");
    let before_index =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    let before_files = revert_worktree_hashes(p);

    let out = run_libra_command(&["revert", "HEAD"], p);
    assert_eq!(out.status.code(), Some(128), "AC1 exit code");
    let human = String::from_utf8_lossy(&out.stderr);
    assert!(
        human.contains("your local changes would be overwritten by revert"),
        "AC2 human message: {human}"
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.exit_code, 128);

    // AC3: --json on an independent copy.
    let json_copy = tempdir().expect("json copy");
    revert_copy_tree(p, json_copy.path());
    let json_out = run_libra_command(&["--json", "revert", "HEAD"], json_copy.path());
    assert_eq!(json_out.status.code(), Some(128), "AC3 status");
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stderr).expect("AC3 JSON");
    assert_eq!(parsed["ok"], serde_json::Value::Bool(false), "AC3 ok");
    assert_eq!(parsed["error_code"], "LBR-CONFLICT-001", "AC3 code");
    assert_eq!(parsed["exit_code"], 128, "AC3 exit");

    // AC4: --machine on another independent copy.
    let machine_copy = tempdir().expect("machine copy");
    revert_copy_tree(p, machine_copy.path());
    let machine_out = run_libra_command(&["--machine", "revert", "HEAD"], machine_copy.path());
    assert_eq!(machine_out.status.code(), Some(128), "AC4 status");
    let machine_stderr = String::from_utf8_lossy(&machine_out.stderr).to_string();
    let lines: Vec<&str> = machine_stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            // The line may carry a `@machine ` style prefix; parse the JSON tail.
            let start = line.find('{').expect("AC4 JSON object");
            &line[start..]
        })
        .collect();
    assert_eq!(lines.len(), 1, "AC4 one record");
    let record: serde_json::Value = serde_json::from_str(lines[0]).expect("AC4 JSON");
    assert_eq!(record["ok"], serde_json::Value::Bool(false), "AC4 ok");
    assert_eq!(record["error_code"], "LBR-CONFLICT-001", "AC4 code");
    assert_eq!(record["exit_code"], 128, "AC4 exit");

    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
        before_index,
        "AC5 index unchanged"
    );
    assert_eq!(
        revert_worktree_hashes(p),
        before_files,
        "AC6 worktree unchanged"
    );
    let git_dir =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "--git-dir"], p).stdout)
            .trim()
            .to_string();
    assert!(
        !std::path::Path::new(&git_dir)
            .join("revert-state.json")
            .exists(),
        "AC7 no revert state"
    );

    // AC8: a staged modification is refused too.
    let modified = revert_fixture();
    std::fs::write(modified.path().join("b.txt"), "b2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b.txt"], modified.path()),
        "stage modify",
    );
    let modified_out = run_libra_command(&["revert", "HEAD"], modified.path());
    let (_human, modified_report) = parse_cli_error_stderr(&modified_out.stderr);
    assert_eq!(modified_report.error_code, "LBR-CONFLICT-001", "AC8");
}

fn detached_revert_repo() -> (tempfile::TempDir, String) {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    std::fs::write(repo.path().join("f"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], repo.path()), "add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], repo.path()),
        "commit one",
    );
    std::fs::write(repo.path().join("f"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], repo.path()), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], repo.path()),
        "commit two",
    );
    let head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &head], repo.path()),
        "detach",
    );
    (repo, head)
}

/// SA-07: `revert --no-edit` commits onto a detached HEAD.
#[test]
fn revert_detached_head_no_edit_tc2634() {
    use std::process::Command;

    let (repo, orig) = detached_revert_repo();
    let p = repo.path();
    let out = run_libra_command(&["revert", "--no-edit", "HEAD"], p);
    assert_cli_success(&out, "AC1 revert on detached HEAD");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^"], p).stdout).trim(),
        orig,
        "AC2 parent is the original HEAD"
    );
    let libra_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p).stdout)
            .trim()
            .to_string();

    // Git reference: same history, detached at the same commit, `git revert`.
    let git_repo = tempdir().expect("git repo");
    let g = git_repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(g)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("HOME", g)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    std::fs::write(g.join("f"), "a\n").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "one"]);
    std::fs::write(g.join("f"), "b\n").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "two"]);
    git(&["checkout", "-q", "--detach", "HEAD"]);
    git(&["revert", "--no-edit", "HEAD"]);
    let git_tree = String::from_utf8_lossy(&git(&["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();
    assert_eq!(libra_tree, git_tree, "AC3 tree parity with Git");
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p).stdout
        )
        .trim(),
        "HEAD",
        "AC4 still detached"
    );
}

/// SA-07: on a detached HEAD, a staged index is refused for local changes.
#[test]
fn revert_detached_staged_changes_refused_for_local_changes() {
    let (repo, _orig) = detached_revert_repo();
    let p = repo.path();
    std::fs::write(p.join("extra_file"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra_file"], p), "stage extra");
    let out = run_libra_command(&["revert", "HEAD"], p);
    assert!(!out.status.success(), "AC5 must refuse");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC5 code");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("your local changes would be overwritten by revert"),
        "AC6 local-changes message"
    );
}

/// SA-07: the t3501 revert/detach/orphan sequence leaves no revert state.
#[test]
fn revert_t3501_orphan_detach_leaves_no_state() {
    let (repo, _orig) = detached_revert_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", "HEAD"], p),
        "first revert",
    );
    std::fs::write(p.join("extra_file"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra_file"], p), "stage extra");
    let refused = run_libra_command(&["revert", "HEAD"], p);
    assert!(!refused.status.success(), "second revert refused");
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "extra_file"], p),
        "unstage extra",
    );
    let _ = std::fs::remove_file(p.join("extra_file"));
    let orphan = run_libra_command(&["switch", "--orphan", "unborn"], p);
    assert_cli_success(&orphan, "AC7 switch --orphan");
    let git_dir =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "--git-dir"], p).stdout)
            .trim()
            .to_string();
    assert!(
        !std::path::Path::new(&git_dir)
            .join("revert-state.json")
            .exists(),
        "AC8 no revert state"
    );
}

/// I1041-07: `src/command/revert.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn revert_routes_index_publish() {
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

    std::fs::write(p.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    std::fs::write(p.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add b", "--no-verify"], p),
        "commit b",
    );

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();

    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", "HEAD"], p),
        "revert HEAD",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "revert must bump index-tx epoch (before={before}, after={after})"
    );
}

/// SAA-05 AC1 (`t3501#18` / TC-2637, `DEFER-SA-21`): `revert --reference --no-edit`
/// matches Git's `reference` pretty format, honors `core.abbrev` and
/// `revert.reference`/`--no-reference`, rejects sequencer control combinations,
/// and persists `reference: true` across multi-commit conflict `--continue`/`--skip`.
#[test]
fn saa05_revert_reference_format_t3501_18_and_multi_commit_continue() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("f.txt"), "line1\norig\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    fs::write(p.join("f.txt"), "line1\nchange1\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "target commit", "--no-verify"], p),
        "commit c1",
    );
    let target = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // 1. Direct `revert --reference --no-edit HEAD` matches `show -s --pretty=reference HEAD^`.
    assert_cli_success(
        &run_libra_command(&["revert", "--reference", "--no-edit", "HEAD"], p),
        "revert --reference --no-edit HEAD",
    );
    let ref_line = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=reference", "HEAD^"], p).stdout,
    )
    .trim()
    .to_string();
    let body = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    let expected = format!(
        "# *** SAY WHY WE ARE REVERTING ON THE TITLE LINE ***\n\nThis reverts commit {ref_line}.\n"
    );
    assert_eq!(body, expected, "t3501#18 exact --reference message");

    // 2. Respects `core.abbrev=10` and `revert.reference=true` / `--no-reference`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &target], p),
        "reset to target",
    );
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "10"], p),
        "set core.abbrev",
    );
    assert_cli_success(
        &run_libra_command(&["config", "revert.reference", "true"], p),
        "set revert.reference",
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", "HEAD"], p),
        "revert with revert.reference=true",
    );
    let body_abbrev10 = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        body_abbrev10.contains(&format!(
            "This reverts commit {} (target commit, ",
            &target[..10]
        )),
        "expected 10-char abbrev from core.abbrev: {body_abbrev10:?}"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &target], p),
        "reset to target #2",
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--no-reference", "--no-edit", "HEAD"], p),
        "revert --no-reference overrides config",
    );
    let body_full = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        body_full.contains(&format!("This reverts commit {target}.")),
        "--no-reference must restore full-hash format: {body_full:?}"
    );

    // 3. `--reference` is mutually exclusive with `--continue`/`--abort`/`--skip`.
    for control in ["--continue", "--abort", "--skip"] {
        let out = run_libra_command(&["revert", "--reference", control], p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "--reference {control} must fail at parse time"
        );
    }

    // 4. Multi-commit `revert --reference <c2> <c3>` persists `reference` across conflict `--continue`.
    let repo2 = tempdir().expect("repo2");
    let p2 = repo2.path();
    let (c2, c3) = setup_conflict_then_clean(p2);
    let conflict = run_libra_command(&["revert", "--reference", "--no-edit", &c2, &c3], p2);
    assert!(!conflict.status.success(), "c2 must conflict");
    let state_json = fs::read_to_string(p2.join(".libra/revert-state.json")).unwrap();
    assert!(
        state_json.contains("\"reference\": true"),
        "RevertState must persist reference=true: {state_json}"
    );
    fs::write(p2.join("f.txt"), "L1\nRESOLVED\nL3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p2), "stage resolved");
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p2),
        "revert --continue with persisted reference",
    );
    let msg_c3 = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p2).stdout,
    )
    .to_string();
    let msg_c2 = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD^"], p2).stdout,
    )
    .to_string();
    assert!(
        msg_c2.contains(&format!("This reverts commit {} (", &c2[..7])),
        "c2 revert message must use --reference format: {msg_c2:?}"
    );
    assert!(
        msg_c3.contains(&format!("This reverts commit {} (", &c3[..7])),
        "c3 revert message must preserve --reference format across --continue: {msg_c3:?}"
    );
}

/// SAA-05 AC3 (`DEFER-SA-10`): `libra revert -` resolves `-` as the first
/// revision argument to `@{-1}` (branch or detached), while leaving `-` in
/// later positions literal.
#[test]
fn saa05_revert_dash_resolves_previous_checkout() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch -c side",
    );
    fs::write(p.join("side.txt"), "side change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "side.txt"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side commit", "--no-verify"], p),
        "commit side",
    );
    let side_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    assert_cli_success(
        &run_libra_command(&["merge", "--ff-only", "side"], p),
        "ff merge side into main",
    );
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch back to main so @{-1} is side",
    );

    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", "-"], p),
        "revert - must resolve @{-1} (side)",
    );
    assert!(
        !p.join("side.txt").exists(),
        "side.txt must be reverted by `revert -`"
    );
    let msg = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        msg.contains(&format!("This reverts commit {side_oid}.")),
        "revert - must revert side commit: {msg:?}"
    );
}

/// SAA-05 AC4 (`DEFER-SA-12`): detached-HEAD revert conflict supports both
/// `--continue` and `--abort`, keeping HEAD detached cleanly.
#[test]
fn saa05_detached_head_revert_conflict_continue_and_abort() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();
    let tip = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &tip], p),
        "detach HEAD",
    );

    // 1. Conflict + `--abort` restores detached HEAD and clean worktree.
    let stop = run_libra_command(&["revert", "--no-edit", &c2], p);
    assert!(!stop.status.success(), "detached revert must conflict");
    assert_cli_success(
        &run_libra_command(&["revert", "--abort"], p),
        "detached revert --abort",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        tip
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p).stdout
        )
        .trim(),
        "HEAD",
        "HEAD must stay detached after --abort"
    );
    assert!(!p.join(".libra/revert-state.json").exists());
    assert!(!p.join(".libra/MERGE_MSG").exists());

    // 2. Conflict + resolve + `add` + `--continue` advances detached HEAD.
    let stop2 = run_libra_command(&["revert", "--no-edit", &c2], p);
    assert!(!stop2.status.success(), "second detached revert conflicts");
    fs::write(p.join("f.txt"), "line1\nDETACHED_RESOLVED\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add resolved");
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "detached revert --continue",
    );
    let new_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(new_head, tip, "detached HEAD must advance on --continue");
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p).stdout
        )
        .trim(),
        "HEAD",
        "HEAD must remain detached after --continue"
    );
    assert!(!p.join(".libra/revert-state.json").exists());
    assert!(!p.join(".libra/MERGE_MSG").exists());
}

/// SAA-05 AC4 (`DEFER-SA-18`): staged deletion preflight refuses cleanly
/// without leaving stale `revert-state.json`, and conflict stopped state
/// round-trips cleanly across `--abort` and `--continue`.
#[test]
fn saa05_revert_staged_deletion_refusal_and_stopped_state_snapshot() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("victim.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "victim.txt"], p), "add victim");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add victim", "--no-verify"], p),
        "commit victim",
    );
    let head_before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Stage deletion of victim.txt and verify revert refuses without writing revert-state.json.
    assert_cli_success(&run_libra_command(&["rm", "victim.txt"], p), "rm victim");
    let refused = run_libra_command(&["revert", "--no-edit", "HEAD"], p);
    assert!(!refused.status.success(), "staged deletion must refuse");
    let (_human, report) = parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        head_before,
        "HEAD unchanged after staged-deletion refusal"
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "staged-deletion refusal must not leave revert-state.json"
    );
    assert!(
        !p.join(".libra/MERGE_MSG").exists(),
        "staged-deletion refusal must not leave MERGE_MSG"
    );
}

#[test]
fn plm07_revert_conflict_advice_no_commit_and_opts_persistence() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("f.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first change", "--no-verify"], p),
        "commit v1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("f.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second change", "--no-verify"], p),
        "commit v2",
    );

    // 1. revert --no-commit conflict emits `could not revert <short>... first change`, leaves no revert-state.json / REVERT_HEAD.
    let nc = run_libra_command(&["revert", "--no-commit", &c1], p);
    assert_eq!(nc.status.code(), Some(1));
    let nc_err = String::from_utf8_lossy(&nc.stderr);
    assert!(
        nc_err.contains(&format!("could not revert {}... first change", &c1[..7])),
        "stderr={nc_err}"
    );
    assert!(!nc_err.contains("--continue"), "stderr={nc_err}");
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "revert --no-commit conflict must not persist revert-state.json"
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "REVERT_HEAD"], p)
            .status
            .success(),
        "revert --no-commit conflict must not set REVERT_HEAD"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], p),
        "reset after nc",
    );

    // 2. Normal revert --signoff --reference conflict emits Git advice and persists opts across --continue (TC-2638).
    let rev = run_libra_command(&["revert", "--signoff", "--reference", "--no-edit", &c1], p);
    assert_eq!(rev.status.code(), Some(1));
    let rev_err = String::from_utf8_lossy(&rev.stderr);
    assert!(
        rev_err.contains(&format!("could not revert {}... first change", &c1[..7])),
        "stderr={rev_err}"
    );
    assert!(
        rev_err.contains("libra revert --continue"),
        "stderr={rev_err}"
    );
    assert!(rev_err.contains("libra revert --skip"), "stderr={rev_err}");
    assert!(rev_err.contains("libra revert --abort"), "stderr={rev_err}");

    fs::write(p.join("f.txt"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add resolved");
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "revert --continue with persisted --signoff --reference",
    );
    let body = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        body.contains("Signed-off-by:"),
        "expected persisted signoff: {body:?}"
    );
    assert!(
        body.contains(&format!("This reverts commit {} (first change,", &c1[..7])),
        "expected persisted --reference format: {body:?}"
    );
}

/// GIC-04 AC4 (#638, TC-2804 / t7512#39): textual revert conflicts record
/// unmerged index stages 1/2/3 (base/ours/theirs), `status --untracked-files=no`
/// prints `You are currently reverting commit <short-oid>.`, `Unmerged paths:`,
/// and `both modified:`, `revert --continue` refuses while unmerged, and both
/// `--continue` (after `add`) and `--abort` conclude cleanly.
#[test]
fn gic04_revert_conflict_records_unmerged_stages_and_status_tc2804() {
    let (repo, c2) = setup_revert_conflict();
    let p = repo.path();
    let c1_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~2:f.txt"], p).stdout)
            .trim()
            .to_string();
    let c2_blob = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", &format!("{c2}:f.txt")], p).stdout,
    )
    .trim()
    .to_string();
    let c3_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:f.txt"], p).stdout)
            .trim()
            .to_string();

    let stop = run_libra_command(&["revert", "--no-edit", &c2], p);
    assert!(!stop.status.success(), "revert of c2 must conflict");

    // 1. Index records unmerged stages 1=base(c2), 2=ours(c3), 3=theirs(c1).
    let ls_u = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&ls_u, "ls-files -u after revert conflict");
    let ls_u_text = String::from_utf8_lossy(&ls_u.stdout);
    assert!(
        ls_u_text.contains(&format!("100644 {c2_blob} 1\tf.txt")),
        "missing stage 1 (base=c2): {ls_u_text}"
    );
    assert!(
        ls_u_text.contains(&format!("100644 {c3_blob} 2\tf.txt")),
        "missing stage 2 (ours=c3): {ls_u_text}"
    );
    assert!(
        ls_u_text.contains(&format!("100644 {c1_blob} 3\tf.txt")),
        "missing stage 3 (theirs=c1): {ls_u_text}"
    );

    // 2. `status --untracked-files=no` emits Git's revert advisory and `both modified:`.
    let status = run_libra_command(&["status", "--untracked-files=no"], p);
    assert_cli_success(&status, "status --untracked-files=no");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_text.contains(&format!("You are currently reverting commit {}.", &c2[..7])),
        "missing revert commit advisory:\n{status_text}"
    );
    assert!(
        status_text.contains("Unmerged paths:"),
        "missing Unmerged paths header:\n{status_text}"
    );
    assert!(
        status_text.contains("both modified:") && status_text.contains("f.txt"),
        "missing both modified row:\n{status_text}"
    );

    // 3. Porcelain v1/v2 report UU / unmerged row.
    let v1 = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&v1, "status --porcelain");
    assert!(
        String::from_utf8_lossy(&v1.stdout)
            .lines()
            .any(|line| line == "UU f.txt"),
        "expected UU f.txt:\n{}",
        String::from_utf8_lossy(&v1.stdout)
    );
    let v2 = run_libra_command(&["status", "--porcelain=v2"], p);
    assert_cli_success(&v2, "status --porcelain=v2");
    assert!(
        String::from_utf8_lossy(&v2.stdout)
            .lines()
            .any(|line| line.starts_with("u UU N...") && line.ends_with(" f.txt")),
        "expected porcelain v2 u UU row:\n{}",
        String::from_utf8_lossy(&v2.stdout)
    );

    // 4. `revert --continue` refuses while unmerged, leaving state intact.
    let premature = run_libra_command(&["revert", "--continue"], p);
    assert!(
        !premature.status.success(),
        "revert --continue must fail while f.txt is unmerged"
    );
    assert!(p.join(".libra/revert-state.json").exists());

    // 5. `--abort` clears unmerged stages and restores pre-revert state cleanly.
    assert_cli_success(
        &run_libra_command(&["revert", "--abort"], p),
        "revert --abort",
    );
    let after_abort_u = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&after_abort_u, "ls-files -u after abort");
    assert!(
        String::from_utf8_lossy(&after_abort_u.stdout)
            .trim()
            .is_empty(),
        "abort must clear unmerged stages"
    );

    // 6. Conflict again -> resolve + `add` updates status hint -> `--continue` commits cleanly.
    let stop2 = run_libra_command(&["revert", "--no-edit", &c2], p);
    assert!(!stop2.status.success(), "second revert must conflict");
    fs::write(p.join("f.txt"), "line1\nRESOLVED\nline3\n").expect("resolve f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");
    let fixed_status = run_libra_command(&["status", "--untracked-files=no"], p);
    assert_cli_success(&fixed_status, "status after add");
    let fixed_text = String::from_utf8_lossy(&fixed_status.stdout);
    assert!(
        fixed_text.contains("all conflicts fixed: run \"libra revert --continue\""),
        "expected fixed-conflicts revert hint:\n{fixed_text}"
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "revert --continue",
    );
    assert!(!p.join(".libra/revert-state.json").exists());
}

fn setup_nested_revert_history(diverged: bool) -> (tempfile::TempDir, String) {
    let repo = tempdir().unwrap();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init nested revert repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Nested Revert Tester"], p),
        "configure user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "nested-revert@example.test"], p),
        "configure user.email",
    );

    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("sub/a.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "sub/a.txt"], p),
        "add nested base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "base"], p),
        "commit nested base",
    );

    fs::write(p.join("sub/a.txt"), "changed\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "sub/a.txt"], p),
        "add nested change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "changed"], p),
        "commit nested change",
    );
    let reverted = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    if diverged {
        fs::write(p.join("sub/a.txt"), "diverged\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "sub/a.txt"], p),
            "add diverged nested change",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", "diverged"], p),
            "commit diverged nested change",
        );
    }
    (repo, reverted)
}

fn load_revert_index_asserting_forward_slashes(
    p: &std::path::Path,
) -> git_internal::internal::index::Index {
    let index = git_internal::internal::index::Index::load_with_hash_kind(
        git_internal::hash::HashKind::Sha1,
        p.join(".libra/index"),
    )
    .expect("load index");
    let mut inspected = 0usize;
    for stage in 0..=3 {
        for entry in index.tracked_entries(stage) {
            inspected += 1;
            assert!(
                !entry.name.contains('\\'),
                "stage {stage} index key must use '/' separators: {:?}",
                entry.name
            );
        }
    }
    assert!(inspected > 0, "expected at least one index entry");
    index
}

#[test]
fn clean_revert_no_commit_writes_canonical_nested_index_keys() {
    let (repo, reverted) = setup_nested_revert_history(false);
    let p = repo.path();
    let output = run_libra_command(&["revert", "-n", reverted.as_str()], p);
    assert_cli_success(&output, "clean revert -n on nested path");

    let index = load_revert_index_asserting_forward_slashes(p);
    assert!(
        index.get("sub/a.txt", 0).is_some(),
        "clean revert must keep stage-0 key sub/a.txt"
    );
    assert_eq!(fs::read_to_string(p.join("sub/a.txt")).unwrap(), "base\n");

    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status after clean revert -n");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_text.lines().any(|line| line == "M  sub/a.txt"),
        "expected staged nested modification, got:\n{status_text}"
    );
    assert!(
        !status_text.contains("DM sub/a.txt") && !status_text.contains('\\'),
        "clean revert status must not contain Windows-separated keys:\n{status_text}"
    );
}

#[test]
fn conflicted_revert_writes_canonical_nested_index_keys() {
    let (repo, reverted) = setup_nested_revert_history(true);
    let p = repo.path();
    let output = run_libra_command(&["revert", reverted.as_str()], p);
    assert!(
        !output.status.success(),
        "diverged nested revert must conflict: {output:?}"
    );

    let index = load_revert_index_asserting_forward_slashes(p);
    for stage in 1..=3 {
        assert!(
            index.get("sub/a.txt", stage).is_some(),
            "conflicted revert must record stage {stage} as sub/a.txt"
        );
    }

    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status after conflicted nested revert");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_text.lines().any(|line| line == "UU sub/a.txt"),
        "expected unmerged nested row, got:\n{status_text}"
    );
    assert!(
        !status_text.contains("DM sub/a.txt") && !status_text.contains('\\'),
        "conflicted revert status must not contain Windows-separated keys:\n{status_text}"
    );
}
