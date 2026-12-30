//! Tests cherry-pick scenarios that apply commits and verify results or conflicts.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, path::PathBuf};

use libra::{
    command::{
        add, cherry_pick, cherry_pick::CherryPickArgs, commit, init, switch, switch::SwitchArgs,
    },
    internal::head::Head,
};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

#[test]
fn cherry_pick_driver_union_resolves_overlapping_change() {
    let repo = fixture_cache::committed_repo();
    let root = repo.path();
    fs::write(root.join("driver.txt"), "top\nbase\nbottom\n").unwrap();
    fs::write(root.join(".gitattributes"), "*.txt merge=union\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt", ".gitattributes"], root),
        "add driver fixture",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "driver base", "--no-verify"], root),
        "commit driver fixture",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "pick-side"], root),
        "create pick side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "pick-side"], root),
        "checkout pick side",
    );
    fs::write(root.join("driver.txt"), "top\ntheirs\nbottom\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add pick change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "pick theirs", "--no-verify"], root),
        "commit pick change",
    );
    let picked = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    fs::write(root.join("driver.txt"), "top\nours\nbottom\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt"], root),
        "add current change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "current ours", "--no-verify"], root),
        "commit current change",
    );

    let output = run_libra_command(&["cherry-pick", &picked], root);
    assert_cli_success(&output, "union cherry-pick");
    assert_eq!(
        fs::read_to_string(root.join("driver.txt")).unwrap(),
        "top\nours\ntheirs\nbottom\n"
    );
}

#[test]
fn cherry_pick_driver_default_union_resolves_add_add() {
    let repo = fixture_cache::committed_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.default", "union"], root),
        "configure default union driver",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "pick-side"], root),
        "create pick side",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "pick-side"], root),
        "checkout pick side",
    );
    fs::write(root.join("added.txt"), "theirs\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "added.txt"], root),
        "add picked file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "pick add", "--no-verify"], root),
        "commit picked addition",
    );
    let picked = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    fs::write(root.join("added.txt"), "ours\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "added.txt"], root),
        "add current file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "current add", "--no-verify"], root),
        "commit current addition",
    );

    let output = run_libra_command(&["cherry-pick", &picked], root);
    assert_cli_success(&output, "default-union add/add cherry-pick");
    assert_eq!(
        fs::read_to_string(root.join("added.txt")).unwrap(),
        "ours\ntheirs\n"
    );
}

#[test]
fn cherry_pick_driver_binary_preserves_surviving_modify_delete_side() {
    for (attribute, default_driver, label) in [
        (Some("*.txt -merge\n"), None, "binary attribute"),
        (None, Some("binary"), "binary default"),
    ] {
        let repo = fixture_cache::committed_repo();
        let root = repo.path();
        fs::write(root.join("driver.txt"), "base\n").unwrap();
        let mut paths = vec!["driver.txt"];
        if let Some(attribute) = attribute {
            fs::write(root.join(".gitattributes"), attribute).unwrap();
            paths.push(".gitattributes");
        }
        assert_cli_success(
            &run_libra_command(&["add", paths[0]], root),
            "add binary-driver base",
        );
        if paths.len() == 2 {
            assert_cli_success(
                &run_libra_command(&["add", paths[1]], root),
                "add binary-driver attributes",
            );
        }
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "binary base", "--no-verify"], root),
            "commit binary-driver base",
        );
        if let Some(default_driver) = default_driver {
            assert_cli_success(
                &run_libra_command(&["config", "merge.default", default_driver], root),
                "configure default binary driver",
            );
        }
        assert_cli_success(
            &run_libra_command(&["branch", "pick-side"], root),
            "create pick side",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "pick-side"], root),
            "checkout pick side",
        );
        fs::write(root.join("driver.txt"), "picked modification\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "driver.txt"], root),
            "add picked modification",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "picked modification", "--no-verify"],
                root,
            ),
            "commit picked modification",
        );
        let picked =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
                .trim()
                .to_string();
        assert_cli_success(
            &run_libra_command(&["checkout", "main"], root),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["rm", "driver.txt"], root),
            "delete current file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "current deletion", "--no-verify"], root),
            "commit current deletion",
        );

        let output = run_libra_command(&["cherry-pick", &picked], root);
        assert!(
            !output.status.success(),
            "{label}: modify/delete must remain conflicted"
        );
        assert_eq!(
            fs::read_to_string(root.join("driver.txt")).unwrap(),
            "picked modification\n",
            "{label}: preserve the complete surviving side without text markers"
        );
    }
}

#[test]
fn test_cherry_pick_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["cherry-pick", "abc123"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

/// Test basic cherry-pick functionality
/// This test follows the workflow:
/// 1. Create a common ancestor commit (C1)
/// 2. Create a feature branch and add commits (C2, C3)
/// 3. Switch back to master branch
/// 4. Cherry-pick feature commits to master
#[tokio::test]
#[serial(cwd)]
async fn test_basic_cherry_pick() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    println!("===== SCENARIO: BASIC CHERRY-PICK TEST =====");

    // --- 1. Create common ancestor commit (C1) ---
    fs::write("base.txt", "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".to_string()],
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
        message: Some("C1: Initial commit, our common ancestor".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C1: Created common ancestor.");

    // --- 2. Create and switch to feature branch ---
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    println!("Switched to new branch 'feature'.");

    // --- 3. Create two commits on feature branch ---
    // Commit C2: First target to cherry-pick
    fs::write("feature_a.txt", "feature A").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature_a.txt".to_string()],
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
        message: Some("C2: Add feature_a.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C2: Added feature_a.txt on feature branch.");

    // Get C2 commit hash for cherry-picking later
    let c2_commit = Head::current_commit()
        .await
        .expect("Should have current commit");

    // Commit C3: Second target to cherry-pick
    fs::write("feature_b.txt", "feature B").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature_b.txt".to_string()],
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
        message: Some("C3: Add feature_b.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    println!("C3: Added feature_b.txt on feature branch.");

    // --- 4. Switch back to master branch ---
    switch::execute(SwitchArgs {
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
    })
    .await;
    println!("Switched back to master.");

    // --- 5. Verify initial state on master ---
    println!("\nCherry-pick test repo is ready. Current state:");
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

    // Should only have base.txt on master
    assert!(
        PathBuf::from("base.txt").exists(),
        "base.txt should exist on master"
    );
    assert!(
        !PathBuf::from("feature_a.txt").exists(),
        "feature_a.txt should not exist on master before cherry-pick"
    );
    assert!(
        !PathBuf::from("feature_b.txt").exists(),
        "feature_b.txt should not exist on master before cherry-pick"
    );

    // --- 6. Cherry-pick C2 (feature_a.txt) with --no-commit flag ---
    println!("\n--- Cherry-picking C2 with --no-commit ---");
    cherry_pick::execute(cherry_pick::CherryPickArgs {
        commits: vec![c2_commit.to_string()],
        no_commit: true,
        ..Default::default()
    })
    .await;

    // --- 7. Verify state after cherry-pick --no-commit ---
    println!("Files after cherry-pick --no-commit:");
    let files_after_cherry_pick: Vec<_> = fs::read_dir(".")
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
    for file in &files_after_cherry_pick {
        println!("{file}");
    }

    // Should now have both base.txt and feature_a.txt
    assert!(
        PathBuf::from("base.txt").exists(),
        "base.txt should still exist"
    );
    assert!(
        PathBuf::from("feature_a.txt").exists(),
        "feature_a.txt should exist after cherry-pick"
    );
    assert!(
        !PathBuf::from("feature_b.txt").exists(),
        "feature_b.txt should not exist (not cherry-picked)"
    );

    // Verify content of cherry-picked file
    let feature_a_content = fs::read_to_string("feature_a.txt").unwrap();
    assert_eq!(
        feature_a_content, "feature A",
        "feature_a.txt should have correct content"
    );

    // Check that changes are staged but not committed (no new commit created)
    let _ = Head::current_commit().await.expect("Should have HEAD");

    // The head should still be the same as before cherry-pick since we used --no-commit
    // In a real test, we might want to check the index status here

    println!("Cherry-pick --no-commit test passed");

    println!("\nAll cherry-pick tests completed successfully!");
}

/// Test cherry-pick with automatic commit
#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_with_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create base commit
    fs::write("base.txt", "base content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".to_string()],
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
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch and commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write("feature.txt", "feature content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature.txt".to_string()],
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
        message: Some("Feature commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let feature_commit = Head::current_commit()
        .await
        .expect("Should have current commit");

    // Switch back to master
    switch::execute(SwitchArgs {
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
    })
    .await;

    let head_before = Head::current_commit()
        .await
        .expect("Should have HEAD before cherry-pick");

    // Cherry-pick with automatic commit
    cherry_pick::execute(cherry_pick::CherryPickArgs {
        commits: vec![feature_commit.to_string()],
        no_commit: false,
        ..Default::default()
    })
    .await;

    // Verify new commit was created
    let head_after = Head::current_commit()
        .await
        .expect("Should have HEAD after cherry-pick");
    assert_ne!(
        head_before, head_after,
        "A new commit should have been created"
    );
    let cherry_pick_commit: Commit =
        load_object(&head_after).expect("Should load cherry-pick commit");
    assert_eq!(cherry_pick_commit.message.trim(), "Feature commit");
    assert!(
        !cherry_pick_commit
            .message
            .contains("(cherry picked from commit "),
        "default cherry-pick should not append source line"
    );

    // Verify file was cherry-picked
    assert!(
        PathBuf::from("feature.txt").exists(),
        "feature.txt should exist after cherry-pick"
    );
    let content = fs::read_to_string("feature.txt").unwrap();
    assert_eq!(
        content, "feature content",
        "feature.txt should have correct content"
    );

    println!("Cherry-pick with commit test passed");
}

/// Test cherry-pick multiple commits
#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_multiple_commits() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create base commit
    fs::write("base.txt", "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".to_string()],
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
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Create first feature commit
    fs::write("file1.txt", "content1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file1.txt".to_string()],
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
        message: Some("Feature commit 1".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit1 = Head::current_commit().await.expect("Should have commit1");

    // Create second feature commit
    fs::write("file2.txt", "content2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file2.txt".to_string()],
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
        message: Some("Feature commit 2".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit2 = Head::current_commit().await.expect("Should have commit2");

    // Switch back to master
    switch::execute(SwitchArgs {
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
    })
    .await;

    // Cherry-pick both commits
    cherry_pick::execute(cherry_pick::CherryPickArgs {
        commits: vec![commit1.to_string(), commit2.to_string()],
        no_commit: false,
        ..Default::default()
    })
    .await;

    // Verify both files exist
    assert!(
        PathBuf::from("file1.txt").exists(),
        "file1.txt should exist"
    );
    assert!(
        PathBuf::from("file2.txt").exists(),
        "file2.txt should exist"
    );

    let content1 = fs::read_to_string("file1.txt").unwrap();
    let content2 = fs::read_to_string("file2.txt").unwrap();
    assert_eq!(
        content1, "content1",
        "file1.txt should have correct content"
    );
    assert_eq!(
        content2, "content2",
        "file2.txt should have correct content"
    );

    println!("Multiple commits cherry-pick test passed");
}

/// Test error cases for cherry-pick
#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_errors() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Test cherry-picking non-existent commit should fail gracefully
    cherry_pick::execute(cherry_pick::CherryPickArgs {
        commits: vec!["nonexistent".to_string()],
        no_commit: false,
        ..Default::default()
    })
    .await;

    println!("Error handling test completed");
}

#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_x_appends_source_line_to_commit_message() {
    let repo = fixture_cache::committed_repo();
    let _guard = ChangeDirGuard::new(repo.path());

    let output = run_libra_command(&["switch", "-c", "feature"], repo.path());
    assert_cli_success(&output, "switch -c feature should succeed");

    fs::write("feature.txt", "feature content\n").unwrap();
    let output = run_libra_command(&["add", "feature.txt"], repo.path());
    assert_cli_success(&output, "add feature.txt should succeed");

    let output = run_libra_command(
        &["commit", "-m", "Feature commit", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&output, "feature commit should succeed");

    let feature_commit = Head::current_commit()
        .await
        .expect("expected feature commit");

    let output = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&output, "switch main should succeed");

    let output = run_libra_command(
        &["cherry-pick", "-x", &feature_commit.to_string()],
        repo.path(),
    );
    assert_cli_success(&output, "cherry-pick -x should succeed");

    let head_after = Head::current_commit()
        .await
        .expect("expected cherry-pick commit");
    let picked_commit: Commit = load_object(&head_after).expect("expected cherry-pick commit");
    let expected_source_line = format!("(cherry picked from commit {feature_commit})");
    assert!(
        picked_commit.message.contains("Feature commit"),
        "cherry-pick -x should preserve source commit message"
    );
    assert!(
        picked_commit.message.contains(&expected_source_line),
        "cherry-pick -x should append source line"
    );
}

#[test]
fn test_cherry_pick_invalid_commit_returns_cli_invalid_target() {
    let repo = fixture_cache::committed_repo();

    let output = run_libra_command(&["cherry-pick", "nonexistent"], repo.path());
    assert_eq!(output.status.code(), Some(129));

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("fatal: failed to resolve commit reference 'nonexistent'"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
}

#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_merge_commit_rejection_uses_invalid_arguments_code() {
    let repo = fixture_cache::committed_repo();
    let _guard = ChangeDirGuard::new(repo.path());

    let head = Head::current_commit().await.expect("expected HEAD commit");
    let head_commit: Commit = load_object(&head).expect("failed to load HEAD commit");
    let merge_commit = Commit::from_tree_id(
        head_commit.tree_id,
        vec![head, head],
        &format_commit_msg("synthetic merge commit", None),
    );
    save_object(&merge_commit, &merge_commit.id).expect("failed to save synthetic merge commit");

    let output = run_libra_command(&["cherry-pick", &merge_commit.id.to_string()], repo.path());
    assert_eq!(output.status.code(), Some(129));

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("fatal: cherry-picking merge commits is not supported"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
}

#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_json_output() {
    let repo = fixture_cache::committed_repo();
    let _guard = ChangeDirGuard::new(repo.path());

    let output = run_libra_command(&["switch", "-c", "feature"], repo.path());
    assert_cli_success(&output, "switch -c feature should succeed");

    fs::write("feature.txt", "feature content\n").unwrap();
    let output = run_libra_command(&["add", "feature.txt"], repo.path());
    assert_cli_success(&output, "add feature.txt should succeed");

    let output = run_libra_command(
        &["commit", "-m", "Feature commit", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&output, "feature commit should succeed");

    let feature_commit = Head::current_commit()
        .await
        .expect("expected feature commit");

    let output = run_libra_command(&["switch", "main"], repo.path());
    assert_cli_success(&output, "switch main should succeed");

    let output = run_libra_command(
        &["cherry-pick", "--json", &feature_commit.to_string()],
        repo.path(),
    );
    assert_cli_success(&output, "cherry-pick --json should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "cherry-pick");
    assert_eq!(json["data"]["no_commit"], false);
    assert_eq!(json["data"]["picked"].as_array().unwrap().len(), 1);
    assert_eq!(
        json["data"]["picked"][0]["source_commit"],
        feature_commit.to_string()
    );
    assert!(json["data"]["picked"][0]["new_commit"].as_str().is_some());
}

#[tokio::test]
#[serial(cwd)]
/// Verify cherry-pick behavior under SHA-256: accepts 64-hex commit ids, rejects SHA-1 length.
async fn test_cherry_pick_sha256_hash_handling() {
    let temp_path = tempdir().unwrap();
    test::setup_clean_testing_env_in(temp_path.path());
    let _guard = ChangeDirGuard::new(temp_path.path());

    // init repo with sha256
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
    libra::internal::config::ConfigKv::set("user.name", "Cherry Test User", false)
        .await
        .unwrap();
    libra::internal::config::ConfigKv::set("user.email", "cherry-test@example.com", false)
        .await
        .unwrap();

    // base commit on main
    fs::write("base.txt", "base").unwrap();
    add::execute(add::AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".into()],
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
    commit::execute(commit::CommitArgs {
        message: Some("base".into()),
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

    // feature branch with one commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".into()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    fs::write("feature.txt", "feature").unwrap();
    add::execute(add::AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature.txt".into()],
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
    commit::execute(commit::CommitArgs {
        message: Some("feature".into()),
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
    let feature_commit = Head::current_commit().await.expect("need feature commit");
    assert_eq!(feature_commit.to_string().len(), 64);

    // back to main
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".into()),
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
    })
    .await;
    let head_before = Head::current_commit().await.unwrap();

    // attempt cherry-pick with SHA-1 length hash: should no-op and not create file
    cherry_pick::execute(CherryPickArgs {
        commits: vec!["4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()],
        no_commit: false,
        ..Default::default()
    })
    .await;
    let head_after_invalid = Head::current_commit().await.unwrap();
    assert_eq!(
        head_before, head_after_invalid,
        "invalid hash must not advance HEAD"
    );
    assert!(
        !PathBuf::from("feature.txt").exists(),
        "invalid hash must not apply changes"
    );

    // cherry-pick with valid SHA-256 commit should succeed
    cherry_pick::execute(CherryPickArgs {
        commits: vec![feature_commit.to_string()],
        no_commit: false,
        ..Default::default()
    })
    .await;
    let head_after_valid = Head::current_commit().await.unwrap();
    assert_ne!(
        head_before, head_after_valid,
        "valid cherry-pick should create new commit"
    );
    assert!(
        PathBuf::from("feature.txt").exists(),
        "feature.txt should be present after valid cherry-pick"
    );
}

// ── Batch 0: commit-modifier flags (-x / -s / -e / --allow-empty*) ──

/// `libra rev-parse <rev>` → trimmed OID string (panics on failure).
pub(crate) fn cp_rev_parse(repo: &std::path::Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&out, "rev-parse");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Raw `cat-file -p HEAD` body (includes the commit message).
fn cp_head_message(repo: &std::path::Path) -> String {
    let out = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&out, "cat-file -p HEAD");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// Raw `HEAD` commit-object bytes via `cat-file --batch` (includes `gpgsig`).
fn cp_raw_head_commit(repo: &std::path::Path) -> String {
    let out = run_libra_command_with_stdin(&["cat-file", "--batch"], repo, "HEAD\n");
    assert_cli_success(&out, "cat-file --batch HEAD");
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn cached_cherry_pick_fixture(
    name: &str,
    inputs: &[&[u8]],
    build: impl Fn() -> tempfile::TempDir,
) -> tempfile::TempDir {
    let mut sources = Vec::with_capacity(inputs.len() + 1);
    sources.push(include_bytes!("cherry_pick_test.rs").as_slice());
    sources.extend_from_slice(inputs);
    fixture_cache::fixture(
        name,
        &sources,
        libra::storage::backend::StorageBackendKind::compiled_default(),
        build,
    )
}

/// Fresh repo with a `feature` branch holding one commit that adds `file`=`content`
/// (message `msg`). Returns `(repo, feature_oid)` with HEAD back on `main`.
fn repo_with_feature_commit(file: &str, content: &str, msg: &str) -> (tempfile::TempDir, String) {
    let repo = cached_cherry_pick_fixture(
        "cherry-pick-feature-commit",
        &[file.as_bytes(), content.as_bytes(), msg.as_bytes()],
        || {
            let repo = create_committed_repo_via_cli();
            let p = repo.path();
            assert_cli_success(
                &run_libra_command(&["switch", "-c", "feature"], p),
                "switch -c feature",
            );
            std::fs::write(p.join(file), content).unwrap();
            assert_cli_success(&run_libra_command(&["add", file], p), "add feature file");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
                "feature commit",
            );
            assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
            repo
        },
    );
    let oid = cp_rev_parse(repo.path(), "feature");
    (repo, oid)
}

/// Like [`repo_with_feature_commit`], but the feature commit's message is stored
/// verbatim (`commit --cleanup=verbatim`), so a later `cherry-pick --cleanup`
/// has comment/whitespace content to act on (a plain `-m` commit is already
/// Strip-cleaned).
fn repo_with_verbatim_feature_commit(
    file: &str,
    content: &str,
    msg: &str,
) -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join(file), content).unwrap();
    assert_cli_success(&run_libra_command(&["add", file], p), "add feature file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--cleanup=verbatim", "-m", msg, "--no-verify"],
            p,
        ),
        "verbatim feature commit",
    );
    let oid = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    (repo, oid)
}

/// `cherry-pick --cleanup=strip` removes `#` comment lines and trailing
/// whitespace from the replayed message; `--cleanup=verbatim` preserves them.
#[test]
fn cherry_pick_cleanup_strip_then_verbatim() {
    let msg = "pick subject\n\nkept body line\n# comment to strip\n";

    let (repo, oid) = repo_with_verbatim_feature_commit("f.txt", "feat\n", msg);
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--cleanup=strip", &oid], repo.path()),
        "cherry-pick --cleanup=strip",
    );
    let stripped = cp_head_message(repo.path());
    assert!(
        stripped.contains("pick subject"),
        "subject kept: {stripped}"
    );
    assert!(stripped.contains("kept body line"), "body kept: {stripped}");
    assert!(
        !stripped.contains("# comment to strip"),
        "strip must drop the `#` comment line: {stripped}"
    );

    // verbatim keeps the comment line intact.
    let (repo2, oid2) = repo_with_verbatim_feature_commit("f.txt", "feat\n", msg);
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--cleanup=verbatim", &oid2], repo2.path()),
        "cherry-pick --cleanup=verbatim",
    );
    assert!(
        cp_head_message(repo2.path()).contains("# comment to strip"),
        "verbatim must preserve the `#` comment line"
    );

    // `--cleanup=strip -s`: the body is cleaned but the blank-line separator
    // before the appended Signed-off-by trailer must survive (the trailer is
    // appended AFTER cleanup, so it is never collapsed into the body).
    let (repo3, oid3) = repo_with_verbatim_feature_commit("f.txt", "feat\n", msg);
    assert_cli_success(
        &run_libra_command(
            &["cherry-pick", "--cleanup=strip", "-s", &oid3],
            repo3.path(),
        ),
        "cherry-pick --cleanup=strip -s",
    );
    let signed = cp_head_message(repo3.path());
    assert!(
        signed.contains("\n\nSigned-off-by:"),
        "trailer separator preserved under strip: {signed:?}"
    );
    assert!(
        !signed.contains("# comment to strip"),
        "strip still drops the comment: {signed:?}"
    );

    // `--cleanup=default` with no editor falls back to `whitespace` (keeps `#`
    // lines), matching Git's "if the message is to be edited" clause and commit.
    let (repo4, oid4) = repo_with_verbatim_feature_commit("f.txt", "feat\n", msg);
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--cleanup=default", &oid4], repo4.path()),
        "cherry-pick --cleanup=default",
    );
    assert!(
        cp_head_message(repo4.path()).contains("# comment to strip"),
        "default without an editor keeps `#` lines (whitespace fallback)"
    );
}

/// The `--cleanup` mode round-trips through the SQLite sequencer: a pick that
/// conflicts, is resolved, and resumed with `--continue` still cleans the
/// resumed commit's message.
#[test]
fn cherry_pick_cleanup_survives_conflict_resume() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    // feature: a commit touching shared.txt with a verbatim (messy) message.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join("shared.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add shared");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=verbatim",
                "-m",
                "conflicting subject\n\nkept body\n# strip me\n",
                "--no-verify",
            ],
            p,
        ),
        "verbatim feature commit",
    );
    let oid = cp_rev_parse(p, "HEAD");

    // main diverges on shared.txt so the pick conflicts.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );

    // cherry-pick --cleanup=strip → conflict.
    assert_eq!(
        run_libra_command(&["cherry-pick", "--cleanup=strip", &oid], p)
            .status
            .code(),
        Some(1),
        "pick conflicts"
    );

    // Resolve + continue → the resumed commit applies the stored cleanup mode.
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolved",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "cherry-pick --continue",
    );
    let msg = cp_head_message(p);
    assert!(msg.contains("conflicting subject"), "subject kept: {msg}");
    assert!(
        !msg.contains("# strip me"),
        "cleanup mode survived the resume and stripped the comment: {msg}"
    );
}

/// `cherry-pick --cleanup=<bogus>` is a usage error (exit 129, LBR-CLI-002),
/// rejected up front before any commit is created.
#[test]
fn cherry_pick_invalid_cleanup_mode_rejected() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    let out = run_libra_command(&["cherry-pick", "--cleanup=bogus", &oid], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "invalid cleanup mode should exit 129: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");

    // The mode is validated BEFORE the sequencer-control dispatch, so an invalid
    // mode fails fast even alongside `--continue` (rather than slipping through
    // to a resumed commit / a "no cherry-pick in progress" error).
    let cont = run_libra_command(
        &["cherry-pick", "--continue", "--cleanup=bogus"],
        repo.path(),
    );
    assert_eq!(
        cont.status.code(),
        Some(129),
        "invalid --cleanup with --continue should still exit 129: {}",
        String::from_utf8_lossy(&cont.stderr)
    );
    assert_eq!(
        parse_cli_error_stderr(&cont.stderr).1.error_code,
        "LBR-CLI-002"
    );
}

/// Default cherry-pick (no `-x`) must NOT append the cherry-picked-from line
/// (behavior reversal — previously always appended).
#[test]
fn cherry_pick_default_omits_cherry_picked_from_line() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &oid], repo.path()),
        "cherry-pick default",
    );
    let msg = cp_head_message(repo.path());
    assert!(
        !msg.contains("(cherry picked from commit"),
        "default cherry-pick must not append the origin line, got: {msg}"
    );
    assert!(msg.contains("feature work"), "message: {msg}");
}

/// `-x` appends the cherry-picked-from line (and only once).
#[test]
fn cherry_pick_dash_x_appends_origin_line() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-x", &oid], repo.path()),
        "cherry-pick -x",
    );
    let msg = cp_head_message(repo.path());
    let needle = format!("(cherry picked from commit {oid})");
    assert_eq!(
        msg.matches(&needle).count(),
        1,
        "origin line must appear exactly once, got: {msg}"
    );
}

/// `-s` appends a Signed-off-by trailer.
#[test]
fn cherry_pick_signoff_appends_trailer() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-s", &oid], repo.path()),
        "cherry-pick -s",
    );
    let msg = cp_head_message(repo.path());
    assert!(
        msg.contains("Signed-off-by:"),
        "signoff trailer missing, got: {msg}"
    );
}

/// `-x -s` ordering: the cherry-picked-from line precedes Signed-off-by.
#[test]
fn cherry_pick_x_and_signoff_ordering() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-x", "-s", &oid], repo.path()),
        "cherry-pick -x -s",
    );
    let msg = cp_head_message(repo.path());
    let x_pos = msg
        .find("(cherry picked from commit")
        .expect("origin line present");
    let s_pos = msg.find("Signed-off-by:").expect("signoff present");
    assert!(
        x_pos < s_pos,
        "cherry-picked-from must precede Signed-off-by, got: {msg}"
    );
}

/// `-n c1 c2` no longer errors and accumulates both changes into the index.
#[test]
fn cherry_pick_multiple_with_no_commit_accumulates_index() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join("a.txt"), "aaa\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add a", "--no-verify"], p),
        "commit a",
    );
    let c1 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("b.txt"), "bbb\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add b", "--no-verify"], p),
        "commit b",
    );
    let c2 = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let head_before = cp_rev_parse(p, "HEAD");

    let out = run_libra_command(&["cherry-pick", "-n", &c1, &c2], p);
    assert_cli_success(&out, "cherry-pick -n c1 c2 must not error");

    // HEAD unchanged (no commits made), both files staged.
    assert_eq!(
        cp_rev_parse(p, "HEAD"),
        head_before,
        "HEAD must not advance"
    );
    let status = run_libra_command(&["status"], p);
    let body = String::from_utf8_lossy(&status.stdout);
    assert!(body.contains("a.txt"), "a.txt staged: {body}");
    assert!(body.contains("b.txt"), "b.txt staged: {body}");
}

/// A commit whose own change set is empty is blocked without `--allow-empty`.
#[test]
fn cherry_pick_originally_empty_blocked_without_allow_empty() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "empty feat", "--no-verify"],
            p,
        ),
        "empty feature commit",
    );
    let empty_oid = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    let out = run_libra_command(&["cherry-pick", &empty_oid], p);
    assert_eq!(out.status.code(), Some(129), "empty commit blocked");
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// `--allow-empty` lets an originally-empty commit through.
#[test]
fn cherry_pick_allow_empty_creates_commit() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "empty feat", "--no-verify"],
            p,
        ),
        "empty feature commit",
    );
    let empty_oid = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let head_before = cp_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--allow-empty", &empty_oid], p),
        "cherry-pick --allow-empty",
    );
    assert_ne!(
        cp_rev_parse(p, "HEAD"),
        head_before,
        "an empty commit should still create a new commit under --allow-empty"
    );
}

/// A commit that becomes redundant after replay is blocked by default, kept with
/// `--keep-redundant-commits`.
#[test]
fn cherry_pick_redundant_blocked_then_kept() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    // feature adds dup.txt=same
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join("dup.txt"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dup.txt"], p), "add dup");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat dup", "--no-verify"], p),
        "feature commit",
    );
    let feat = cp_rev_parse(p, "HEAD");
    // main independently adds the identical dup.txt=same
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("dup.txt"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dup.txt"], p), "add dup main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main dup", "--no-verify"], p),
        "main commit",
    );
    let head_before = cp_rev_parse(p, "HEAD");

    // ADR-SA-01: default (`--empty=stop`) keeps a RESUMABLE stop instead of a
    // bare usage error: Git's diagnostic, LBR-CONFLICT-001, exit code 1, and the
    // sequencer row records the picked commit.
    let blocked = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(blocked.status.code(), Some(1), "empty stop exits 1");
    let (_h, report) = parse_cli_error_stderr(&blocked.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("The previous cherry-pick is now empty"),
        "Git's diagnostic"
    );
    assert_eq!(
        cp_rev_parse(p, "HEAD"),
        head_before,
        "HEAD unchanged on empty stop"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort the empty stop",
    );

    // --keep-redundant-commits: kept.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--keep-redundant-commits", &feat], p),
        "cherry-pick --keep-redundant-commits",
    );
    assert_ne!(
        cp_rev_parse(p, "HEAD"),
        head_before,
        "redundant commit kept advances HEAD"
    );
}

/// Unsupported Git options are rejected with LBR-UNSUPPORTED-001 / exit 128.
#[test]
fn cherry_pick_unsupported_flags_rejected() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    // `--rerere-autoupdate` is now honoured (it steers the rerere hook), so it is
    // no longer in this rejection list.
    let cases: Vec<Vec<&str>> = vec![vec!["cherry-pick", "--commit", &oid]];
    for args in cases {
        let out = run_libra_command(&args, repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} should be unsupported: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (_h, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-UNSUPPORTED-001", "args: {args:?}");
    }
}

/// `-e` in machine mode (no TTY) degrades to the assembled message without
/// launching an editor or panicking.
#[test]
fn cherry_pick_edit_no_tty_falls_back() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    let out = run_libra_command(&["cherry-pick", "--machine", "-e", &oid], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "machine -e should succeed without an editor: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--machine` emits machine JSON (NDJSON) rather than suppressing stdout.
#[test]
fn cherry_pick_machine_emits_ndjson() {
    let (repo, oid) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    let out = run_libra_command(&["cherry-pick", "--machine", &oid], repo.path());
    assert_cli_success(&out, "cherry-pick --machine");
    let json = parse_json_stdout(&out);
    assert_eq!(json["command"], "cherry-pick");
    assert_eq!(json["data"]["picked"].as_array().unwrap().len(), 1);
}

// ── Batch 1a: cherry_pick_state SQLite sequencer facade ──

/// `CherryPickState` round-trips through the SQLite `cherry_pick_state` table
/// and clears cleanly (mirrors `RebaseState`).
#[tokio::test]
#[serial(cwd)]
async fn cherry_pick_state_roundtrip_persists_and_clears() {
    use std::str::FromStr;

    use git_internal::hash::ObjectHash;
    use libra::command::cherry_pick::CherryPickState;

    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = ChangeDirGuard::new(temp.path());

    assert!(
        !CherryPickState::is_in_progress().await.unwrap(),
        "a fresh repo has no in-progress cherry-pick"
    );

    let orig = ObjectHash::from_str(&"a".repeat(40)).unwrap();
    let current = ObjectHash::from_str(&"b".repeat(40)).unwrap();
    let next = ObjectHash::from_str(&"c".repeat(40)).unwrap();
    let state = CherryPickState {
        head_name: "main".to_string(),
        head_orig: Some(orig),
        current_oid: current,
        stop_concluded: false,
        todo: std::collections::VecDeque::from(vec![next]),
        opts_json: "{\"x\":true}".to_string(),
    };
    state.save().await.unwrap();

    assert!(CherryPickState::is_in_progress().await.unwrap());
    let loaded = CherryPickState::load()
        .await
        .unwrap()
        .expect("state present after save");
    assert_eq!(loaded.head_name, "main");
    assert_eq!(loaded.head_orig, Some(orig));
    assert_eq!(loaded.current_oid, current);
    assert_eq!(loaded.todo, std::collections::VecDeque::from(vec![next]));
    assert_eq!(loaded.opts_json, "{\"x\":true}");

    // SAA-06: unborn-start state (`head_orig: None`) round-trips via all-zero OID.
    let unborn_state = CherryPickState {
        head_name: "unborn".to_string(),
        head_orig: None,
        current_oid: current,
        stop_concluded: false,
        todo: std::collections::VecDeque::from(vec![next]),
        opts_json: "{\"stopped_on_conflict\":true}".to_string(),
    };
    unborn_state.save().await.unwrap();
    let loaded_unborn = CherryPickState::load()
        .await
        .unwrap()
        .expect("unborn state present after save");
    assert_eq!(loaded_unborn.head_name, "unborn");
    assert_eq!(loaded_unborn.head_orig, None);
    assert_eq!(loaded_unborn.current_oid, current);

    CherryPickState::clear().await.unwrap();
    assert!(!CherryPickState::is_in_progress().await.unwrap());
    assert!(CherryPickState::load().await.unwrap().is_none());
}

// ── Batch 1b/1c: conflict sequencer (--continue/--skip/--abort/--quit) ──

/// Build a repo where cherry-picking the returned `feat` commit onto `main`
/// conflicts on `shared.txt` (base/ours/theirs all differ). HEAD on `main`.
fn cherry_pick_subject_label(oid: &str, subject: &str) -> String {
    format!("{} ({subject})", oid.chars().take(7).collect::<String>())
}

fn conflict_repo() -> (tempfile::TempDir, String) {
    let repo = cached_cherry_pick_fixture("cherry-pick-conflict", &[], || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::write(p.join("shared.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base shared", "--no-verify"], p),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], p),
            "branch",
        );
        std::fs::write(p.join("shared.txt"), "feature side\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add feat");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "feature edit", "--no-verify"], p),
            "commit feat",
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        std::fs::write(p.join("shared.txt"), "main side\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
            "commit main",
        );
        repo
    });
    let feat = cp_rev_parse(repo.path(), "feature");
    (repo, feat)
}

/// Two-commit feature sequence onto a conflicting main: `f1` conflicts on
/// `shared.txt`, `f2` cleanly adds `extra.txt`. Returns (repo, f1, f2).
fn conflict_sequence_repo() -> (tempfile::TempDir, String, String) {
    let repo = cached_cherry_pick_fixture("cherry-pick-conflict-sequence", &[], || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::write(p.join("shared.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base shared", "--no-verify"], p),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], p),
            "branch",
        );
        std::fs::write(p.join("shared.txt"), "feature side\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add f1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "f1 edit", "--no-verify"], p),
            "commit f1",
        );
        std::fs::write(p.join("extra.txt"), "extra\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add f2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "f2 add extra", "--no-verify"], p),
            "commit f2",
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        std::fs::write(p.join("shared.txt"), "main side\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
            "commit main",
        );
        repo
    });
    let revisions = libra_stdout(&["rev-parse", "feature~1", "feature"], repo.path());
    let mut revisions = revisions.lines();
    let f1 = revisions
        .next()
        .expect("conflict sequence f1 OID")
        .trim()
        .to_owned();
    let f2 = revisions
        .next()
        .expect("conflict sequence f2 OID")
        .trim()
        .to_owned();
    (repo, f1, f2)
}

/// Two commits that each conflict with `main` on a distinct file. This lets a
/// resumed cherry-pick prove that its persisted options reach the later pick.
fn rerere_conflict_sequence_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for path in ["first.txt", "second.txt"] {
        std::fs::write(p.join(path), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", path], p), "add base");
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base rerere files", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch feature",
    );
    std::fs::write(p.join("first.txt"), "feature first\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "first.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f1", "--no-verify"], p),
        "commit f1",
    );
    let f1 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("second.txt"), "feature second\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "second.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f2", "--no-verify"], p),
        "commit f2",
    );
    let f2 = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    for (path, contents) in [
        ("first.txt", "main first\n"),
        ("second.txt", "main second\n"),
    ] {
        std::fs::write(p.join(path), contents).unwrap();
        assert_cli_success(&run_libra_command(&["add", path], p), "add main change");
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main rerere changes", "--no-verify"], p),
        "commit main changes",
    );
    (repo, f1, f2)
}

/// `merge.conflictStyle = diff3` is honored by cherry-pick's line-level markers
/// (parity with `libra merge` — Git honors the config for both): the base block
/// is `||||||| parent of <abbrev7> (subject)` (HF-04 / ADR-HF-05 L8b).
#[test]
fn cherry_pick_conflict_honors_diff3_style() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    let pick = cherry_pick_subject_label(&feat, "feature edit");
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
        "set conflictStyle",
    );
    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "conflict exit");
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        body.contains(&format!("||||||| parent of {pick}\nbase\n=======\n")),
        "diff3 base block with ancestor content: {body:?}"
    );
}

/// MG-10 G8: cherry-pick consumes the same zdiff3 renderer as merge. The
/// ancestor section is present and the command pauses with resumable conflict
/// state instead of rejecting the now-supported style.
#[test]
fn cherry_pick_conflict_honors_zdiff3_style() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "zdiff3"], p),
        "set conflictStyle",
    );
    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "conflict exit");
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    let pick = cherry_pick_subject_label(&feat, "feature edit");
    assert!(
        body.contains(&format!("||||||| parent of {pick}\nbase\n=======\n")),
        "zdiff3 base block comes from the shared renderer: {body:?}"
    );
    assert!(
        body.contains("<<<<<<< HEAD") && body.contains(">>>>>>>"),
        "zdiff3 conflict retains resolvable markers: {body:?}"
    );
}

/// An unsupported `merge.conflictStyle` is a hard error raised BEFORE the
/// conflicted index/worktree state is written: no markers, no persisted
/// sequencer state (a follow-up pick is NOT blocked), worktree untouched.
#[test]
fn cherry_pick_conflict_style_invalid_rejected_before_mutation() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], p),
        "set conflictStyle",
    );
    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(128), "invalid style is fatal");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported merge.conflictStyle 'bogus'"),
        "actionable error names the bad value: {stderr}"
    );
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert_eq!(
        body, "main side\n",
        "worktree untouched — no markers, no partial reset"
    );
    // No sequencer state persisted: fixing the config lets a fresh pick proceed
    // (it conflicts normally rather than reporting an in-progress pick).
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "merge"], p),
        "fix conflictStyle",
    );
    let retry = run_libra_command(&["cherry-pick", &feat], p);
    let retry_stderr = String::from_utf8_lossy(&retry.stderr);
    assert!(
        !retry_stderr.contains("already in progress"),
        "no stale sequencer state was left behind: {retry_stderr}"
    );
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        body.contains("<<<<<<< HEAD"),
        "retry conflicts normally with markers: {body}"
    );
}

#[test]
fn cherry_pick_invalid_conflict_style_does_not_block_clean_content_merge() {
    let repo = fixture_cache::committed_repo();
    let root = repo.path();
    fs::write(root.join("shared.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "pick-side"], root), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "pick-side"], root),
        "checkout pick side",
    );
    fs::write(root.join("shared.txt"), "one\nPICK\nthree\nfour\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add pick");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "pick", "--no-verify"], root),
        "commit pick",
    );
    let picked = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );
    fs::write(root.join("shared.txt"), "one\ntwo\nthree\nMAIN\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], root),
        "commit main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "bogus"], root),
        "set invalid style",
    );

    assert_cli_success(
        &run_libra_command(&["cherry-pick", &picked], root),
        "clean content merge does not render conflict markers",
    );
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).unwrap(),
        "one\nPICK\nthree\nMAIN\n"
    );
}

/// A conflict exits 1/LBR-CONFLICT-001, writes worktree markers, and persists
/// resumable state (proven by a follow-up new pick being blocked).
#[test]
fn cherry_pick_conflict_persists_state() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "conflict exit");
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(body.contains("<<<<<<< HEAD"), "markers: {body}");
    assert!(body.contains(">>>>>>>"), "markers: {body}");
    // A new pick is now blocked → state persisted.
    let blocked = run_libra_command(&["cherry-pick", &feat], p);
    let (_h2, report2) = parse_cli_error_stderr(&blocked.stderr);
    assert_eq!(report2.error_code, "LBR-CONFLICT-002");
}

#[test]
fn cherry_pick_rerere_autoupdate_flags_override_configured_staging() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "rerere.enabled", "true"], p),
        "enable rerere",
    );

    // Seed the reusable resolution cache, then abandon the first sequence.
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1),
        "first pick conflicts"
    );
    fs::write(p.join("shared.txt"), "resolved\n").expect("write resolution");
    assert_cli_success(&run_libra_command(&["rerere"], p), "record resolution");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort seed pick",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "true"], p),
        "configure auto staging",
    );
    assert_eq!(
        run_libra_command(&["cherry-pick", "--no-rerere-autoupdate", &feat], p)
            .status
            .code(),
        Some(1),
        "explicit off still stops on the replayed conflict"
    );
    assert_eq!(
        fs::read_to_string(p.join("shared.txt")).unwrap(),
        "resolved\n"
    );
    assert!(
        !run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "explicit off must leave replayed content unstaged despite true config"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort explicit-off pick",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "false"], p),
        "configure no auto staging",
    );
    assert_eq!(
        run_libra_command(&["cherry-pick", "--rerere-autoupdate", &feat], p)
            .status
            .code(),
        Some(1),
        "explicit on still reports the replayed conflict"
    );
    assert_eq!(
        fs::read_to_string(p.join("shared.txt")).unwrap(),
        "resolved\n"
    );
    assert!(
        run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "explicit on must stage replayed content despite false config"
    );
}

#[test]
fn cherry_pick_rerere_autoupdate_off_survives_conflict_resume() {
    let (repo, f1, f2) = rerere_conflict_sequence_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "rerere.enabled", "true"], p),
        "enable rerere",
    );

    // Seed both independent conflict resolutions before starting the sequence
    // under test. The second cache entry is only encountered after --continue.
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "f1 seed conflict"
    );
    fs::write(p.join("first.txt"), "resolved first\n").unwrap();
    assert_cli_success(&run_libra_command(&["rerere"], p), "record f1 resolution");
    assert_cli_success(
        &run_libra_command(&["add", "first.txt"], p),
        "stage f1 seed",
    );
    assert_eq!(
        run_libra_command(&["cherry-pick", "--continue"], p)
            .status
            .code(),
        Some(1),
        "f2 seed conflict"
    );
    fs::write(p.join("second.txt"), "resolved second\n").unwrap();
    assert_cli_success(&run_libra_command(&["rerere"], p), "record f2 resolution");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort seed sequence",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "true"], p),
        "configure auto staging",
    );
    assert_eq!(
        run_libra_command(&["cherry-pick", "--no-rerere-autoupdate", &f1, &f2], p,)
            .status
            .code(),
        Some(1),
        "f1 replay stops unstaged"
    );
    assert_cli_success(
        &run_libra_command(&["add", "first.txt"], p),
        "manually stage f1 before the new-process continue",
    );

    // No flag is supplied to this fresh process. It must retain the original
    // explicit off choice when it reaches f2, despite config being true.
    assert_eq!(
        run_libra_command(&["cherry-pick", "--continue"], p)
            .status
            .code(),
        Some(1),
        "f2 replay stops after continue"
    );
    assert_eq!(
        fs::read_to_string(p.join("second.txt")).unwrap(),
        "resolved second\n"
    );
    assert!(
        !run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "persisted explicit off must leave f2's replayed resolution unstaged"
    );
}

/// An in-progress cherry-pick blocks a new `merge`.
#[test]
fn cherry_pick_in_progress_blocks_merge() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    let out = run_libra_command(&["merge", "feature"], p);
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "merge blocked");
}

/// An in-progress cherry-pick blocks a new `rebase`.
#[test]
fn cherry_pick_in_progress_blocks_rebase() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    let out = run_libra_command(&["rebase", "feature"], p);
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "rebase blocked");
}

/// `--abort` restores HEAD/worktree to the pre-sequence state and clears it.
#[test]
fn cherry_pick_abort_restores_head() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    let head_before = cp_rev_parse(p, "HEAD");
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    assert_cli_success(&run_libra_command(&["cherry-pick", "--abort"], p), "abort");
    assert_eq!(cp_rev_parse(p, "HEAD"), head_before, "HEAD restored");
    assert_eq!(
        std::fs::read_to_string(p.join("shared.txt")).unwrap(),
        "main side\n",
        "worktree restored, no markers"
    );
    // State cleared → a second --abort now errors with "no cherry-pick".
    let again = run_libra_command(&["cherry-pick", "--abort"], p);
    let (_h, report) = parse_cli_error_stderr(&again.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
}

/// `--quit` clears state but leaves the conflicted worktree untouched.
#[test]
fn cherry_pick_quit_clears_state_keeps_worktree() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    assert_cli_success(&run_libra_command(&["cherry-pick", "--quit"], p), "quit");
    // Worktree still has the conflict markers.
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(body.contains("<<<<<<< HEAD"), "markers kept: {body}");
    // A fresh pick is no longer blocked (state cleared) — it conflicts again.
    let out = run_libra_command(&["cherry-pick", &feat], p);
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-001",
        "not blocked, re-conflicts"
    );
}

/// `--continue` with unresolved conflicts is rejected.
#[test]
fn cherry_pick_continue_requires_resolved_index() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    // Do NOT resolve/add; continue must refuse.
    let out = run_libra_command(&["cherry-pick", "--continue"], p);
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
}

/// Resolve + add + `--continue` finishes the conflicted pick and the rest of the
/// sequence.
#[test]
fn cherry_pick_continue_resumes_sequence() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "f1 conflicts"
    );
    // Resolve the conflict and stage it.
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolved",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "continue",
    );
    // f2 was applied and the resolution stuck.
    assert!(p.join("extra.txt").exists(), "f2 applied");
    assert_eq!(
        std::fs::read_to_string(p.join("shared.txt")).unwrap(),
        "resolved\n"
    );
    // State cleared.
    let done = run_libra_command(&["cherry-pick", "--continue"], p);
    let (_h, report) = parse_cli_error_stderr(&done.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
}

/// `--skip` discards the conflicted commit and applies the rest.
#[test]
fn cherry_pick_skip_advances() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1)
    );
    assert_cli_success(&run_libra_command(&["cherry-pick", "--skip"], p), "skip");
    // f1 dropped (shared.txt stays main side), f2 applied.
    assert_eq!(
        std::fs::read_to_string(p.join("shared.txt")).unwrap(),
        "main side\n",
        "f1 discarded"
    );
    assert!(p.join("extra.txt").exists(), "f2 applied after skip");
}

/// Sequencer control flags with no in-progress state error with
/// RepoStateInvalid — except `--quit`, which is idempotent in Git (issues/528).
#[test]
fn cherry_pick_continue_without_state_errors() {
    let repo = fixture_cache::committed_repo();
    for flag in ["--continue", "--skip", "--abort"] {
        let out = run_libra_command(&["cherry-pick", flag], repo.path());
        assert_eq!(out.status.code(), Some(128), "{flag} with no state");
        let (_h, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-003", "{flag}");
        assert!(
            report.message.contains("no cherry-pick in progress"),
            "{flag}: {}",
            report.message
        );
    }
    // `--quit` is a no-op with nothing in progress: exit 0, no error envelope.
    let quit = run_libra_command(&["cherry-pick", "--quit"], repo.path());
    assert_eq!(
        quit.status.code(),
        Some(0),
        "--quit with no state must succeed: {}",
        String::from_utf8_lossy(&quit.stderr)
    );
}

/// `--continue --abort` together is a usage conflict. Libra remaps clap's
/// `ArgumentConflict` for a present subcommand to `command_usage` (129), not
/// clap's native exit 2.
#[test]
fn cherry_pick_continue_and_abort_clap_conflict() {
    let repo = fixture_cache::committed_repo();
    let out = run_libra_command(&["cherry-pick", "--continue", "--abort"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "clap mutex → command_usage: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `-n c1 c2` whose sequence conflicts does NOT persist resumable state.
#[test]
fn cherry_pick_no_commit_sequence_conflict_does_not_persist_state() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    let out = run_libra_command(&["cherry-pick", "-n", &f1, &f2], p);
    assert_eq!(out.status.code(), Some(1), "no-commit conflict");
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    // No resumable state: --continue reports nothing in progress.
    let cont = run_libra_command(&["cherry-pick", "--continue"], p);
    let (_h2, report2) = parse_cli_error_stderr(&cont.stderr);
    assert_eq!(report2.error_code, "LBR-REPO-003", "no state persisted");
}

/// Resuming from a different branch than the sequence started on is rejected.
#[test]
fn cherry_pick_continue_on_wrong_branch_rejected() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1)
    );
    // Move off the sequence branch. Discard the dirty conflict worktree first
    // (`reset --hard` leaves the cherry_pick_state row intact), then switch.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], p),
        "clear conflict worktree",
    );
    assert_cli_success(&run_libra_command(&["switch", "feature"], p), "switch away");
    let out = run_libra_command(&["cherry-pick", "--continue"], p);
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "wrong-branch rejected");
}

/// A malformed `todo` OID in the persisted state surfaces as an error, never a panic.
#[tokio::test]
async fn cherry_pick_malformed_todo_oid_errors_not_panics() {
    use libra::storage::runtime::open_git_state_store_read_write;

    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path().to_path_buf();
    // Trigger a conflict so a state row with a non-empty todo exists.
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], &p)
            .status
            .code(),
        Some(1)
    );
    // Corrupt the persisted todo OID directly in the repo store.
    let store = open_git_state_store_read_write(&p.join(".libra"))
        .await
        .expect("open repo git state store");
    let mut record = store
        .list_sequence_states()
        .await
        .expect("list sequence states")
        .into_iter()
        .find(|row| row.kind == "cherry_pick")
        .expect("expected cherry_pick sequence_state row");
    record.todo = "not-a-valid-oid".to_string();
    store
        .put_sequence_state(&record)
        .await
        .expect("corrupt todo");
    drop(store);

    let out = run_libra_command(&["cherry-pick", "--continue"], &p);
    // Must fail gracefully (non-zero), not panic/crash.
    assert_eq!(out.status.code(), Some(128), "malformed todo handled");
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "read failure, not panic");
}

// ── Batch 2: -m mainline, --ff fast-forward, --strategy reject, -S gpg-sign ──

/// Build a repo with a clean (disjoint) merge commit `M` on `main` and a `target`
/// branch sitting at the common base `C0`. Cherry-picking `M` onto `target`:
///   `-m 1` brings `other_only.txt`; `-m 2` brings `main_only.txt`.
/// Returns (repo, merge_oid). HEAD left on `target`.
fn merge_commit_repo() -> (tempfile::TempDir, String) {
    let repo = cached_cherry_pick_fixture("cherry-pick-merge-commit", &[], || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        let c0 = cp_rev_parse(p, "HEAD");
        assert_cli_success(
            &run_libra_command(&["branch", "other", &c0], p),
            "branch other",
        );
        // main side
        std::fs::write(p.join("main_only.txt"), "m\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "main_only.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
            "commit main",
        );
        // other side
        assert_cli_success(&run_libra_command(&["switch", "other"], p), "switch other");
        std::fs::write(p.join("other_only.txt"), "o\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "other_only.txt"], p),
            "add other",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "other edit", "--no-verify"], p),
            "commit other",
        );
        // merge other into main → 2-parent merge commit
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        assert_cli_success(&run_libra_command(&["merge", "other"], p), "merge other");
        // target branch at the common base
        assert_cli_success(
            &run_libra_command(&["branch", "target", &c0], p),
            "branch target",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "target"], p),
            "switch target",
        );
        repo
    });
    let merge_oid = cp_rev_parse(repo.path(), "main");
    (repo, merge_oid)
}

/// A merge commit without `-m` is rejected (MergeCommitUnsupported / 129).
#[test]
fn cherry_pick_merge_commit_without_mainline_errors() {
    let (repo, merge_oid) = merge_commit_repo();
    let out = run_libra_command(&["cherry-pick", &merge_oid], repo.path());
    assert_eq!(out.status.code(), Some(129), "merge commit needs -m");
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// `-m 1` follows parent 1 (applies the *other* side's change).
#[test]
fn cherry_pick_mainline_1_applies() {
    let (repo, merge_oid) = merge_commit_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-m", "1", &merge_oid], p),
        "cherry-pick -m 1",
    );
    assert!(p.join("other_only.txt").exists(), "-m 1 applies other side");
    assert!(!p.join("main_only.txt").exists(), "-m 1 excludes main side");
}

/// `-m 2` follows parent 2 (applies the *main* side's change).
#[test]
fn cherry_pick_mainline_2_applies() {
    let (repo, merge_oid) = merge_commit_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-m", "2", &merge_oid], p),
        "cherry-pick -m 2",
    );
    assert!(p.join("main_only.txt").exists(), "-m 2 applies main side");
    assert!(
        !p.join("other_only.txt").exists(),
        "-m 2 excludes other side"
    );
}

/// `-m 3` on a 2-parent merge is out of range (CliInvalidArguments / 129).
#[test]
fn cherry_pick_mainline_out_of_range_errors() {
    let (repo, merge_oid) = merge_commit_repo();
    let out = run_libra_command(&["cherry-pick", "-m", "3", &merge_oid], repo.path());
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// SAA-04 / Git >= 2.21: `-m 2` on a single-parent commit is rejected
/// (`LBR-CLI-002` / 129), whereas `-m 1` succeeds on single-parent commits.
#[test]
fn cherry_pick_mainline_on_non_merge_errors() {
    let (repo, feat) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    let out = run_libra_command(&["cherry-pick", "-m", "2", &feat], repo.path());
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");

    let ok = run_libra_command(&["cherry-pick", "-m", "1", &feat], repo.path());
    assert_cli_success(&ok, "-m 1 on single-parent commit succeeds per Git >= 2.21");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("f.txt")).unwrap(),
        "feat\n"
    );
}

/// `--ff` fast-forwards HEAD to a direct child without a new commit (no hash drift).
#[test]
fn cherry_pick_ff_advances_head() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let c0 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("ff.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ff.txt"], p), "add ff");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ff child", "--no-verify"], p),
        "commit ff",
    );
    let c1 = cp_rev_parse(p, "HEAD");
    // A branch sitting at C0 (the parent of C1).
    assert_cli_success(
        &run_libra_command(&["branch", "ffbranch", &c0], p),
        "branch",
    );
    assert_cli_success(&run_libra_command(&["switch", "ffbranch"], p), "switch");

    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--ff", &c1], p),
        "cherry-pick --ff",
    );
    // HEAD advanced to C1 itself (same OID — no rewrite), and the file is present.
    assert_eq!(
        cp_rev_parse(p, "HEAD"),
        c1,
        "fast-forwarded to the picked commit"
    );
    assert!(p.join("ff.txt").exists());
}

/// `--strategy <name>` is rejected as unsupported (LBR-UNSUPPORTED-001 / 128).
#[test]
fn cherry_pick_unsupported_strategy_rejected() {
    let (repo, feat) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    let out = run_libra_command(
        &["cherry-pick", "--strategy", "recursive", &feat],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
}

/// `-S/--gpg-sign` routes through the vault signing chain (reused from merge).
/// The libra vault auto-provisions a signing key, so signing succeeds — and
/// since the code path errors when the vault yields no signature, a clean exit
/// proves the commit was actually signed; the commit carries a signature block.
#[test]
fn cherry_pick_default_unsigned_with_vault_key() {
    let repo = tempdir().expect("create fresh repo for CS-02a AC4");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "default libra init");
    configure_identity_via_cli(p);
    // Confirm the vault PGP key exists and `vault.signing` is unset.
    assert_cli_success(
        &run_libra_command(&["config", "get", "vault.gpg.pubkey"], p),
        "vault key must exist after default init",
    );
    let cfg = run_libra_command(&["config", "--list"], p);
    assert_cli_success(&cfg, "config --list");
    assert!(
        !String::from_utf8_lossy(&cfg.stdout)
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "vault.signing must be unset on a fresh repo"
    );

    std::fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join("feat.txt"), "feat\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "feat.txt"], p), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature change", "--no-verify"], p),
        "commit feat",
    );
    let feat = cp_rev_parse(p, "HEAD");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch back to main",
    );

    assert_cli_success(
        &run_libra_command(&["cherry-pick", &feat], p),
        "cherry-pick feature commit without signing config",
    );
    let body = cp_raw_head_commit(p);
    assert!(
        !body.contains("gpgsig ") && !body.contains("-----BEGIN PGP SIGNATURE-----"),
        "CS-02a AC4: default cherry-pick without signing config must not contain gpgsig: {body}"
    );
}

#[test]
fn cherry_pick_gpg_sign_via_vault_succeeds() {
    let (repo, feat) = repo_with_feature_commit("f.txt", "feat\n", "feature work");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-S", &feat], repo.path()),
        "cherry-pick -S signs via vault",
    );
    let body = cp_raw_head_commit(repo.path());
    assert!(
        body.contains("-----BEGIN PGP SIGNATURE-----"),
        "cherry-pick -S must write a signed commit: {body}"
    );
}

/// `-S` survives the conflict sequencer: commits finalized via `--continue` are
/// still signed (the `gpg_sign` option round-trips through `cherry_pick_state`).
#[test]
fn cherry_pick_continue_retains_gpg_sign() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    // -S sequence; f1 conflicts (no commit yet, so no signing at conflict time).
    assert_eq!(
        run_libra_command(&["cherry-pick", "-S", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "f1 conflicts"
    );
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolved",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "continue",
    );
    // HEAD = f2's resumed commit; HEAD~1 = f1's finalized commit. Both must be
    // signed — proving `gpg_sign` was not dropped on resume.
    let head_body = cp_raw_head_commit(p);
    assert!(
        head_body.contains("-----BEGIN PGP SIGNATURE-----"),
        "resumed commit must stay signed: {head_body}"
    );
    let prev = run_libra_command_with_stdin(&["cat-file", "--batch"], p, "HEAD~1\n");
    assert_cli_success(&prev, "cat-file --batch HEAD~1");
    let prev_body = String::from_utf8_lossy(&prev.stdout);
    assert!(
        prev_body.contains("-----BEGIN PGP SIGNATURE-----"),
        "finalized conflicted commit must stay signed: {prev_body}"
    );
}

/// A non-conflict hard error part-way through a resumed sequence leaves the
/// sequencer pointing at the failing commit (not the stale pre-resume one), so
/// a follow-up `--skip` correctly drops just that commit and finishes.
#[test]
fn cherry_pick_resume_nonconflict_error_keeps_accurate_state() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("shared.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base shared", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    // f1: conflicting edit
    std::fs::write(p.join("shared.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f1", "--no-verify"], p),
        "commit f1",
    );
    let f1 = cp_rev_parse(p, "HEAD");
    // f2: clean (adds extra.txt)
    std::fs::write(p.join("extra.txt"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f2", "--no-verify"], p),
        "commit f2",
    );
    let f2 = cp_rev_parse(p, "HEAD");
    // f3: originally-empty → hard EmptyCommit error when picked without --allow-empty
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "f3 empty", "--no-verify"],
            p,
        ),
        "commit f3 empty",
    );
    let f3 = cp_rev_parse(p, "HEAD");
    // main diverges on shared.txt
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );

    // Pick all three → f1 conflicts.
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2, &f3], p)
            .status
            .code(),
        Some(1),
        "f1 conflicts"
    );
    // Resolve f1 + continue → f2 applies cleanly, f3 hard-errors (empty commit).
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolved",
    );
    let cont = run_libra_command(&["cherry-pick", "--continue"], p);
    assert_eq!(cont.status.code(), Some(129), "f3 empty-commit hard error");
    assert!(p.join("extra.txt").exists(), "f2 applied before f3 failed");

    // State must now point at f3 (todo empty). `--skip` drops f3 and finishes —
    // if state were stale (pointing at f1), this would mis-recover.
    assert_cli_success(&run_libra_command(&["cherry-pick", "--skip"], p), "skip f3");
    // Sequence complete → state cleared.
    let after = run_libra_command(&["cherry-pick", "--skip"], p);
    let (_h, report) = parse_cli_error_stderr(&after.stderr);
    assert_eq!(
        report.error_code, "LBR-REPO-003",
        "state cleared after skip"
    );
}

/// `--empty=<mode>` controls a pick that becomes redundant against HEAD after
/// replay: `drop` skips it (HEAD unchanged), `stop` (default) halts, `keep`
/// records the empty commit. An invalid mode is a usage error.
#[tokio::test]
#[serial(cwd)]
async fn test_cherry_pick_empty_modes() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let _guard = ChangeDirGuard::new(p);

    // feature: add line X to shared.txt.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch feature",
    );
    std::fs::write(p.join("shared.txt"), "base\nX\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add on feature",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add X", "--no-verify"], p),
        "feature commit",
    );
    let feature_commit = Head::current_commit()
        .await
        .expect("feature commit")
        .to_string();

    // main: make the IDENTICAL change, so cherry-picking feature's commit is
    // redundant (the resulting tree equals HEAD's).
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "base\nX\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add on main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main also adds X", "--no-verify"], p),
        "main commit",
    );
    let main_tip = Head::current_commit().await.expect("main tip");

    // --empty=drop: skip the redundant commit; HEAD must not move, and the
    // "dropping … patch contents already upstream" notice names the real subject.
    let drop = run_libra_command(&["cherry-pick", "--empty=drop", &feature_commit], p);
    assert_cli_success(&drop, "--empty=drop succeeds");
    assert_eq!(
        Head::current_commit().await.expect("HEAD"),
        main_tip,
        "--empty=drop leaves HEAD unmoved"
    );
    let drop_out = String::from_utf8_lossy(&drop.stdout);
    assert!(
        drop_out.contains("dropping")
            && drop_out.contains("add X")
            && drop_out.contains("already upstream"),
        "--empty=drop reports the dropped commit: {drop_out}"
    );

    // --empty=stop (the default) halts as a resumable stop (ADR-SA-01).
    let stop = run_libra_command(&["cherry-pick", "--empty=stop", &feature_commit], p);
    assert_eq!(stop.status.code(), Some(1), "--empty=stop exits 1");
    assert!(
        String::from_utf8_lossy(&stop.stderr).contains("The previous cherry-pick is now empty"),
        "--empty=stop explains the emptiness"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "--abort clears the empty stop",
    );

    // --empty=keep: record the empty commit; HEAD advances.
    let keep = run_libra_command(&["cherry-pick", "--empty=keep", &feature_commit], p);
    assert_cli_success(&keep, "--empty=keep succeeds");
    assert_ne!(
        Head::current_commit().await.expect("HEAD"),
        main_tip,
        "--empty=keep records the (empty) commit, advancing HEAD"
    );

    // Invalid mode is a usage error (exit 129) naming the bad value.
    let bogus = run_libra_command(&["cherry-pick", "--empty=bogus", &feature_commit], p);
    assert_eq!(
        bogus.status.code(),
        Some(129),
        "invalid --empty mode exits 129"
    );
    assert!(
        String::from_utf8_lossy(&bogus.stderr).contains("--empty"),
        "the error names --empty"
    );
}

/// `--empty=drop` survives a conflict + `--continue`: the mode round-trips through
/// the sequencer state, so a LATER commit in the sequence that becomes redundant
/// is dropped (not stopped on) when the resume reaches it.
#[test]
fn cherry_pick_empty_drop_survives_conflict_resume() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("shared.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base shared", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch feature",
    );

    // f1: conflicting edit to shared.txt.
    std::fs::write(p.join("shared.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f1", "--no-verify"], p),
        "commit f1",
    );
    let f1 = cp_rev_parse(p, "HEAD");

    // f2: add redundant.txt=R — main will already have the identical file, so this
    // pick becomes redundant against HEAD after f1 lands.
    std::fs::write(p.join("redundant.txt"), "R\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "redundant.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f2 add R", "--no-verify"], p),
        "commit f2",
    );
    let f2 = cp_rev_parse(p, "HEAD");

    // main: conflict on shared.txt AND already add the identical redundant.txt.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add main edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main edit",
    );
    std::fs::write(p.join("redundant.txt"), "R\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "redundant.txt"], p),
        "add main R",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main adds R", "--no-verify"], p),
        "commit main R",
    );

    // Pick f1, f2 with --empty=drop → f1 conflicts and halts.
    assert_eq!(
        run_libra_command(&["cherry-pick", "--empty=drop", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "f1 conflicts"
    );

    // Resolve f1 and continue: f1 commits, then the resume reaches f2 — which is
    // redundant — and (because --empty=drop round-tripped through the state) drops
    // it rather than halting. The sequence completes.
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolved",
    );
    let cont = run_libra_command(&["cherry-pick", "--continue"], p);
    assert_cli_success(&cont, "--continue drops the redundant f2 and finishes");
    let cont_out = String::from_utf8_lossy(&cont.stdout);
    assert!(
        cont_out.contains("dropping") && cont_out.contains("already upstream"),
        "the resumed redundant f2 is reported as dropped: {cont_out}"
    );

    // State cleared (sequence complete): another sequencer control errors.
    let after = run_libra_command(&["cherry-pick", "--continue"], p);
    let (_h, report) = parse_cli_error_stderr(&after.stderr);
    assert_eq!(
        report.error_code, "LBR-REPO-003",
        "state cleared after resume"
    );
}

/// A modify/modify conflict on one line of a multi-line file produces LINE-LEVEL
/// conflict markers (matching Git): the shared context lines stay OUTSIDE the
/// `<<<<<<< / ======= / >>>>>>>` region, which only encloses the diverging line.
/// This would fail under the old whole-file presentation (which wrapped every
/// line of each side inside the markers).
#[test]
fn cherry_pick_conflict_is_line_level() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("shared.txt"), "top\nl1\nl2\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    std::fs::write(p.join("shared.txt"), "top\nl1\nFEATURE\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature edit", "--no-verify"], p),
        "commit feat",
    );
    let feat = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "top\nl1\nMAIN\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );

    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "conflict exits 1");
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();

    // Shared context is OUTSIDE the conflict region (line-level, like Git).
    assert!(
        body.starts_with("top\nl1\n<<<<<<< HEAD\n"),
        "shared prefix precedes the markers: {body:?}"
    );
    assert!(
        body.ends_with("l3\nbottom\n"),
        "shared suffix follows the markers: {body:?}"
    );
    // The "ours" region encloses ONLY the diverging line, not the whole file.
    let ours = body
        .split_once("<<<<<<< HEAD\n")
        .and_then(|(_, rest)| rest.split_once("\n======="))
        .map(|(mid, _)| mid)
        .expect("conflict region present");
    assert_eq!(
        ours, "MAIN",
        "ours hunk is just the diverging line: {body:?}"
    );
    assert!(
        body.contains("\nFEATURE\n"),
        "theirs hunk present: {body:?}"
    );
    // Whole-file would have put the shared lines inside the markers.
    assert!(
        !ours.contains("top") && !ours.contains("bottom"),
        "shared lines must not be inside the conflict region: {body:?}"
    );
}

/// lore.md 2.6 symmetric mutex: an in-progress cherry-pick conflict blocks a
/// NEW merge / revert / rebase with LBR-CONFLICT-002, while the cherry-pick's
/// own --continue/--abort stay available.
#[test]
fn cherry_pick_in_progress_blocks_other_sequences() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path().to_path_buf();
    // Pause on a conflict.
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], &p)
            .status
            .code(),
        Some(1),
        "cherry-pick conflicts and pauses"
    );
    // A NEW sequence of a DIFFERENT kind is refused, naming the blocking op.
    for argv in [
        vec!["merge", "feature"],
        vec!["revert", "HEAD"],
        vec!["rebase", "feature"],
    ] {
        let out = run_libra_command(&argv, &p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{argv:?} must be blocked by the in-progress cherry-pick"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cherry-pick") && stderr.contains("LBR-CONFLICT-002"),
            "{argv:?} names the blocking op + typed code: {stderr}"
        );
    }
    // The cherry-pick's own --abort is NOT blocked.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], &p),
        "own --abort stays available",
    );
    // After abort, a fresh sequence starts cleanly.
    let after = run_libra_command(&["revert", "HEAD", "--no-edit"], &p);
    assert_eq!(after.status.code(), Some(0), "sequence clear after abort");
}

/// Everything an ADR-HF-04 refusal must leave untouched (GC-HF-02): index bytes,
/// HEAD, refs, unmerged entries, reflog and `sequence_state` rows, sequencer
/// sidecar files (absent vs bytes), and every worktree file outside `.libra`.
#[derive(Debug, PartialEq)]
pub(crate) struct RefusalSnapshot {
    pub(crate) index: Vec<u8>,
    pub(crate) head: String,
    pub(crate) refs: String,
    pub(crate) unmerged: String,
    pub(crate) reflog: Vec<String>,
    pub(crate) sequence_state: Vec<String>,
    pub(crate) sidecars: std::collections::BTreeMap<&'static str, Option<Vec<u8>>>,
    pub(crate) worktree: std::collections::BTreeMap<PathBuf, Vec<u8>>,
}

/// Rows of a repository metadata table rendered deterministically across
/// backends, so any insert, update or delete changes the result.
pub(crate) fn repo_table_rows(repo: &std::path::Path, table: &str) -> Vec<String> {
    use libra::storage::runtime::{open_git_state_store_read_only, open_git_store_read_only};

    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        match table {
            "reflog" => {
                let store = open_git_store_read_only(&storage_dir)
                    .await
                    .expect("open repo git store");
                store
                    .list_all_reflogs()
                    .await
                    .expect("read reflog rows")
                    .into_iter()
                    .map(|r| {
                        format!(
                            "{}|{}|{}|{}|{}|{}|{}|{}|{}",
                            r.id,
                            r.ref_name,
                            r.worktree_id.as_deref().unwrap_or(""),
                            r.old_oid,
                            r.new_oid,
                            r.committer_name,
                            r.committer_email,
                            r.timestamp,
                            r.message
                        )
                    })
                    .collect()
            }
            "sequence_state" => {
                let store = open_git_state_store_read_only(&storage_dir)
                    .await
                    .expect("open repo git state store");
                store
                    .list_sequence_states()
                    .await
                    .expect("read sequence_state rows")
                    .into_iter()
                    .map(|r| {
                        format!(
                            "{}|{}|{}|{}|{}|{}|{}|{}",
                            r.worktree_id,
                            r.kind,
                            r.head_name,
                            r.head_orig,
                            r.current_oid,
                            r.todo,
                            r.payload,
                            r.updated_at
                        )
                    })
                    .collect()
            }
            other => panic!("unsupported repo_table_rows table: {other}"),
        }
    })
}

fn worktree_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    files: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
) {
    for entry in std::fs::read_dir(dir).expect("read worktree dir") {
        let path = entry.expect("worktree entry").path();
        if path.file_name().is_some_and(|name| name == ".libra") {
            continue;
        }
        if path.is_dir() {
            worktree_files(root, &path, files);
        } else {
            let relative = path
                .strip_prefix(root)
                .expect("relative path")
                .to_path_buf();
            files.insert(relative, std::fs::read(&path).expect("read worktree file"));
        }
    }
}

pub(crate) fn refusal_snapshot(p: &std::path::Path) -> RefusalSnapshot {
    let text =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).to_string();
    let index = std::fs::read(p.join(".libra/index")).expect("read index");
    let sidecars = [
        "CHERRY_PICK_MSG",
        "REVERT_EDITMSG",
        "COMMIT_EDITMSG",
        "revert-state.json",
    ]
    .into_iter()
    .map(|name| (name, std::fs::read(p.join(".libra").join(name)).ok()))
    .collect();
    let mut worktree = std::collections::BTreeMap::new();
    worktree_files(p, p, &mut worktree);
    RefusalSnapshot {
        index,
        head: text(&["rev-parse", "HEAD"]),
        refs: text(&["show-ref"]),
        unmerged: text(&["ls-files", "-u"]),
        reflog: repo_table_rows(p, "reflog"),
        sequence_state: repo_table_rows(p, "sequence_state"),
        sidecars,
        worktree,
    }
}

/// `conflict_repo` plus two clean commits on `clean` (children of `main`), then a
/// single-commit `--no-commit` pick of the conflicting feature commit. That stop is
/// M-UNMERGED U5 and leaves `shared.txt` unmerged with no sequence state.
fn unmerged_index_repo() -> (tempfile::TempDir, String, String) {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "clean"], p),
        "branch clean",
    );
    for (file, msg) in [("c1.txt", "clean one"), ("c2.txt", "clean two")] {
        std::fs::write(p.join(file), format!("{msg}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add clean");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit clean",
        );
    }
    let clean1 = cp_rev_parse(p, "HEAD~1");
    let clean2 = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    // U5: the single-commit `-n` conflict is terminal and points at `libra add`.
    let stop = run_libra_command(&["cherry-pick", "-n", &feat], p);
    assert_eq!(stop.status.code(), Some(1), "no-commit conflict exit");
    let (human, report) = parse_cli_error_stderr(&stop.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(!human.contains("multi-commit"), "U5 wording: {human}");
    assert!(
        !human.contains("--continue"),
        "U5 must not point at --continue: {human}"
    );
    assert!(human.contains("libra add"), "U5 guidance: {human}");
    let unmerged =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-u"], p).stdout).to_string();
    assert!(
        unmerged.contains("shared.txt"),
        "the fixture must leave an unmerged index: {unmerged}"
    );
    (repo, clean1, clean2)
}

/// M-UNMERGED U2-U7 (ADR-HF-04): on an unmerged index every new pick form refuses
/// to start with exit 128 / `LBR-CONFLICT-001`, names the conflicted path, and
/// writes nothing (GC-HF-02).
#[test]
fn test_cherry_pick_refuses_unmerged_index_matrix() {
    let (repo, clean1, clean2) = unmerged_index_repo();
    let p = repo.path();
    let before = refusal_snapshot(p);
    let rows: [(&str, Vec<&str>); 4] = [
        ("U2", vec!["cherry-pick", clean1.as_str()]),
        ("U3", vec!["cherry-pick", "-n", clean1.as_str()]),
        ("U4", vec!["cherry-pick", clean1.as_str(), clean2.as_str()]),
        ("U7", vec!["cherry-pick", "--ff", clean1.as_str()]),
    ];
    for (row, args) in rows {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{row} exit: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-001", "{row}");
        assert!(
            human.contains("index has unmerged entries"),
            "{row}: {human}"
        );
        assert!(
            human.contains("unmerged paths: shared.txt"),
            "{row}: {human}"
        );
        assert_eq!(refusal_snapshot(p), before, "{row} must not write");
    }

    // U6: JSON mode emits only the error envelope.
    let out = run_libra_command(&["cherry-pick", "--json", &clean1], p);
    assert_eq!(out.status.code(), Some(128), "U6 exit");
    assert!(
        out.stdout.is_empty(),
        "U6 stdout must carry no data: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(refusal_snapshot(p), before, "U6 must not write");

    // No refusal claimed a cherry-pick sequence.
    let abort = run_libra_command(&["cherry-pick", "--abort"], p);
    let (_human, report) = parse_cli_error_stderr(&abort.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "no sequence may exist");
    assert_eq!(refusal_snapshot(p), before);
}

/// Fixture for M-UNMERGED U8-U10: `feature` adds `new.txt` (and, when
/// `conflicting`, also edits `shared.txt` against `main`); `main` then holds an
/// untracked `new.txt` that the pick would overwrite.
fn untracked_collision_repo(conflicting: bool) -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let stage = |file: &str, content: &str| {
        std::fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
    };
    let commit = |msg: &str| {
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    stage("shared.txt", "base\n");
    commit("base shared");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    stage("new.txt", "feature\n");
    if conflicting {
        stage("shared.txt", "feature side\n");
    }
    commit("feature adds new.txt");
    let feat = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    if conflicting {
        stage("shared.txt", "main side\n");
        commit("main edit");
    }
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    (repo, feat)
}

/// M-UNMERGED U8-U10 (ADR-HF-04): a pick that would overwrite an untracked file
/// is refused with exit 128 / `LBR-CONFLICT-001` before any index, worktree, ref,
/// reflog or sequence write, on the commit, `--no-commit` and conflict paths.
#[test]
fn test_cherry_pick_refuses_untracked_overwrite_before_any_write() {
    for (row, conflicting, no_commit) in [
        ("U8", false, false),
        ("U9", false, true),
        ("U10", true, false),
    ] {
        let (repo, feat) = untracked_collision_repo(conflicting);
        let p = repo.path();
        let before = refusal_snapshot(p);
        let mut args = vec!["cherry-pick"];
        if no_commit {
            args.push("-n");
        }
        args.push(feat.as_str());
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{row} exit: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-001", "{row}");
        assert!(
            human.contains("untracked working tree file would be overwritten: new.txt"),
            "{row}: {human}"
        );
        assert!(!human.contains("--continue"), "{row}: {human}");
        assert_eq!(refusal_snapshot(p), before, "{row} must not write");
        let abort = run_libra_command(&["cherry-pick", "--abort"], p);
        let (_human, report) = parse_cli_error_stderr(&abort.stderr);
        assert_eq!(
            report.error_code, "LBR-REPO-003",
            "{row}: no sequence may exist"
        );
    }
}

fn head_paths(p: &std::path::Path) -> String {
    String::from_utf8_lossy(&run_libra_command(&["ls-tree", "-r", "--name-only", "HEAD"], p).stdout)
        .to_string()
}

fn status_text(p: &std::path::Path) -> String {
    let out = run_libra_command(&["status"], p);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// M-UNMERGED U11-U14 (ADR-HF-04): `--ff` refuses an untracked overwrite before its
/// reset; a sequence whose later commit would overwrite an untracked file stops
/// before that commit with its state saved, and `--continue` then re-attempts the
/// commit instead of recording the untouched index as it.
#[test]
fn test_cherry_pick_untracked_overwrite_on_ff_and_sequences() {
    // U11: fast-forward onto a direct child.
    let (repo, feat) = untracked_collision_repo(false);
    let p = repo.path();
    let before = refusal_snapshot(p);
    let out = run_libra_command(&["cherry-pick", "--ff", &feat], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "U11 exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "U11");
    assert!(
        human.contains("untracked working tree file would be overwritten: new.txt"),
        "U11: {human}"
    );
    assert_eq!(refusal_snapshot(p), before, "U11 must not write");

    // U12 / U13: resuming through --continue or --skip.
    for (row, verb) in [("U12", "--continue"), ("U13", "--skip")] {
        let (repo, f1, f2) = conflict_sequence_repo();
        let p = repo.path();
        assert_eq!(
            run_libra_command(&["cherry-pick", &f1, &f2], p)
                .status
                .code(),
            Some(1),
            "{row} setup"
        );
        std::fs::write(p.join("extra.txt"), "mine\n").unwrap();
        if verb == "--continue" {
            std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
            assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
        }
        let stop = run_libra_command(&["cherry-pick", verb], p);
        assert_eq!(
            stop.status.code(),
            Some(128),
            "{row} stop: {}",
            String::from_utf8_lossy(&stop.stderr)
        );
        let (human, report) = parse_cli_error_stderr(&stop.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-001", "{row}");
        assert!(
            human.contains("untracked working tree file would be overwritten: extra.txt"),
            "{row}: {human}"
        );
        assert!(
            human.contains("libra cherry-pick --continue"),
            "{row}: {human}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("extra.txt")).unwrap(),
            "mine\n",
            "{row}: file kept"
        );
        assert!(
            !head_paths(p).contains("extra.txt"),
            "{row}: stopped commit not applied"
        );
        assert!(
            status_text(p).contains("cherry-pick in progress"),
            "{row}: sequence kept"
        );
        std::fs::remove_file(p.join("extra.txt")).unwrap();
        assert_cli_success(
            &run_libra_command(&["cherry-pick", "--continue"], p),
            "re-attempt",
        );
        assert!(
            head_paths(p).contains("extra.txt"),
            "{row}: --continue must apply the stopped commit"
        );
        assert!(
            !status_text(p).contains("cherry-pick in progress"),
            "{row}: sequence finished"
        );
    }

    // U14: a fresh two-commit pick whose second commit collides.
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    for (file, msg) in [("c1.txt", "adds c1"), ("new.txt", "adds new")] {
        std::fs::write(p.join(file), format!("{msg}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    }
    let c1 = cp_rev_parse(p, "HEAD~1");
    let c2 = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let out = run_libra_command(&["cherry-pick", &c1, &c2], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "U14 exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (human, _report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        human.contains("libra cherry-pick --continue"),
        "U14: {human}"
    );
    assert!(
        head_paths(p).contains("c1.txt") && !head_paths(p).contains("new.txt"),
        "U14: stop after c1"
    );
    assert!(
        status_text(p).contains("cherry-pick in progress"),
        "U14: sequence kept"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("new.txt")).unwrap(),
        "mine\n",
        "U14: file kept"
    );
    std::fs::remove_file(p.join("new.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "U14 re-attempt",
    );
    assert!(
        head_paths(p).contains("new.txt"),
        "U14: --continue must apply the stopped commit"
    );
}

/// A repository whose `feature` branch adds each file in its own commit (the
/// first on top of `main`); returns the commit ids with `main` checked out.
fn feature_commits_repo(files: &[&str]) -> (tempfile::TempDir, Vec<String>) {
    let inputs: Vec<&[u8]> = files.iter().map(|f| f.as_bytes()).collect();
    let repo = cached_cherry_pick_fixture("cherry-pick-feature-commits", &inputs, || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], p),
            "branch",
        );
        for file in files {
            std::fs::write(p.join(file), format!("{file}\n")).unwrap();
            assert_cli_success(&run_libra_command(&["add", file], p), "add");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", &format!("adds {file}"), "--no-verify"], p),
                "commit",
            );
        }
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        repo
    });
    let ids: Vec<String> = libra_stdout(&["rev-list", "--reverse", "main..feature"], repo.path())
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(ids.len(), files.len(), "feature_commits_repo commit count");
    (repo, ids)
}

fn log_subjects(p: &std::path::Path) -> Vec<String> {
    String::from_utf8_lossy(&run_libra_command(&["log", "--format=%s"], p).stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn run_interrupted_after_head_move(args: &[&str], p: &std::path::Path) -> std::process::Output {
    let out = spawn_libra_command_with_env(
        args,
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_HEAD", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for interrupted libra");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("test-injected cherry-pick interruption"),
        "failpoint must fire: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// M-UNMERGED U15-U16 (ADR-HF-04): a pick that lands moves the sequence row past
/// itself in the HEAD transaction, so an interruption right after HEAD moves
/// never makes `--continue` replay it.
#[test]
fn test_cherry_pick_interrupted_after_head_move_does_not_replay() {
    // U15: a resumed pick lands, then the run is interrupted.
    let (repo, ids) = feature_commits_repo(&["c1.txt", "new.txt", "c3.txt"]);
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let stop = run_libra_command(
        &["cherry-pick", "--empty=keep", &ids[0], &ids[1], &ids[2]],
        p,
    );
    assert_eq!(
        stop.status.code(),
        Some(128),
        "U15 stop: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    std::fs::remove_file(p.join("new.txt")).unwrap();
    run_interrupted_after_head_move(&["cherry-pick", "--continue"], p);
    assert!(
        head_paths(p).contains("new.txt"),
        "U15: landed before the cut"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "U15 resume",
    );
    let subjects = log_subjects(p);
    assert_eq!(
        subjects.iter().filter(|s| *s == "adds new.txt").count(),
        1,
        "U15: the landed pick must not be replayed: {subjects:?}"
    );
    assert!(head_paths(p).contains("c3.txt"), "U15: the rest applied");
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "U15 done"
    );

    // U16: a resolved conflict is finalized, then the run is interrupted.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", "--empty=keep", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "U16 conflict"
    );
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
    let before = log_subjects(p).len();
    run_interrupted_after_head_move(&["cherry-pick", "--continue"], p);
    assert_eq!(log_subjects(p).len(), before + 1, "U16: resolution landed");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "U16 resume",
    );
    assert_eq!(
        log_subjects(p).len(),
        before + 2,
        "U16: the resolution must not be recorded twice: {:?}",
        log_subjects(p)
    );
    assert!(head_paths(p).contains("extra.txt"), "U16: f2 applied");
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "U16 done"
    );
}

/// M-UNMERGED U17 (ADR-HF-04): a `--no-commit` run whose later commit would
/// overwrite an untracked file keeps the earlier pick staged, writes no sequence,
/// and the remaining commit can be picked again once the file is moved.
#[test]
fn test_cherry_pick_no_commit_partial_untracked_stop() {
    let (repo, ids) = feature_commits_repo(&["c1.txt", "new.txt"]);
    let p = repo.path();
    let head = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let out = run_libra_command(&["cherry-pick", "-n", &ids[0], &ids[1]], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "U17 exit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "U17");
    assert!(
        human.contains("earlier picks of this '--no-commit' run stay staged"),
        "U17: {human}"
    );
    assert!(!human.contains("--continue"), "U17: {human}");
    assert_eq!(cp_rev_parse(p, "HEAD"), head, "U17: HEAD unchanged");
    assert_eq!(
        std::fs::read_to_string(p.join("new.txt")).unwrap(),
        "mine\n",
        "U17: file kept"
    );
    let staged = |p: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["ls-files"], p).stdout).to_string()
    };
    let listed = staged(p);
    assert!(
        listed.lines().any(|l| l == "c1.txt") && !listed.lines().any(|l| l == "new.txt"),
        "U17: c1 staged, new.txt not: {listed}"
    );
    let abort = run_libra_command(&["cherry-pick", "--abort"], p);
    let (_human, report) = parse_cli_error_stderr(&abort.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "U17: no sequence");

    std::fs::remove_file(p.join("new.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-n", &ids[1]], p),
        "U17: pick the remaining commit again",
    );
    let listed = staged(p);
    assert!(
        listed.lines().any(|l| l == "c1.txt") && listed.lines().any(|l| l == "new.txt"),
        "U17: both picks staged: {listed}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), head, "U17: still uncommitted");
}

fn run_interrupted_after_control_reset(args: &[&str], p: &std::path::Path) -> std::process::Output {
    let out = spawn_libra_command_with_env(
        args,
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_CONTROL_RESET", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for interrupted libra");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("test-injected cherry-pick interruption after the control reset"),
        "failpoint must fire: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// M-CRASH X1-X4 (#477 HF-31): an interruption between a pick's HEAD move and
/// its sequence row, or between a `--skip`/`--abort` reset and its row change,
/// neither loses the remaining commits, replays a landed one, nor lets
/// `--continue` commit the reset index.
#[test]
fn test_cherry_pick_sequence_survives_interruption_matrix() {
    // X1 / X2: a fresh three-commit pick (plain, then `--ff` along a direct-child
    // chain) is interrupted right after its first commit lands.
    for (row, ff) in [("X1", false), ("X2", true)] {
        for finish in ["--continue", "--abort"] {
            let (repo, ids) = feature_commits_repo(&["c1.txt", "c2.txt", "c3.txt"]);
            let p = repo.path();
            let start = cp_rev_parse(p, "HEAD");
            let mut args = vec!["cherry-pick"];
            if ff {
                args.push("--ff");
            }
            args.extend(ids.iter().map(String::as_str));
            run_interrupted_after_head_move(&args, p);
            assert!(
                head_paths(p).contains("c1.txt"),
                "{row}: the first commit landed"
            );
            assert!(
                status_text(p).contains("cherry-pick in progress"),
                "{row}: the sequence survives the interruption"
            );
            assert_cli_success(
                &run_libra_command(&["cherry-pick", finish], p),
                &format!("{row} {finish}"),
            );
            if finish == "--continue" {
                if ff {
                    assert_eq!(
                        cp_rev_parse(p, "HEAD"),
                        ids[2],
                        "{row}: --continue keeps --ff, ending at the last commit itself"
                    );
                }
                let subjects = log_subjects(p);
                for file in ["c1.txt", "c2.txt", "c3.txt"] {
                    let subject = format!("adds {file}");
                    assert_eq!(
                        subjects.iter().filter(|s| **s == subject).count(),
                        1,
                        "{row}: {file} applied exactly once: {subjects:?}"
                    );
                }
            } else {
                assert_eq!(
                    cp_rev_parse(p, "HEAD"),
                    start,
                    "{row}: --abort restores the start"
                );
            }
            assert!(
                !status_text(p).contains("cherry-pick in progress"),
                "{row} {finish}: finished"
            );
        }
    }

    // X3: `--skip` is interrupted after resetting the conflicted pick.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "X3 conflict"
    );
    let before = log_subjects(p);
    run_interrupted_after_control_reset(&["cherry-pick", "--skip"], p);
    let refused = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(
        !refused.status.success(),
        "X3: --continue must refuse after an interrupted --skip: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let (human, report) = parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "X3: {human}");
    assert!(human.contains("libra cherry-pick --skip"), "X3: {human}");
    assert_eq!(
        log_subjects(p),
        before,
        "X3: no commit is made from the reset index"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "X3 re-run --skip",
    );
    assert!(head_paths(p).contains("extra.txt"), "X3: the rest applied");
    assert!(
        !log_subjects(p).iter().any(|s| s == "f1 edit"),
        "X3: the skipped commit is not recorded"
    );
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X3 done"
    );

    // X4: `--abort` is interrupted after resetting HEAD to the start.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    let start = cp_rev_parse(p, "HEAD");
    assert_eq!(
        run_libra_command(&["cherry-pick", &f2, &f1], p)
            .status
            .code(),
        Some(1),
        "X4: f2 lands, then f1 conflicts"
    );
    assert_ne!(
        cp_rev_parse(p, "HEAD"),
        start,
        "X4: HEAD moved before the stop"
    );
    run_interrupted_after_control_reset(&["cherry-pick", "--abort"], p);
    let refused = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(
        !refused.status.success(),
        "X4: --continue must refuse after an interrupted --abort: {}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let (human, report) = parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "X4: {human}");
    assert!(human.contains("libra cherry-pick --abort"), "X4: {human}");
    let skip = run_libra_command(&["cherry-pick", "--skip"], p);
    assert!(
        !skip.status.success(),
        "X4: --skip must refuse under an unfinished --abort: {}",
        String::from_utf8_lossy(&skip.stdout)
    );
    let (human, report) = parse_cli_error_stderr(&skip.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003", "X4 --skip: {human}");
    assert!(
        human.contains("libra cherry-pick --abort"),
        "X4 --skip: {human}"
    );
    assert_eq!(
        cp_rev_parse(p, "HEAD"),
        start,
        "X4: no commit is made from the reset index"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "X4 re-run --abort",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), start, "X4: restored");
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X4 done"
    );
}

fn set_sequence_payload(repo: &std::path::Path, payload: &str) {
    use libra::storage::runtime::open_git_state_store_read_write;

    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        let store = open_git_state_store_read_write(&storage_dir)
            .await
            .expect("open repo git state store");
        let mut matches: Vec<_> = store
            .list_sequence_states()
            .await
            .expect("list sequence states")
            .into_iter()
            .filter(|row| row.kind == "cherry_pick")
            .collect();
        assert_eq!(matches.len(), 1, "exactly one cherry-pick row");
        let mut record = matches.pop().unwrap();
        record.payload = payload.to_string();
        store
            .put_sequence_state(&record)
            .await
            .expect("rewrite sequence payload");
    });
}

/// M-CRASH X5-X8 (#477 HF-31): legacy, corrupt and marked rows; a final pick
/// dropped by `--empty=drop`; a concurrent start that claims first; and a HEAD
/// moved by hand during a non-conflict stop.
#[test]
fn test_cherry_pick_sequence_state_edge_cases() {
    // X5: rows written by binaries without the conflict flag and phase keys.
    for verb in ["--continue", "--skip", "--abort"] {
        let (repo, f1, f2) = conflict_sequence_repo();
        let p = repo.path();
        let start = cp_rev_parse(p, "HEAD");
        assert_eq!(
            run_libra_command(&["cherry-pick", &f1, &f2], p)
                .status
                .code(),
            Some(1),
            "X5 {verb} conflict"
        );
        set_sequence_payload(p, r#"{"signoff":false}"#);
        if verb == "--continue" {
            std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
            assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
        }
        assert_cli_success(
            &run_libra_command(&["cherry-pick", verb], p),
            &format!("X5 legacy {verb}"),
        );
        match verb {
            "--continue" => {
                let subjects = log_subjects(p);
                assert_eq!(
                    subjects.iter().filter(|s| *s == "f1 edit").count(),
                    1,
                    "X5: a legacy row still finalizes the resolved commit: {subjects:?}"
                );
                assert!(head_paths(p).contains("extra.txt"), "X5: rest applied");
            }
            "--skip" => assert!(head_paths(p).contains("extra.txt"), "X5: skip continues"),
            _ => assert_eq!(cp_rev_parse(p, "HEAD"), start, "X5: abort restores"),
        }
        assert!(
            !status_text(p).contains("cherry-pick in progress"),
            "X5 legacy {verb}: finished"
        );
    }
    // X5: a corrupt payload keeps `--abort` and `--quit` usable.
    for verb in ["--abort", "--quit"] {
        let (repo, f1, f2) = conflict_sequence_repo();
        let p = repo.path();
        let start = cp_rev_parse(p, "HEAD");
        assert_eq!(
            run_libra_command(&["cherry-pick", &f1, &f2], p)
                .status
                .code(),
            Some(1),
            "X5 corrupt conflict"
        );
        set_sequence_payload(p, "not json");
        assert_cli_success(
            &run_libra_command(&["cherry-pick", verb], p),
            &format!("X5 corrupt {verb}"),
        );
        if verb == "--abort" {
            assert_eq!(cp_rev_parse(p, "HEAD"), start, "X5: corrupt abort restores");
        }
        assert!(
            !status_text(p).contains("cherry-pick in progress"),
            "X5 corrupt {verb}: cleared"
        );
    }
    // X5: `--quit` forgets a row an interrupted `--abort` marked.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "X5 marked conflict"
    );
    run_interrupted_after_control_reset(&["cherry-pick", "--abort"], p);
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--quit"], p),
        "X5 marked --quit",
    );
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X5 marked --quit: cleared"
    );

    // X6: the final pick of a fresh run is dropped by `--empty=drop`.
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    for (file, content, msg) in [
        ("c1.txt", "c1\n", "adds c1"),
        ("same.txt", "same\n", "adds same"),
    ] {
        std::fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    }
    let c1 = cp_rev_parse(p, "HEAD~1");
    let c2 = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("same.txt"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "same.txt"], p), "add same");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main has same", "--no-verify"], p),
        "commit same",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--empty=drop", &c1, &c2], p),
        "X6 pick",
    );
    assert!(
        head_paths(p).contains("c1.txt"),
        "X6: the first pick landed"
    );
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X6: a dropped final pick ends the sequence"
    );

    // X6: a pick dropped while `--continue` resumes the sequence also advances
    // the row, so an interruption right after the drop leaves no stale row.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    std::fs::write(p.join("extra.txt"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add extra");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main has extra", "--no-verify"], p),
        "commit extra",
    );
    assert_eq!(
        run_libra_command(&["cherry-pick", "--empty=drop", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "X6 resume conflict"
    );
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "resolve");
    let cut = spawn_libra_command_with_env(
        &["cherry-pick", "--continue"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_DROP", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for interrupted libra");
    assert!(
        String::from_utf8_lossy(&cut.stderr)
            .contains("test-injected cherry-pick interruption after a dropped pick"),
        "X6: the drop failpoint must fire: {}",
        String::from_utf8_lossy(&cut.stderr)
    );
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X6: the resumed drop cleared the row before the interruption"
    );

    // X7: a multi-commit run refused before anything lands releases its own
    // claim, so the refusal writes nothing and leaves no sequence.
    let (repo, ids) = feature_commits_repo(&["new.txt", "c2.txt"]);
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let before = refusal_snapshot(p);
    let mut args = vec!["cherry-pick"];
    args.extend(ids.iter().map(String::as_str));
    let out = run_libra_command(&args, p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "X7 release: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        refusal_snapshot(p),
        before,
        "X7: a refused multi-commit start releases its claim and writes nothing"
    );

    // X7: when releasing that claim fails, the failure is reported instead of
    // the refusal, and the kept claim stays visible.
    let (repo, ids) = feature_commits_repo(&["new.txt", "c2.txt"]);
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let mut args = vec!["cherry-pick"];
    args.extend(ids.iter().map(String::as_str));
    let out = spawn_libra_command_with_env(
        &args,
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_RELEASE_CLAIM", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for libra");
    assert!(
        !out.status.success(),
        "X7: a failed release must not succeed"
    );
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        report.error_code, "LBR-IO-002",
        "X7: a failed release is reported, not the refusal: {human}"
    );
    assert!(
        human.contains("releasing the sequence claim"),
        "X7: {human}"
    );
    assert!(
        status_text(p).contains("cherry-pick in progress"),
        "X7: the kept claim stays visible"
    );

    // X7: a concurrent `--quit` and a new start claim the sequence before a
    // refused run releases its own claim; the fenced release keeps the new row.
    let (repo, ids) = feature_commits_repo(&["new.txt", "c2.txt"]);
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    let mut args = vec!["cherry-pick"];
    args.extend(ids.iter().map(String::as_str));
    let out = spawn_libra_command_with_env(
        &args,
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_RECLAIM_BEFORE_RELEASE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for libra");
    assert_eq!(
        out.status.code(),
        Some(128),
        "X7 reclaim: the refusal is still reported: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        repo_table_rows(p, "sequence_state").len(),
        1,
        "X7: the release must not erase the row a later start claimed"
    );

    // X7: a concurrent start claims the sequence before this run does.
    let (repo, ids) = feature_commits_repo(&["c1.txt", "c2.txt"]);
    let p = repo.path();
    let before = refusal_snapshot(p);
    let mut args = vec!["cherry-pick"];
    args.extend(ids.iter().map(String::as_str));
    let out = spawn_libra_command_with_env(
        &args,
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_RACE_BEFORE_CLAIM", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for raced libra");
    assert!(
        !out.status.success(),
        "X7: the start that loses the claim must be refused: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002", "X7: {human}");
    let mut after = refusal_snapshot(p);
    assert_eq!(
        after.sequence_state.len(),
        1,
        "X7: only the competitor's row exists"
    );
    after.sequence_state = before.sequence_state.clone();
    assert_eq!(after, before, "X7: the loser writes nothing");

    // X8: HEAD moved by hand onto the stopped commit is not taken as landed.
    let (repo, ids) = feature_commits_repo(&["c1.txt", "new.txt"]);
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "mine\n").unwrap();
    assert_eq!(
        run_libra_command(&["cherry-pick", &ids[0], &ids[1]], p)
            .status
            .code(),
        Some(128),
        "X8 stop"
    );
    std::fs::remove_file(p.join("new.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &ids[1]], p),
        "X8 move HEAD by hand",
    );
    let cont = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(
        !cont.status.success(),
        "X8: --continue must not silently skip the stopped commit: {}",
        String::from_utf8_lossy(&cont.stdout)
    );
    // The stop was on the last commit of the run, so the manual `reset --hard`
    // concluded the whole sequence (#477 HF-01, ADR-HF-03 item 1).
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "X8: a whole-tree reset ends a sequence stopped on its last commit"
    );
}

/// M-SEQ S7a (#477 HF-01, ADR-HF-03): a whole-tree reset keeps a multi-commit
/// sequence, marks the stopped commit as concluded, and still blocks a new pick;
/// `--skip` drains the rest (HF-02 teaches `--continue` the same).
#[test]
fn test_reset_keeps_multi_pick_sequence() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "S7a multi pick conflicts"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], p),
        "S7a reset --hard",
    );
    assert!(
        status_text(p).contains("cherry-pick in progress"),
        "S7a: the sequence survives the reset: {}",
        status_text(p)
    );
    let rows = repo_table_rows(p, "sequence_state");
    assert_eq!(rows.len(), 1, "S7a: the row is kept");
    assert!(
        rows[0].contains(r#""stop_concluded":true"#) && rows[0].contains(&f2),
        "S7a: the stopped commit is marked concluded in the payload and the todo is kept: {}",
        rows[0]
    );
    assert!(
        rows[0].contains(&f1),
        "S7a: `current_oid` still names the stopped commit, so older binaries read the row: {}",
        rows[0]
    );
    let blocked = run_libra_command(&["cherry-pick", &f1, &f2], p);
    let (human, report) = parse_cli_error_stderr(&blocked.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-002",
        "S7a: a new pick is still refused: {human}"
    );
    // HF-02: `--continue` consumes the marker and applies the remaining picks.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "S7a continue",
    );
    assert!(
        head_paths(p).contains("extra.txt"),
        "S7a: the remaining commit is applied"
    );
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "S7a: the sequence finished"
    );
}

/// #477 HF-01: a row whose options claim an externally concluded stop but have
/// no remaining commits is corrupt (no writer produces it). `--continue` and
/// `--skip` fail closed with `LBR-REPO-002` and change nothing, while `--abort`
/// still cleans up.
#[test]
fn test_cherry_pick_inconsistent_conclusion_marker_fails_closed() {
    // The second payload also carries a control phase: the corrupt-row check
    // must win over the "a control command is pending" one, or a concluded row
    // mid-`--skip` reports LBR-REPO-003 instead of failing closed.
    let payloads = [
        r#"{"stop_concluded":true}"#,
        r#"{"stop_concluded":true,"control_phase":"skip"}"#,
    ];
    for payload in payloads {
        for verb in ["--continue", "--skip"] {
            // A single-commit conflict stop: the row exists with an empty todo,
            // so marking it concluded is the contradiction this test drives.
            let (repo, f1, _f2) = conflict_sequence_repo();
            let p = repo.path();
            assert_eq!(
                run_libra_command(&["cherry-pick", &f1], p).status.code(),
                Some(1),
                "{verb} {payload}: the pick conflicts"
            );
            set_sequence_payload(p, payload);
            let before = repo_table_rows(p, "sequence_state");
            let out = run_libra_command(&["cherry-pick", verb], p);
            assert!(
                !out.status.success(),
                "{verb} {payload}: a corrupt row is refused"
            );
            let (human, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(
                report.error_code, "LBR-REPO-002",
                "{verb} {payload}: {human}"
            );
            assert!(
                human.contains("libra cherry-pick --abort"),
                "{verb} {payload}: the hint names the way out: {human}"
            );
            assert_eq!(
                repo_table_rows(p, "sequence_state"),
                before,
                "{verb} {payload}: a corrupt row is left untouched"
            );
            assert_cli_success(
                &run_libra_command(&["cherry-pick", "--abort"], p),
                "--abort still cleans up",
            );
        }
    }
}

/// #477 HF-01 (Codex R4): a stopped multi-commit sequence whose options this
/// binary cannot parse must leave the row byte-identical AND warn — the marker
/// callback is fallible precisely so an unreadable payload is never reported as
/// "already marked" while the row silently survives the reset.
#[test]
fn test_reset_warns_when_the_stopped_sequence_payload_is_unreadable() {
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "the multi-commit pick conflicts"
    );
    set_sequence_payload(p, "{not json");
    let before = repo_table_rows(p, "sequence_state");
    let out = run_libra_command(&["reset", "--hard"], p);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reset itself still succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("stopped cherry-pick state could not be updated")
            && stderr.contains("libra cherry-pick --quit"),
        "the warning names the leftover state and its recovery command: {stderr}"
    );
    assert_eq!(
        repo_table_rows(p, "sequence_state"),
        before,
        "the unreadable row is left byte-identical"
    );
}

fn resolve_shared_and_commit(p: &std::path::Path, message: &str) {
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "stage the resolution",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], p),
        "commit the resolution",
    );
}

/// M-SEQ S3, S7b, S9b (#477 HF-29, ADR-HF-03): a real commit concludes a
/// stopped cherry-pick the same way reset does; `--dry-run` does not.
#[test]
fn test_commit_concludes_stopped_pick_matrix() {
    // S3: resolve + commit ends a stopped single-commit pick.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1], p).status.code(),
        Some(1),
        "S3 pick conflicts"
    );
    resolve_shared_and_commit(p, "resolved pick");
    assert!(
        !status_text(p).contains("cherry-pick"),
        "S3: the concluding commit clears the pick: {}",
        status_text(p)
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &f2], p),
        "S3: the next pick runs",
    );

    // S7b: resolve + commit keeps a multi-commit sequence and marks the stop.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "S7b multi pick conflicts"
    );
    resolve_shared_and_commit(p, "resolved stop");
    assert!(
        status_text(p).contains("cherry-pick in progress"),
        "S7b: the sequence survives the commit: {}",
        status_text(p)
    );
    let rows = repo_table_rows(p, "sequence_state");
    assert_eq!(rows.len(), 1, "S7b: the row is kept");
    assert!(
        rows[0].contains(r#""stop_concluded":true"#) && rows[0].contains(&f2),
        "S7b: the stopped commit is marked concluded and the todo is kept: {}",
        rows[0]
    );
    assert!(
        rows[0].contains(&f1),
        "S7b: `current_oid` still names the stopped commit: {}",
        rows[0]
    );
    let blocked = run_libra_command(&["cherry-pick", &f1, &f2], p);
    let (human, report) = parse_cli_error_stderr(&blocked.stderr);
    assert_eq!(
        report.error_code, "LBR-CONFLICT-002",
        "S7b: a new pick is still refused: {human}"
    );

    // S9b: `--dry-run` changes no sequence state.
    let (repo, f1, _f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1], p).status.code(),
        Some(1),
        "S9b pick conflicts"
    );
    let before = repo_table_rows(p, "sequence_state");
    assert_cli_success(
        &run_libra_command(&["commit", "--dry-run", "-m", "preview", "--no-verify"], p),
        "S9b dry-run",
    );
    assert_eq!(
        repo_table_rows(p, "sequence_state"),
        before,
        "S9b: dry-run leaves the sequence untouched"
    );
    assert!(
        status_text(p).contains("cherry-pick in progress"),
        "S9b: the pick is still in progress: {}",
        status_text(p)
    );
}

/// M-CONT C1, C2, C4, C5, C6a, C6b (#477 HF-02, ADR-HF-03).
#[test]
fn test_continue_after_external_conclusion_skips_stopped_pick_matrix() {
    // C1: reset --hard then --continue applies only the remaining pick.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C1 pick conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "C1 reset");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "C1 continue",
    );
    assert!(
        head_paths(p).contains("extra.txt"),
        "C1: the remaining commit is applied"
    );
    let subjects = log_subjects(p).join("\n");
    assert!(
        subjects.contains("f2 add extra") && subjects.contains("main edit"),
        "C1 log: {subjects}"
    );
    assert!(
        !subjects.contains("f1 edit"),
        "C1: the stopped pick is not re-committed: {subjects}"
    );
    assert!(!status_text(p).contains("cherry-pick in progress"));

    // C2: resolve + commit then --continue keeps the resolution and applies the rest.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C2 pick conflicts"
    );
    resolve_shared_and_commit(p, "resolved");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "C2 continue",
    );
    let subjects = log_subjects(p).join("\n");
    assert!(
        subjects.contains("f2 add extra") && subjects.contains("resolved"),
        "C2 log: {subjects}"
    );
    assert!(
        !subjects.contains("f1 edit"),
        "C2: the stopped pick is not re-committed: {subjects}"
    );
    assert!(head_paths(p).contains("extra.txt"));
    assert!(!status_text(p).contains("cherry-pick in progress"));

    // C4: staged changes after reset make --continue refuse with no writes.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C4 pick conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "C4 reset");
    std::fs::write(p.join("staged.txt"), "keep me\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "staged.txt"], p), "C4 stage");
    let before_head = cp_rev_parse(p, "HEAD");
    let before_rows = repo_table_rows(p, "sequence_state");
    let blocked = run_libra_command(&["cherry-pick", "--continue"], p);
    assert_eq!(blocked.status.code(), Some(128), "C4 continue");
    let (human, report) = parse_cli_error_stderr(&blocked.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "C4: {human}");
    assert!(
        human.contains("local changes would be overwritten"),
        "C4: {human}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), before_head);
    assert_eq!(repo_table_rows(p, "sequence_state"), before_rows);
    assert!(p.join("staged.txt").exists());
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "C4 skip still works",
    );

    // C5: the regular resolve + add + --continue path still records the stop.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C5 pick conflicts"
    );
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "C5 add");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "C5 continue",
    );
    let subjects = log_subjects(p).join("\n");
    assert!(
        subjects.contains("f1 edit") && subjects.contains("f2 add extra"),
        "C5 records the original stop message: {subjects}"
    );

    // C6a: --skip after reset applies the rest.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C6a pick conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "C6a reset");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "C6a skip",
    );
    assert!(head_paths(p).contains("extra.txt"));
    assert!(!log_subjects(p).join("\n").contains("f1 edit"));
    assert!(!status_text(p).contains("cherry-pick in progress"));

    // C6b: --abort after reset restores the pre-sequence HEAD.
    let (repo, f1, f2) = conflict_sequence_repo();
    let p = repo.path();
    let orig = cp_rev_parse(p, "HEAD");
    assert_eq!(
        run_libra_command(&["cherry-pick", &f1, &f2], p)
            .status
            .code(),
        Some(1),
        "C6b pick conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "C6b reset");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "C6b abort",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), orig);
    assert!(!p.join("extra.txt").exists());
    assert!(!status_text(p).contains("cherry-pick in progress"));
}

/// M-LABEL L5 / L8b (#477 HF-04): cherry-pick labels include the subject.
#[test]
fn test_cherry_pick_conflict_label_includes_subject() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    let pick = cherry_pick_subject_label(&feat, "feature edit");
    let parent = format!("parent of {pick}");

    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "L5 conflict");
    let body = fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        body.contains("<<<<<<< HEAD\n") && body.contains(&format!(">>>>>>> {pick}\n")),
        "L5 subject form: {body}"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "L5 abort",
    );

    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], p),
        "L8b style",
    );
    let out = run_libra_command(&["cherry-pick", &feat], p);
    assert_eq!(out.status.code(), Some(1), "L8b conflict");
    let body = fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(
        body.contains(&format!("||||||| {parent}\n"))
            && body.contains(&format!(">>>>>>> {pick}\n")),
        "L8b parent-of base: {body}"
    );
}

/// FM-02 (M-MAT2 U1/U2): cherry-picking an executable addition materializes the
/// execute bit, and a conflicted executable file keeps it.
#[cfg(unix)]
#[test]
fn test_cherry_pick_materializes_executable_bit_including_conflicts() {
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

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], repo_path),
        "create feature",
    );
    let script = repo_path.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho feature\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "add script",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature exec", "--no-verify"], repo_path),
        "commit feature",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo_path),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "feature"], repo_path),
        "cherry-pick feature",
    );
    assert_eq!(
        fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "cherry-pick must materialize the execute bit"
    );

    // Conflict leg: both sides edit the same executable file.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "conflict-side"], repo_path),
        "create conflict side",
    );
    fs::write(&script, "#!/bin/sh\necho side\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "add side edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side edit", "--no-verify"], repo_path),
        "commit side edit",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo_path),
        "back to main",
    );
    fs::write(&script, "#!/bin/sh\necho main\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_path),
        "add main edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], repo_path),
        "commit main edit",
    );
    let output = run_libra_command(&["cherry-pick", "conflict-side"], repo_path);
    assert!(
        !output.status.success(),
        "cherry-pick should conflict: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::symlink_metadata(&script)
            .expect("conflicted script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "a conflicted executable file must keep the execute bit"
    );
}

// ---------------------------------------------------------------------------
// issue #528: cherry-pick on a detached HEAD.
// ---------------------------------------------------------------------------

/// Fixture: `main` has `ours` on `f.txt`; `side` has `theirs` on the same line.
/// Returns (repo, theirs_commit).
fn detached_conflict_fixture() -> (tempfile::TempDir, String) {
    let repo = cached_cherry_pick_fixture("cherry-pick-detached-conflict", &[], || {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        fs::write(root.join("f.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
            "commit base",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "side"], root),
            "side",
        );
        fs::write(root.join("f.txt"), "theirs\n").expect("write theirs");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage theirs");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], root),
            "commit theirs",
        );
        assert_cli_success(&run_libra_command(&["checkout", "main"], root), "main");
        fs::write(root.join("f.txt"), "ours\n").expect("write ours");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage ours");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ours", "--no-verify"], root),
            "commit ours",
        );
        repo
    });
    let theirs = cp_rev_parse(repo.path(), "side");
    (repo, theirs)
}

/// A single pick on a detached HEAD commits onto the detached HEAD and moves it
/// (Git allows this; Libra used to refuse with `cannot cherry-pick on detached
/// HEAD`).
#[test]
fn cherry_pick_on_detached_head_moves_the_detached_ref() {
    let repo = fixture_cache::committed_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], root),
        "side",
    );
    fs::write(root.join("side.txt"), "s\n").expect("write side");
    assert_cli_success(&run_libra_command(&["add", "side.txt"], root), "stage side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], root),
        "commit side",
    );
    let side = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], root), "main");
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach"], root),
        "detach",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["cherry-pick", &side], root);
    assert_cli_success(&out, "cherry-pick on detached HEAD");
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_ne!(head, base, "the detached HEAD must advance");
    let subject = run_libra_command(&["log", "-1", "--format=%s"], root);
    assert_eq!(String::from_utf8_lossy(&subject.stdout).trim(), "side");
    // No branch was moved: `main` still points at the pre-detach commit.
    let main_tip = run_libra_command(&["rev-parse", "main"], root);
    assert_eq!(String::from_utf8_lossy(&main_tip.stdout).trim(), base);
}

/// A conflicted pick started on a detached HEAD can be resolved with
/// `--continue` and rolled back with `--abort`, both of which must keep the
/// detached ref (not a branch).
#[test]
fn cherry_pick_on_detached_head_continue_and_abort() {
    let (repo, theirs) = detached_conflict_fixture();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach"], root),
        "detach",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // The pick conflicts and records a sequence.
    let pick = run_libra_command(&["cherry-pick", &theirs], root);
    assert!(!pick.status.success(), "the pick must conflict");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-u"], root).stdout)
            .lines()
            .count(),
        3,
        "an unmerged entry is recorded"
    );

    // `--continue` after resolving lands the pick on the detached HEAD.
    fs::write(root.join("f.txt"), "resolved\n").expect("resolve");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], root),
        "stage resolution",
    );
    let cont = run_libra_command(&["cherry-pick", "--continue"], root);
    assert_cli_success(&cont, "cherry-pick --continue on detached HEAD");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["log", "-1", "--format=%s"], root).stdout)
            .trim(),
        "theirs"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        base,
        "continue must not move a branch"
    );

    // A second conflicted pick, then `--abort` restores the detached base.
    let (repo2, theirs2) = detached_conflict_fixture();
    let root2 = repo2.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach"], root2),
        "detach again",
    );
    let base2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root2).stdout)
        .trim()
        .to_string();
    let pick2 = run_libra_command(&["cherry-pick", &theirs2], root2);
    assert!(!pick2.status.success(), "the second pick must conflict");
    let abort = run_libra_command(&["cherry-pick", "--abort"], root2);
    assert_cli_success(&abort, "cherry-pick --abort on detached HEAD");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root2).stdout).trim(),
        base2,
        "--abort restores the detached base commit"
    );
    assert!(
        String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], root2).stdout)
            .trim()
            .is_empty(),
        "the worktree is clean after abort"
    );
}

/// `--quit` is idempotent: with no sequence in progress it exits 0 (Git's
/// behaviour), and with one it clears the state without touching the worktree.
#[test]
fn cherry_pick_quit_is_idempotent() {
    let (repo, theirs) = detached_conflict_fixture();
    let root = repo.path();

    // Nothing in progress: success, no state.
    let idle = run_libra_command(&["cherry-pick", "--quit"], root);
    assert_cli_success(&idle, "cherry-pick --quit with no sequence");
    let again = run_libra_command(&["cherry-pick", "--quit"], root);
    assert_cli_success(&again, "cherry-pick --quit is idempotent");

    // With a conflicted pick in progress: clears the state, keeps the worktree.
    let pick = run_libra_command(&["cherry-pick", &theirs], root);
    assert!(!pick.status.success(), "the pick must conflict");
    let before = run_libra_command(&["status", "--porcelain"], root);
    let quit = run_libra_command(&["cherry-pick", "--quit"], root);
    assert_cli_success(&quit, "cherry-pick --quit with a sequence");
    let after = run_libra_command(&["status", "--porcelain"], root);
    assert_eq!(
        String::from_utf8_lossy(&before.stdout),
        String::from_utf8_lossy(&after.stdout),
        "--quit must not touch the index or worktree"
    );
    // The sequence is gone: --continue now reports "no cherry-pick in progress".
    let cont = run_libra_command(&["cherry-pick", "--continue"], root);
    assert!(!cont.status.success(), "--continue must find no sequence");
}

/// SA-01: an empty replay under the default `--empty=stop` is a resumable stop.
#[test]
fn cherry_pick_empty_stop_message_exit_and_state() {
    fn current_oid(repo: &std::path::Path) -> Option<String> {
        sequence_current_oid(repo)
    }

    // AC1/AC2/AC5: human message, exit code 1, and the stop row.
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let picked = cp_rev_parse(p, "HEAD");
    let out = run_libra_command(&["cherry-pick", "HEAD"], p);
    assert_eq!(out.status.code(), Some(1), "AC2");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("The previous cherry-pick is now empty"),
        "AC1"
    );
    assert_eq!(current_oid(p).as_deref(), Some(picked.as_str()), "AC5");
    // AC6/AC7: abort succeeds and clears the row.
    assert_cli_success(&run_libra_command(&["cherry-pick", "--abort"], p), "AC6");
    assert_eq!(current_oid(p), None, "AC7");

    // AC3: `--json` reports the same error on a fresh copy.
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let out = run_libra_command(&["--json", "cherry-pick", "HEAD"], p);
    assert_eq!(out.status.code(), Some(1), "AC3 exit");
    let json: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|_| {
        panic!(
            "stderr must be one JSON object: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(json["ok"], false, "AC3 ok");
    assert_eq!(json["error_code"], "LBR-CONFLICT-001", "AC3 code");
    assert_eq!(json["exit_code"], 1, "AC3 exit_code");

    // AC4: `--machine` emits exactly one matching JSON line.
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let out = run_libra_command(&["--machine", "cherry-pick", "HEAD"], p);
    assert_eq!(out.status.code(), Some(1), "AC4 exit");
    let lines: Vec<&str> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| Box::leak(line.to_string().into_boxed_str()) as &str)
        .collect();
    assert_eq!(lines.len(), 1, "AC4 line count");
    let json: serde_json::Value = serde_json::from_str(lines[0]).expect("AC4 JSON line");
    assert_eq!(json["ok"], false, "AC4 ok");
    assert_eq!(json["error_code"], "LBR-CONFLICT-001", "AC4 code");
    assert_eq!(json["exit_code"], 1, "AC4 exit_code");
}

/// SA-01b: `--keep-redundant-commits` cannot be combined with control options.
#[test]
fn cherry_pick_keep_redundant_rejected_with_controls_tc0426() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    // Start from the empty-stop state the control options would act on.
    let stopped = run_libra_command(&["cherry-pick", "HEAD"], p);
    assert_eq!(stopped.status.code(), Some(1), "empty stop");

    for control in ["--continue", "--skip", "--abort", "--quit"] {
        let out = run_libra_command(&["cherry-pick", "--keep-redundant-commits", control], p);
        assert!(!out.status.success(), "{control} must be rejected");
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002", "{control} code");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.lines().any(|line| {
                line.contains("cannot be used with")
                    && line.contains("'--keep-redundant-commits'")
                    && line.contains(&format!("'{control}'"))
            }),
            "{control} diagnostic names both options: {stderr}"
        );
    }
}

/// SA-02: `<A>..<B>` expands to a commit sequence; a mid-range conflict stop
/// records the expanded commit and `--continue` finalizes it.
#[test]
fn cherry_pick_range_conflict_stop_then_continue() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], p), "side");
    std::fs::write(p.join("f"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], p),
        "A",
    );
    let a = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("b"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], p),
        "B",
    );
    let b = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C", "--no-verify"], p),
        "C",
    );
    let c = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "main");
    let t = cp_rev_parse(p, "HEAD");

    // AC1: the conflict stop reports normally (no out-of-bounds panic).
    let range = format!("{a}..{c}");
    let out = run_libra_command(&["cherry-pick", &range], p);
    assert!(!out.status.success(), "AC1 must fail");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC1 code");

    // AC2–AC4: resolve, continue, verify the resolved tree landed as C.
    std::fs::write(p.join("f"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "resolve");
    let resolved_tree = String::from_utf8_lossy(&run_libra_command(&["write-tree"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "AC2 continue",
    );
    let head_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p).stdout)
            .trim()
            .to_string();
    assert_eq!(head_tree, resolved_tree, "AC4 resolved tree");
    let revs = run_libra_command(&["rev-list", "--reverse", &format!("{t}..HEAD")], p);
    assert_cli_success(&revs, "AC3 rev-list");
    let mut subjects = Vec::new();
    for oid in String::from_utf8_lossy(&revs.stdout).lines() {
        let shown = run_libra_command(&["show", "--no-patch", "--pretty=format:%s", oid], p);
        assert_cli_success(&shown, "AC3 show");
        subjects.push(String::from_utf8_lossy(&shown.stdout).trim().to_string());
    }
    assert_eq!(
        subjects,
        vec!["B".to_string(), "C".to_string()],
        "AC3 sequence"
    );
    let _ = b;
    // AC5: the sequence state is released.
    let repo_path = p.to_path_buf();
    assert!(
        sequence_current_oid(&repo_path).is_none(),
        "AC5 state released"
    );
}

/// SA-02: a later range commit that overwrites an untracked file stops on the
/// expanded commit (labels must not index the original argument list).
#[test]
fn cherry_pick_range_later_untracked_overwrite_stops_cleanly() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], p), "side");
    std::fs::write(p.join("f"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], p),
        "A",
    );
    let a = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("b"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], p),
        "B",
    );
    std::fs::write(p.join("u.txt"), "from-c\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "u.txt"], p), "add u");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C", "--no-verify"], p),
        "C",
    );
    let c = cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "main");
    std::fs::write(p.join("u.txt"), "local-unique\n").unwrap();
    let before = String::from_utf8_lossy(&run_libra_command(&["hash-object", "u.txt"], p).stdout)
        .trim()
        .to_string();

    let range = format!("{a}..{c}");
    let out = run_libra_command(&["cherry-pick", &range], p);
    assert!(!out.status.success(), "AC6 must fail");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC6 code");
    let after = String::from_utf8_lossy(&run_libra_command(&["hash-object", "u.txt"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(after, before, "AC7 untracked bytes");
    let repo_path = p.to_path_buf();
    assert_eq!(
        sequence_current_oid(&repo_path).as_deref(),
        Some(c.as_str()),
        "AC8 stop at C"
    );
}

/// Read `sequence_state.current_oid` for a cherry-pick row (tests only).
fn sequence_current_oid(repo: &std::path::Path) -> Option<String> {
    use libra::storage::runtime::open_git_state_store_read_only;

    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let store = open_git_state_store_read_only(&storage_dir)
            .await
            .expect("open repo git state store");
        store
            .list_sequence_states()
            .await
            .expect("query sequence_state")
            .into_iter()
            .find(|row| row.kind == "cherry_pick")
            .map(|row| row.current_oid)
    })
}

/// Build the `t3504` rerere fixture and pre-record the `foo` resolution.
/// Returns (repo, foo_oid, foo_main_oid, bar_main_oid).
fn rerere_range_fixture() -> (tempfile::TempDir, String, String, String) {
    let repo = cached_cherry_pick_fixture("cherry-pick-rerere-range", &[], || {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "set", "rerere.enabled", "true"], p),
            "rerere",
        );
        std::fs::write(p.join("foo"), "foo\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add foo");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "foo", "--no-verify"], p),
            "foo",
        );
        let foo_oid = cp_rev_parse(p, "HEAD");
        std::fs::write(p.join("foo"), "foo-main\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add foo-main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "foo-main", "--no-verify"], p),
            "foo-main",
        );
        let foo_main = cp_rev_parse(p, "HEAD");
        std::fs::write(p.join("bar"), "bar\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "bar"], p), "add bar");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "bar-main", "--no-verify"], p),
            "bar-main",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "dev", &foo_oid], p),
            "dev",
        );
        std::fs::write(p.join("foo"), "foo-dev\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "foo"], p), "add foo-dev");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "foo-dev", "--no-verify"], p),
            "foo-dev",
        );
        std::fs::write(p.join("bar"), "bar-dev\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "bar"], p), "add bar-dev");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "bar-dev", "--no-verify"], p),
            "bar-dev",
        );
        // Pre-record the resolution: conflict on foo-main, resolve, rerere record.
        let _ = run_libra_command(&["cherry-pick", &foo_main], p);
        std::fs::write(p.join("foo"), "foo-resolved\n").unwrap();
        assert_cli_success(&run_libra_command(&["rerere"], p), "rerere record");
        assert_cli_success(
            &run_libra_command(&["cherry-pick", "--abort"], p),
            "abort recording",
        );
        repo
    });
    let revisions = libra_stdout(&["rev-parse", "main~2", "main~1", "main"], repo.path());
    let mut revisions = revisions.lines();
    let foo_oid = revisions
        .next()
        .expect("rerere fixture foo OID")
        .trim()
        .to_owned();
    let foo_main = revisions
        .next()
        .expect("rerere fixture foo-main OID")
        .trim()
        .to_owned();
    let bar_main = revisions
        .next()
        .expect("rerere fixture bar-main OID")
        .trim()
        .to_owned();
    (repo, foo_oid, foo_main, bar_main)
}

/// SA-03 AC1–AC3: `--rerere-autoupdate` applies and stages the recorded
/// resolution when a range stops on its first conflict.
#[test]
fn cherry_pick_range_rerere_autoupdate_stop_tc0429() {
    let (repo, foo, _foo_main, bar_main) = rerere_range_fixture();
    let p = repo.path();
    let range = format!("{foo}..{bar_main}");
    let out = run_libra_command(&["cherry-pick", "--rerere-autoupdate", &range], p);
    assert!(!out.status.success(), "AC1 must stop");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC1 code");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).unwrap(),
        "foo-resolved\n",
        "AC2"
    );
    let staged = run_libra_command(&["ls-files", "--stage", "--", "foo"], p);
    assert_cli_success(&staged, "AC3 ls-files");
    let entry = String::from_utf8_lossy(&staged.stdout).trim().to_string();
    let fields: Vec<&str> = entry.split_whitespace().collect();
    assert_eq!(fields.len(), 4, "AC3 one staged entry: {entry}");
    assert_eq!(fields[2], "0", "AC3 stage");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "cleanup",
    );
}

/// SA-03 AC4–AC8: `--continue` rejects both rerere toggles by name.
#[test]
fn cherry_pick_continue_rejects_rerere_flags_tc0429() {
    let (repo, foo, _foo_main, bar_main) = rerere_range_fixture();
    let p = repo.path();
    let range = format!("{foo}..{bar_main}");
    let stopped = run_libra_command(&["cherry-pick", "--rerere-autoupdate", &range], p);
    assert!(!stopped.status.success(), "fixture stop");

    for flag in ["--rerere-autoupdate", "--no-rerere-autoupdate"] {
        let out = run_libra_command(&["cherry-pick", "--continue", flag], p);
        assert!(!out.status.success(), "{flag} must be rejected");
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002", "{flag} code");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.lines().any(|line| {
                line.contains("cannot be used with")
                    && line.contains("'--continue'")
                    && line.contains(&format!("'{flag}'"))
            }),
            "{flag} diagnostic names both options: {stderr}"
        );
    }
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "AC8 abort",
    );
}

/// SA-03b: both rerere toggles are repeatable and the last one wins.
#[test]
fn cherry_pick_rerere_autoupdate_repeated_last_wins() {
    let (repo, foo, _foo_main, bar_main) = rerere_range_fixture();
    let p = repo.path();
    let range = format!("{foo}..{bar_main}");
    let expected_blob = String::from_utf8_lossy(
        &run_libra_command_with_stdin(&["hash-object", "--stdin"], p, "foo-resolved\n").stdout,
    )
    .trim()
    .to_string();
    let staged_blob = || {
        let out = run_libra_command(&["ls-files", "--stage", "--", "foo"], p);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    // AC1/AC2: repeating the positive flag is accepted and autostages.
    let out = run_libra_command(
        &[
            "cherry-pick",
            "--rerere-autoupdate",
            "--rerere-autoupdate",
            &range,
        ],
        p,
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC1");
    let entries = staged_blob();
    assert_eq!(entries.len(), 1, "AC2 one entry: {entries:?}");
    assert!(entries[0].contains(" 0\tfoo"), "AC2 stage 0");
    assert!(entries[0].contains(&expected_blob), "AC2 recorded blob");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort 1",
    );

    // AC3/AC4: last-wins with an interleaved negative flag.
    let out = run_libra_command(
        &[
            "cherry-pick",
            "--rerere-autoupdate",
            "--no-rerere-autoupdate",
            "--rerere-autoupdate",
            &range,
        ],
        p,
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC3");
    let entries = staged_blob();
    assert_eq!(entries.len(), 1, "AC4 one entry: {entries:?}");
    assert!(entries[0].contains(" 0\tfoo"), "AC4 stage 0");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort 2",
    );

    // AC5/AC6: a trailing negative flag disables staging.
    let out = run_libra_command(
        &[
            "cherry-pick",
            "--rerere-autoupdate",
            "--no-rerere-autoupdate",
            &range,
        ],
        p,
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC5");
    let entries = staged_blob();
    assert!(
        !entries.iter().any(|line| line.contains(" 0\tfoo")),
        "AC6 no stage 0: {entries:?}"
    );
    assert!(
        entries.iter().any(|line| line.contains(" 1\tfoo")),
        "AC6 conflict stages: {entries:?}"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort 3",
    );

    // AC7/AC8: repeated negatives override `rerere.autoUpdate=true`.
    assert_cli_success(
        &run_libra_command(&["config", "set", "rerere.autoUpdate", "true"], p),
        "rerere.autoUpdate",
    );
    let out = run_libra_command(
        &[
            "cherry-pick",
            "--no-rerere-autoupdate",
            "--no-rerere-autoupdate",
            &range,
        ],
        p,
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC7");
    let entries = staged_blob();
    assert!(
        !entries.iter().any(|line| line.contains(" 0\tfoo")),
        "AC8 no stage 0: {entries:?}"
    );
    assert!(
        entries.iter().any(|line| line.contains(" 1\tfoo")),
        "AC8 conflict stages: {entries:?}"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "abort 4",
    );
}

/// SA-04: `--ff` on a root commit that cannot fast-forward creates a normal
/// cherry-pick commit whose OID matches Git's byte-for-byte.
#[test]
fn cherry_pick_ff_root_commit_matches_git_oid_tc0512() {
    use std::process::Command;

    let libra = env!("CARGO_BIN_EXE_libra");
    let work = tempdir().expect("work dir");
    let git_repo = work.path().join("git");
    std::fs::create_dir_all(&git_repo).unwrap();
    let envs = [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ("HOME", work.path().to_str().unwrap()),
    ];
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&git_repo);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let out = cmd.output().expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    std::fs::write(git_repo.join("a"), "a\n").unwrap();
    git(&["add", "a"]);
    git(&["commit", "-q", "-m", "first"]);
    git(&["tag", "first"]);
    git(&["checkout", "-q", "--orphan", "other"]);
    git(&["rm", "-q", "-rf", "."]);
    std::fs::write(git_repo.join("b"), "b\n").unwrap();
    git(&["add", "b"]);
    git(&["commit", "-q", "-m", "root2"]);

    // Libra copy of the same object store (tags are imported).
    let libra_repo = work.path().join("libra");
    std::fs::create_dir_all(&libra_repo).unwrap();
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.path().is_dir() {
                std::fs::create_dir_all(&target).unwrap();
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }
    copy(&git_repo, &libra_repo);
    let mut init = Command::new(libra);
    init.args(["init", "--from-git-repository", "."])
        .current_dir(&libra_repo);
    for (key, value) in envs {
        init.env(key, value);
    }
    init.env("HOME", work.path());
    assert!(init.output().unwrap().status.success(), "libra init");

    // AC1: the created commit equals Git's.
    git(&["cherry-pick", "--ff", "first"]);
    let git_oid = String::from_utf8_lossy(&git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let mut pick = Command::new(libra);
    pick.args(["cherry-pick", "--ff", "first"])
        .current_dir(&libra_repo);
    for (key, value) in envs {
        pick.env(key, value);
    }
    pick.env("HOME", work.path());
    let out = pick.output().unwrap();
    assert!(out.status.success(), "libra cherry-pick --ff: {out:?}");
    let libra_oid = String::from_utf8_lossy(
        &Command::new(libra)
            .args(["rev-parse", "HEAD"])
            .current_dir(&libra_repo)
            .env("HOME", work.path())
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(libra_oid, git_oid, "AC1 OID parity");

    // AC2: HEAD is the target's direct parent -> a true fast-forward.
    let work2 = tempdir().expect("work2");
    let git2 = work2.path().join("git");
    std::fs::create_dir_all(&git2).unwrap();
    let git2_cmd = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(&git2);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd.output().expect("git2")
    };
    git2_cmd(&["init", "-q", "."]);
    std::fs::write(git2.join("a"), "a\n").unwrap();
    git2_cmd(&["add", "a"]);
    git2_cmd(&["commit", "-q", "-m", "first"]);
    std::fs::write(git2.join("a"), "a2\n").unwrap();
    git2_cmd(&["add", "a"]);
    git2_cmd(&["commit", "-q", "-m", "second"]);
    let second = String::from_utf8_lossy(&git2_cmd(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let first = String::from_utf8_lossy(&git2_cmd(&["rev-parse", "HEAD~1"]).stdout)
        .trim()
        .to_string();
    let libra2 = work2.path().join("libra");
    std::fs::create_dir_all(&libra2).unwrap();
    copy(&git2, &libra2);
    let mut init2 = Command::new(libra);
    init2
        .args(["init", "--from-git-repository", "."])
        .current_dir(&libra2);
    for (key, value) in envs {
        init2.env(key, value);
    }
    init2.env("HOME", work2.path());
    assert!(init2.output().unwrap().status.success(), "libra init 2");
    let reset = Command::new(libra)
        .args(["reset", "--hard", &first])
        .current_dir(&libra2)
        .env("HOME", work2.path())
        .output()
        .unwrap();
    assert!(reset.status.success(), "reset to first: {reset:?}");
    let mut ff = Command::new(libra);
    ff.args(["cherry-pick", "--ff", &second])
        .current_dir(&libra2);
    for (key, value) in envs {
        ff.env(key, value);
    }
    ff.env("HOME", work2.path());
    let out = ff.output().unwrap();
    assert!(out.status.success(), "AC2 cherry-pick --ff: {out:?}");
    let head = String::from_utf8_lossy(
        &Command::new(libra)
            .args(["rev-parse", "HEAD"])
            .current_dir(&libra2)
            .env("HOME", work2.path())
            .output()
            .unwrap()
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(head, second, "AC2 fast-forward to target");
}

/// SA-05c: an unborn `--ff` refuses while the index still has staged entries.
#[test]
fn cherry_pick_unborn_ff_refuses_staged_entries() {
    use sha2::{Digest, Sha256};

    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let first = cp_rev_parse(p, "HEAD");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn"], p),
        "switch --orphan",
    );
    // I1045-01: `switch --orphan` already clears the index and removes tracked worktree files.
    std::fs::write(p.join("s.txt"), "staged-unique\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "s.txt"], p), "add s.txt");

    let before_stage =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    let mut before_files = Vec::new();
    for entry in std::fs::read_dir(p).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".libra" || name == ".libra-test-home" {
            continue;
        }
        if entry.path().is_file() {
            let digest = Sha256::digest(std::fs::read(entry.path()).unwrap());
            before_files.push((
                name,
                digest
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
            ));
        }
    }
    before_files.sort();

    let out = run_libra_command(&["cherry-pick", "--ff", &first], p);
    assert!(!out.status.success(), "AC1 must fail");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC1 code");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
        before_stage,
        "AC2 index snapshot"
    );
    let mut after_files = Vec::new();
    for entry in std::fs::read_dir(p).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".libra" || name == ".libra-test-home" {
            continue;
        }
        if entry.path().is_file() {
            let digest = Sha256::digest(std::fs::read(entry.path()).unwrap());
            after_files.push((
                name,
                digest
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
            ));
        }
    }
    after_files.sort();
    assert_eq!(after_files, before_files, "AC3 worktree snapshot");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success(),
        "AC4 HEAD stays unborn"
    );
    let state_rows = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(
        !String::from_utf8_lossy(&state_rows.stderr).contains("already in progress"),
        "AC5 no sequencer state"
    );
    let hints: Vec<String> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| line.starts_with("Hint: "))
        .map(str::to_string)
        .collect();
    assert_eq!(
        hints,
        vec!["Hint: nothing was written; the index must be empty before 'libra cherry-pick --ff' can fast-forward an unborn branch".to_string()],
        "AC6 hint sequence"
    );
}

fn unborn_ff_fixture() -> (tempfile::TempDir, String) {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    std::fs::write(repo.path().join("file1"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first", "--no-verify"], repo.path()),
        "commit",
    );
    let first = cp_rev_parse(repo.path(), "HEAD");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn"], repo.path()),
        "orphan",
    );
    // I1045-01: `switch --orphan` already clears the index and removes tracked worktree files.
    (repo, first)
}

fn worktree_hashes(repo: &std::path::Path) -> Vec<(String, String)> {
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

/// SA-05: `--ff` on an unborn branch fast-forwards to a root commit.
#[test]
fn cherry_pick_unborn_ff_root_commit_tc0513() {
    let (repo, first) = unborn_ff_fixture();
    let p = repo.path();
    let out = run_libra_command(&["cherry-pick", "--ff", &first], p);
    assert_cli_success(&out, "AC1 cherry-pick --ff root");
    assert_eq!(cp_rev_parse(p, "HEAD"), first, "AC2 no new commit");
    let symbolic = String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(symbolic, "refs/heads/unborn", "AC3 attached branch");
    let stage =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    let tree = String::from_utf8_lossy(&run_libra_command(&["ls-tree", "-r", &first], p).stdout)
        .to_string();
    let mut expected_stage = String::new();
    for line in tree.lines() {
        let (meta, path) = line.split_once('\t').expect("ls-tree entry");
        let mut fields = meta.split_whitespace();
        let mode = fields.next().unwrap();
        let oid = fields.nth(1).unwrap();
        expected_stage.push_str(&format!("{mode} {oid} 0\t{path}\n"));
    }
    assert_eq!(stage, expected_stage, "AC4 index matches first tree");
    let mut expected_files: Vec<(String, String)> = tree
        .lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let oid = meta.split_whitespace().nth(2).unwrap().to_string();
            (path.to_string(), oid)
        })
        .collect();
    expected_files.sort();
    assert_eq!(worktree_hashes(p), expected_files, "AC5 worktree checkout");
}

/// SA-05: the unborn fast-forward refuses to overwrite an untracked file.
#[test]
fn cherry_pick_unborn_ff_refuses_untracked_overwrite() {
    let (repo, first) = unborn_ff_fixture();
    let p = repo.path();
    std::fs::write(p.join("file1"), "untracked-diff\n").unwrap();
    let before = worktree_hashes(p);
    let out = run_libra_command(&["cherry-pick", "--ff", &first], p);
    assert!(!out.status.success(), "AC6 must reject");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001", "AC6 code");
    assert_eq!(worktree_hashes(p), before, "AC7 untracked file intact");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success(),
        "AC8 branch stays unborn"
    );
}

/// SA-06: `show --pretty=format:%B` after `cherry-pick --empty=drop` matches
/// Git byte-for-byte (no extra trailing newline).
#[test]
fn cherry_pick_empty_drop_show_message_matches_git() {
    use std::process::Command;

    let libra_repo = tempdir().expect("libra repo");
    let p = libra_repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("tracked.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "base commit",
    );
    std::fs::write(p.join("tracked.txt"), "changed\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main change", "--no-verify"], p),
        "main change",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "fork", "HEAD~1"], p),
        "fork branch",
    );
    std::fs::write(p.join("tracked.txt"), "changed\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add fork");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fork change", "--no-verify"], p),
        "fork commit",
    );
    let before = cp_rev_parse(p, "HEAD");
    let out = run_libra_command(&["cherry-pick", "--empty=drop", "main"], p);
    assert_cli_success(&out, "AC1 cherry-pick --empty=drop");
    assert_eq!(cp_rev_parse(p, "HEAD"), before, "AC2 HEAD unchanged");
    let libra_show = run_libra_command(&["show", "--no-patch", "--pretty=format:%B", "HEAD"], p);

    // Git reference fixture built from the same commits/settings.
    let git_repo = tempdir().expect("git repo");
    let g = git_repo.path();
    let envs = [
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ("HOME", g.to_str().unwrap()),
    ];
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(g);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let out = cmd.output().expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    std::fs::write(g.join("tracked.txt"), "base\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-q", "-m", "base"]);
    std::fs::write(g.join("tracked.txt"), "changed\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-q", "-m", "main change"]);
    git(&["checkout", "-q", "-b", "fork", "HEAD~1"]);
    std::fs::write(g.join("tracked.txt"), "changed\n").unwrap();
    git(&["add", "tracked.txt"]);
    git(&["commit", "-q", "-m", "fork change"]);
    git(&["cherry-pick", "--empty=drop", "main"]);
    let git_show = git(&["show", "--no-patch", "--pretty=format:%B", "HEAD"]);
    assert_eq!(
        String::from_utf8_lossy(&libra_show.stdout),
        String::from_utf8_lossy(&git_show.stdout),
        "AC3 show --pretty=format:%B parity"
    );
}

/// SA-07c: `cherry-pick -` resolves the previous checkout target.
#[test]
fn cherry_pick_previous_branch_shorthand() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "branch side",
    );
    std::fs::write(p.join("side.txt"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "side.txt"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side change", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    std::fs::write(p.join("main.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main change", "--no-verify"], p),
        "commit main",
    );
    let mine = cp_rev_parse(p, "HEAD");

    // AC1: `-` (previous checkout = side) produces the same tree as naming side.
    let picked = run_libra_command(&["cherry-pick", "-"], p);
    assert_cli_success(&picked, "AC1 cherry-pick -");
    let dash_tree = cp_rev_parse(p, "HEAD^{tree}");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &mine], p),
        "reset to main",
    );
    let named = run_libra_command(&["cherry-pick", "side"], p);
    assert_cli_success(&named, "AC1 cherry-pick side");
    assert_eq!(cp_rev_parse(p, "HEAD^{tree}"), dash_tree, "AC1 tree parity");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &mine], p),
        "reset again",
    );

    // AC6: a non-first `-` is an ordinary (invalid) revision.
    let late = run_libra_command(&["cherry-pick", "side", "-"], p);
    assert!(!late.status.success(), "AC6 must fail");
    let (_human, report) = parse_cli_error_stderr(&late.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003", "AC6 code");

    // AC3: no previous checkout navigation record.
    let fresh = tempdir().expect("fresh");
    init_repo_via_cli(fresh.path());
    configure_identity_via_cli(fresh.path());
    std::fs::write(fresh.path().join("only.txt"), "only\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "only.txt"], fresh.path()),
        "add only",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "only", "--no-verify"], fresh.path()),
        "commit only",
    );
    let missing = run_libra_command(&["cherry-pick", "-"], fresh.path());
    assert!(!missing.status.success(), "AC3 must fail");
    let (_human, report) = parse_cli_error_stderr(&missing.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003", "AC3 code");
}

/// SA-07c: `cherry-pick -s -` after `checkout -b` matches Git (t3501#12).
#[test]
fn cherry_pick_t3501_12_signoff_dash_tc0484() {
    use std::process::Command;

    let script = |libra: bool, root: &std::path::Path| -> (String, String) {
        let run = |args: &[&str]| {
            let out = if libra {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
                cmd.env("HOME", crate::command::test_home_dir(root));
                cmd.args(args).current_dir(root);
                cmd.env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t");
                cmd.output().expect("libra")
            } else {
                let mut cmd = Command::new("git");
                cmd.args(args).current_dir(root);
                cmd.env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", root.join("empty.gitconfig"))
                    .env("HOME", root);
                cmd.output().expect("git")
            };
            assert!(out.status.success(), "{args:?}: {out:?}");
            out
        };
        run(&["init", "-q", "-b", "main", "."]);
        run(&["config", "user.name", "t"]);
        run(&["config", "user.email", "t@t"]);
        std::fs::write(root.join("f"), "1\n").unwrap();
        run(&["add", "f"]);
        run(&["commit", "-q", "-m", "base"]);
        run(&["switch", "-q", "-c", "side"]);
        std::fs::write(root.join("s.txt"), "side\n").unwrap();
        run(&["add", "s.txt"]);
        run(&["commit", "-q", "-m", "side change"]);
        run(&["switch", "-q", "main"]);
        std::fs::write(root.join("f"), "2\n").unwrap();
        run(&["add", "f"]);
        run(&["commit", "-q", "-m", "main change"]);
        run(&["switch", "-q", "side"]);
        // AC4: creating the branch must succeed. Branch from the commit before
        // side's change so picking the previous checkout (side) is non-empty.
        run(&["checkout", "-b", "side-branch", "HEAD~1"]);
        run(&["cherry-pick", "-s", "-"]);
        let file = String::from_utf8_lossy(&std::fs::read(root.join("f")).unwrap()).to_string();
        let message =
            String::from_utf8_lossy(&run(&["show", "--no-patch", "--pretty=%B", "HEAD"]).stdout)
                .to_string();
        (file, message)
    };

    let libra_root = tempdir().expect("libra root");
    let (libra_file, libra_message) = script(true, libra_root.path());
    let git_root = tempdir().expect("git root");
    let (git_file, git_message) = script(false, git_root.path());
    assert_eq!(
        libra_message, git_message,
        "AC5 signoff message matches Git"
    );
    assert_eq!(libra_file, git_file, "AC5 result file matches Git");
    assert_eq!(libra_file, "1\n", "AC5 base content preserved");
}

/// CS-18b AC6: a `commit --reset-author --no-edit` that concludes a stopped
/// cherry-pick is allowed and applies the current author environment.
#[test]
fn cherry_pick_continue_commit_reset_author() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["cherry-pick", &feat], p).status.code(),
        Some(1),
        "conflict"
    );
    fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "add resolution",
    );
    let out = run_libra_command_with_env(
        &[
            "commit",
            "--reset-author",
            "--no-edit",
            "--no-gpg-sign",
            "--no-verify",
        ],
        p,
        &[
            ("GIT_AUTHOR_NAME", "Now Author"),
            ("GIT_AUTHOR_EMAIL", "now@example.com"),
            ("GIT_AUTHOR_DATE", "1700000000 +0200"),
        ],
    );
    assert_cli_success(&out, "commit concludes cherry-pick with reset author");
    let commit = run_libra_command(&["cat-file", "commit", "HEAD"], p);
    assert_cli_success(&commit, "cat-file");
    let body = String::from_utf8_lossy(&commit.stdout);
    assert!(
        body.lines()
            .any(|line| line == "author Now Author <now@example.com> 1700000000 +0200"),
        "author line missing: {body}"
    );
}

// ============================================================================
// Issue #631 (I631-02): Vault signing decisions in `libra cherry-pick`
// ============================================================================

fn run_cp_vault_iso(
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

fn init_cp_vault_repo(env_root: &Path) -> std::path::PathBuf {
    let repo = env_root.join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_cp_vault_iso(&["init"], &repo, env_root, &[]), "init");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "user.name", "Vault Tester"],
            &repo,
            env_root,
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "user.email", "vault@example.com"],
            &repo,
            env_root,
            &[],
        ),
        "user.email",
    );
    fs::write(repo.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root, &[]),
        "add base",
    );
    assert_cli_success(
        &run_cp_vault_iso(&["commit", "-m", "base"], &repo, env_root, &[]),
        "commit base",
    );
    repo
}

fn create_cp_side_commit(repo: &Path, env_root: &Path, branch: &str, file: &str) -> String {
    assert_cli_success(
        &run_cp_vault_iso(&["switch", "-c", branch, "main"], repo, env_root, &[]),
        "switch -c",
    );
    fs::write(repo.join(file), format!("{branch}\n")).expect("write side");
    assert_cli_success(
        &run_cp_vault_iso(&["add", file], repo, env_root, &[]),
        "add side",
    );
    assert_cli_success(
        &run_cp_vault_iso(
            &["commit", "--no-gpg-sign", "-m", branch],
            repo,
            env_root,
            &[],
        ),
        "commit side",
    );
    let sha = String::from_utf8_lossy(
        &run_cp_vault_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_cp_vault_iso(&["switch", "main"], repo, env_root, &[]),
        "switch main",
    );
    sha
}

fn cp_gpgsig_count(repo: &Path, env_root: &Path) -> usize {
    let out = run_cp_vault_iso(&["cat-file", "-p", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "cat-file -p HEAD");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("gpgsig "))
        .count()
}

fn cp_rev_list_count(repo: &Path, env_root: &Path) -> usize {
    let out = run_cp_vault_iso(&["rev-list", "--count", "HEAD"], repo, env_root, &[]);
    assert_cli_success(&out, "rev-list --count HEAD");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .expect("parse count")
}

fn create_cp_conflict_commit(
    repo: &Path,
    env_root: &Path,
    branch: &str,
    ours_content: &str,
    theirs_content: &str,
) -> String {
    assert_cli_success(
        &run_cp_vault_iso(&["switch", "-c", branch, "main"], repo, env_root, &[]),
        "switch -c conflict",
    );
    fs::write(repo.join("base.txt"), theirs_content).expect("write theirs");
    assert_cli_success(
        &run_cp_vault_iso(&["add", "base.txt"], repo, env_root, &[]),
        "add theirs",
    );
    assert_cli_success(
        &run_cp_vault_iso(
            &["commit", "--no-gpg-sign", "-m", branch],
            repo,
            env_root,
            &[],
        ),
        "commit theirs",
    );
    let sha = String::from_utf8_lossy(
        &run_cp_vault_iso(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_cp_vault_iso(&["switch", "main"], repo, env_root, &[]),
        "switch main",
    );
    fs::write(repo.join("base.txt"), ours_content).expect("write ours");
    assert_cli_success(
        &run_cp_vault_iso(&["add", "base.txt"], repo, env_root, &[]),
        "add ours",
    );
    assert_cli_success(
        &run_cp_vault_iso(
            &["commit", "--no-gpg-sign", "-m", "ours"],
            repo,
            env_root,
            &[],
        ),
        "commit ours",
    );
    sha
}

#[test]
fn vault_signing_precedence_and_signing() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_cp_vault_repo(env_root.path());

    // AC29-AC30: vault.signing=true + key => gpgsig=1
    let c1 = create_cp_side_commit(&repo, env_root.path(), "s1", "s1.txt");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    assert_cli_success(
        &run_cp_vault_iso(&["cherry-pick", &c1], &repo, env_root.path(), &[]),
        "cherry-pick c1",
    );
    assert_eq!(cp_gpgsig_count(&repo, env_root.path()), 1);

    // AC61: commit.gpgSign=false suppresses vault.signing=true
    let c2 = create_cp_side_commit(&repo, env_root.path(), "s2", "s2.txt");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "commit.gpgSign", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign false",
    );
    assert_cli_success(
        &run_cp_vault_iso(&["cherry-pick", &c2], &repo, env_root.path(), &[]),
        "cherry-pick c2",
    );
    assert_eq!(cp_gpgsig_count(&repo, env_root.path()), 0);

    // AC62: --no-gpg-sign suppresses vault.signing=true
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "unset", "commit.gpgSign"],
            &repo,
            env_root.path(),
            &[],
        ),
        "unset commit.gpgSign",
    );
    let c3 = create_cp_side_commit(&repo, env_root.path(), "s3", "s3.txt");
    assert_cli_success(
        &run_cp_vault_iso(
            &["cherry-pick", "--no-gpg-sign", &c3],
            &repo,
            env_root.path(),
            &[],
        ),
        "cherry-pick --no-gpg-sign c3",
    );
    assert_eq!(cp_gpgsig_count(&repo, env_root.path()), 0);

    // AC63: -S overrides vault.signing=false
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "vault.signing", "false"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing false",
    );
    let c4 = create_cp_side_commit(&repo, env_root.path(), "s4", "s4.txt");
    assert_cli_success(
        &run_cp_vault_iso(&["cherry-pick", "-S", &c4], &repo, env_root.path(), &[]),
        "cherry-pick -S c4",
    );
    assert_eq!(cp_gpgsig_count(&repo, env_root.path()), 1);

    // AC65: commit.gpgSign=true with vault.signing unset signs
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "unset", "vault.signing"],
            &repo,
            env_root.path(),
            &[],
        ),
        "unset vault.signing",
    );
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "commit.gpgSign", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set commit.gpgSign true",
    );
    let c5 = create_cp_side_commit(&repo, env_root.path(), "s5", "s5.txt");
    assert_cli_success(
        &run_cp_vault_iso(&["cherry-pick", &c5], &repo, env_root.path(), &[]),
        "cherry-pick c5",
    );
    assert_eq!(cp_gpgsig_count(&repo, env_root.path()), 1);
}

#[test]
fn vault_signing_missing_key_reports_auth_code() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_cp_vault_repo(env_root.path());
    let side = create_cp_side_commit(&repo, env_root.path(), "side", "side.txt");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "set vault.signing true",
    );
    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    fs::rename(&keys_dir, &keys_off).expect("move keys aside");

    let out = run_cp_vault_iso(&["cherry-pick", &side], &repo, env_root.path(), &[]);
    assert!(!out.status.success(), "AC31/AC67 missing key must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("unseal"),
        "AC32: {stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-AUTH-001"),
        "AC67 expected LBR-AUTH-001 (not LBR-IO-002):\n{stderr}"
    );
    fs::rename(&keys_off, &keys_dir).expect("restore keys");
}

#[test]
fn vault_signing_config_error_reports_io_code() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_cp_vault_repo(env_root.path());
    let side = create_cp_side_commit(&repo, env_root.path(), "side", "side.txt");
    let out = run_cp_vault_iso(
        &["cherry-pick", &side],
        &repo,
        env_root.path(),
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_VAULT_SIGNING_CONFIG_ERROR",
                "injected read fault",
            ),
        ],
    );
    assert!(!out.status.success(), "AC68 config error must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-IO-001"),
        "AC68 expected LBR-IO-001:\n{stderr}"
    );
}

#[test]
fn vault_signing_policy_snapshot_survives_conflict() {
    // AC70: Force (-S) snapshot survives conflict even if vault.signing=false
    {
        let env_root = tempfile::tempdir().expect("tempdir");
        let repo = init_cp_vault_repo(env_root.path());
        let sha =
            create_cp_conflict_commit(&repo, env_root.path(), "c_force", "ours1\n", "theirs1\n");
        assert_cli_success(
            &run_cp_vault_iso(
                &["config", "set", "vault.signing", "false"],
                &repo,
                env_root.path(),
                &[],
            ),
            "vault.signing false",
        );
        let conflict = run_cp_vault_iso(&["cherry-pick", "-S", &sha], &repo, env_root.path(), &[]);
        assert!(!conflict.status.success(), "expected conflict");
        fs::write(repo.join("base.txt"), "resolved1\n").expect("resolve");
        assert_cli_success(
            &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root.path(), &[]),
            "add resolved",
        );
        assert_cli_success(
            &run_cp_vault_iso(&["cherry-pick", "--continue"], &repo, env_root.path(), &[]),
            "AC70 continue -S",
        );
        assert_eq!(
            cp_gpgsig_count(&repo, env_root.path()),
            1,
            "AC70 Force snapshot must sign"
        );
    }

    // AC71: Disable (--no-gpg-sign) snapshot survives conflict even if vault.signing=true
    {
        let env_root = tempfile::tempdir().expect("tempdir");
        let repo = init_cp_vault_repo(env_root.path());
        let sha =
            create_cp_conflict_commit(&repo, env_root.path(), "c_dis", "ours2\n", "theirs2\n");
        assert_cli_success(
            &run_cp_vault_iso(
                &["config", "set", "vault.signing", "true"],
                &repo,
                env_root.path(),
                &[],
            ),
            "vault.signing true",
        );
        let conflict = run_cp_vault_iso(
            &["cherry-pick", "--no-gpg-sign", &sha],
            &repo,
            env_root.path(),
            &[],
        );
        assert!(!conflict.status.success(), "expected conflict");
        fs::write(repo.join("base.txt"), "resolved2\n").expect("resolve");
        assert_cli_success(
            &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root.path(), &[]),
            "add resolved",
        );
        assert_cli_success(
            &run_cp_vault_iso(&["cherry-pick", "--continue"], &repo, env_root.path(), &[]),
            "AC71 continue --no-gpg-sign",
        );
        assert_eq!(
            cp_gpgsig_count(&repo, env_root.path()),
            0,
            "AC71 Disable snapshot must not sign"
        );
    }

    // AC72: InheritVault snapshot preserved across mid-conflict config change
    {
        let env_root = tempfile::tempdir().expect("tempdir");
        let repo = init_cp_vault_repo(env_root.path());
        let sha =
            create_cp_conflict_commit(&repo, env_root.path(), "c_inh", "ours3\n", "theirs3\n");
        assert_cli_success(
            &run_cp_vault_iso(
                &["config", "set", "vault.signing", "true"],
                &repo,
                env_root.path(),
                &[],
            ),
            "vault.signing true",
        );
        let conflict = run_cp_vault_iso(&["cherry-pick", &sha], &repo, env_root.path(), &[]);
        assert!(!conflict.status.success(), "expected conflict");
        // Flip config mid-conflict — snapshot from start must still govern!
        assert_cli_success(
            &run_cp_vault_iso(
                &["config", "set", "vault.signing", "false"],
                &repo,
                env_root.path(),
                &[],
            ),
            "flip vault.signing false mid-conflict",
        );
        fs::write(repo.join("base.txt"), "resolved3\n").expect("resolve");
        assert_cli_success(
            &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root.path(), &[]),
            "add resolved",
        );
        assert_cli_success(
            &run_cp_vault_iso(&["cherry-pick", "--continue"], &repo, env_root.path(), &[]),
            "AC72 continue InheritVault",
        );
        assert_eq!(
            cp_gpgsig_count(&repo, env_root.path()),
            1,
            "AC72 InheritVault snapshot must survive mid-conflict config change"
        );
    }

    // AC73: InheritVault snapshot fails with LBR-AUTH-001 when key removed before --continue
    {
        let env_root = tempfile::tempdir().expect("tempdir");
        let repo = init_cp_vault_repo(env_root.path());
        let sha =
            create_cp_conflict_commit(&repo, env_root.path(), "c_key", "ours4\n", "theirs4\n");
        assert_cli_success(
            &run_cp_vault_iso(
                &["config", "set", "vault.signing", "true"],
                &repo,
                env_root.path(),
                &[],
            ),
            "vault.signing true",
        );
        let conflict = run_cp_vault_iso(&["cherry-pick", &sha], &repo, env_root.path(), &[]);
        assert!(!conflict.status.success(), "expected conflict");
        fs::write(repo.join("base.txt"), "resolved4\n").expect("resolve");
        assert_cli_success(
            &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root.path(), &[]),
            "add resolved",
        );
        let keys_dir = env_root.path().join("home/.libra/vault-keys");
        let keys_off = env_root.path().join("home/.libra/vault-keys.off");
        fs::rename(&keys_dir, &keys_off).expect("move keys aside");
        let cont = run_cp_vault_iso(&["cherry-pick", "--continue"], &repo, env_root.path(), &[]);
        assert!(
            !cont.status.success(),
            "AC73 continue without key must fail"
        );
        let stderr = String::from_utf8_lossy(&cont.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-AUTH-001"),
            "AC73 expected LBR-AUTH-001:\n{stderr}"
        );
        fs::rename(&keys_off, &keys_dir).expect("restore keys");
    }
}

#[test]
fn vault_signing_continue_missing_key_leaves_head_and_count() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_cp_vault_repo(env_root.path());
    let sha = create_cp_conflict_commit(&repo, env_root.path(), "c_cnt", "ours5\n", "theirs5\n");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "vault.signing true",
    );
    let conflict = run_cp_vault_iso(&["cherry-pick", &sha], &repo, env_root.path(), &[]);
    assert!(!conflict.status.success(), "expected conflict");
    fs::write(repo.join("base.txt"), "resolved5\n").expect("resolve");
    assert_cli_success(
        &run_cp_vault_iso(&["add", "base.txt"], &repo, env_root.path(), &[]),
        "add resolved",
    );
    let head_before = String::from_utf8_lossy(
        &run_cp_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout,
    )
    .trim()
    .to_string();
    let count_before = cp_rev_list_count(&repo, env_root.path());
    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    fs::rename(&keys_dir, &keys_off).expect("move keys aside");

    let cont = run_cp_vault_iso(&["cherry-pick", "--continue"], &repo, env_root.path(), &[]);
    assert!(!cont.status.success());
    assert_eq!(
        String::from_utf8_lossy(
            &run_cp_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout
        )
        .trim(),
        head_before,
        "AC74 HEAD must not move"
    );
    assert_eq!(
        cp_rev_list_count(&repo, env_root.path()),
        count_before,
        "AC75 commit count must not change"
    );
    fs::rename(&keys_off, &keys_dir).expect("restore keys");
}

#[test]
fn vault_signing_failure_leaves_commit_count_unchanged() {
    let env_root = tempfile::tempdir().expect("tempdir");
    let repo = init_cp_vault_repo(env_root.path());
    let side = create_cp_side_commit(&repo, env_root.path(), "side_fail", "side_fail.txt");
    assert_cli_success(
        &run_cp_vault_iso(
            &["config", "set", "vault.signing", "true"],
            &repo,
            env_root.path(),
            &[],
        ),
        "vault.signing true",
    );
    let head_before = String::from_utf8_lossy(
        &run_cp_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout,
    )
    .trim()
    .to_string();
    let count_before = cp_rev_list_count(&repo, env_root.path());
    let keys_dir = env_root.path().join("home/.libra/vault-keys");
    let keys_off = env_root.path().join("home/.libra/vault-keys.off");
    fs::rename(&keys_dir, &keys_off).expect("move keys aside");

    let out = run_cp_vault_iso(&["cherry-pick", &side], &repo, env_root.path(), &[]);
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(
            &run_cp_vault_iso(&["rev-parse", "HEAD"], &repo, env_root.path(), &[]).stdout
        )
        .trim(),
        head_before,
        "AC33 HEAD must remain unchanged"
    );
    assert_eq!(
        cp_rev_list_count(&repo, env_root.path()),
        count_before,
        "AC79 commit count must remain unchanged"
    );
    fs::rename(&keys_off, &keys_dir).expect("restore keys");
}

/// I1041-06: `src/command/cherry_pick.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn cherry_pick_routes_index_publish() {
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
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    std::fs::write(p.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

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
        &run_libra_command(&["cherry-pick", "side"], p),
        "cherry-pick side",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "cherry-pick must bump index-tx epoch (before={before}, after={after})"
    );
}

// ============================================================================
// SAA-07 (#731 / TC-0524 / t3505#17): cherry-pick --empty=keep + show format:%B
// ============================================================================

#[test]
fn cherry_pick_empty_keep_show_message_matches_git() {
    use std::process::Command;

    let work = tempfile::tempdir().expect("work dir");
    let libra_repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    std::fs::create_dir_all(&libra_repo).expect("mkdir libra repo");
    std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
    std::fs::create_dir_all(&home).expect("mkdir home");

    // Libra fixture matching t3505#17: base -> main adds file2; fork adds same file2;
    // detach at fork^0; cherry-pick --empty=keep main.
    init_repo_via_cli(&libra_repo);
    configure_identity_via_cli(&libra_repo);
    std::fs::write(libra_repo.join("file1"), "base\n").expect("write file1");
    assert_cli_success(
        &run_libra_command(&["add", "file1"], &libra_repo),
        "add file1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &libra_repo),
        "base commit",
    );
    std::fs::write(libra_repo.join("file2"), "same\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file2"], &libra_repo),
        "add file2",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add file2 on main", "--no-verify"],
            &libra_repo,
        ),
        "main commit",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "fork", "HEAD~1"], &libra_repo),
        "switch -c fork",
    );
    std::fs::write(libra_repo.join("file2"), "same\n").expect("write fork file2");
    assert_cli_success(
        &run_libra_command(&["add", "file2"], &libra_repo),
        "add fork file2",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add file2 on the side", "--no-verify"],
            &libra_repo,
        ),
        "fork commit",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "fork"], &libra_repo),
        "detach at fork",
    );
    let before_head = cp_rev_parse(&libra_repo, "HEAD");
    let pick_out = run_libra_command(&["cherry-pick", "--empty=keep", "main"], &libra_repo);
    assert_cli_success(&pick_out, "AC1 cherry-pick --empty=keep main");
    let after_head = cp_rev_parse(&libra_repo, "HEAD");
    assert_ne!(
        after_head, before_head,
        "AC1 HEAD must advance with new empty commit"
    );
    let libra_show = run_libra_command(
        &["show", "--no-patch", "--pretty=format:%B", "HEAD"],
        &libra_repo,
    );
    assert_cli_success(&libra_show, "libra show --no-patch --pretty=format:%B HEAD");

    // Git 2.56.0 reference fixture.
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    std::fs::write(git_repo.join("file1"), "base\n").expect("write git file1");
    git(&["add", "file1"]);
    git(&["commit", "-q", "-m", "base"]);
    std::fs::write(git_repo.join("file2"), "same\n").expect("write git file2");
    git(&["add", "file2"]);
    git(&["commit", "-q", "-m", "add file2 on main"]);
    git(&["checkout", "-q", "-b", "fork", "HEAD~1"]);
    std::fs::write(git_repo.join("file2"), "same\n").expect("write git fork file2");
    git(&["add", "file2"]);
    git(&["commit", "-q", "-m", "add file2 on the side"]);
    git(&["checkout", "-q", "fork^0"]);
    git(&["cherry-pick", "--empty=keep", "main"]);
    let git_show = git(&["show", "--no-patch", "--pretty=format:%B", "HEAD"]);

    assert_eq!(
        libra_show.stdout, b"add file2 on main\n",
        "AC1 exact message bytes with single trailing newline"
    );
    assert_eq!(
        libra_show.stdout, git_show.stdout,
        "AC1 cherry-pick --empty=keep + show --no-patch --pretty=format:%B must match Git byte-for-byte"
    );
}

// ===========================================================================
// SAA-03 (#725): --empty mutual exclusion, explicit --empty=stop, multi-commit
// ===========================================================================

/// SAA-03 AC1 (t3505#14 / TC-0427): `--empty=<mode>` is mutually exclusive with
/// `--continue`, `--skip`, `--abort`, and `--quit` at parse time (exit 129).
#[test]
fn saa03_empty_conflicts_with_sequencer_controls_tc0427() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    for mode in ["stop", "drop", "keep"] {
        for control in ["--continue", "--skip", "--abort", "--quit"] {
            let empty_arg = format!("--empty={mode}");
            let out = run_libra_command(&["cherry-pick", &empty_arg, control], p);
            assert_eq!(
                out.status.code(),
                Some(129),
                "{empty_arg} {control} must fail at parse time with exit 129: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let (_h, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(report.error_code, "LBR-CLI-002", "{empty_arg} {control}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("cannot be used with")
                    && stderr.contains("--empty")
                    && stderr.contains(control),
                "stderr must name both --empty and {control}: {stderr}"
            );
        }
    }
}

/// SAA-03 AC2 (t3505#15 / TC-0522): explicit `cherry-pick --empty=stop <commit>`
/// on detached `fork^0` stops with exit 1 (`LBR-CONFLICT-001`), preserves active
/// sequencer state, and cleanly supports follow-up `--skip` and `--abort`.
#[test]
fn saa03_explicit_empty_stop_detached_fork_t3505_15_tc0522() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("file2"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file2"], p), "add main file2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add file2 on main", "--no-verify"], p),
        "commit main file2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "fork", "HEAD~1"], p),
        "checkout fork",
    );
    std::fs::write(p.join("file2"), "same\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file2"], p), "add fork file2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add file2 on the side", "--no-verify"], p),
        "commit fork file2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "fork^0"], p),
        "detach at fork^0",
    );
    let fork_oid = cp_rev_parse(p, "HEAD");

    // 1. Stop and recover via `--skip`.
    let stop1 = run_libra_command(&["cherry-pick", "--empty=stop", "main"], p);
    assert_eq!(stop1.status.code(), Some(1), "empty=stop exits 1");
    let (_h, report) = parse_cli_error_stderr(&stop1.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        String::from_utf8_lossy(&stop1.stderr).contains("The previous cherry-pick is now empty"),
        "expected empty diagnostic: {}",
        String::from_utf8_lossy(&stop1.stderr)
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "--skip after detached --empty=stop",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), fork_oid);

    // 2. Stop again and recover via `--abort`.
    let stop2 = run_libra_command(&["cherry-pick", "--empty=stop", "main"], p);
    assert_eq!(stop2.status.code(), Some(1), "second empty=stop exits 1");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "--abort after detached --empty=stop",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), fork_oid);
}

/// SAA-03 AC3/AC4 (`DEFER-SA-11`): multi-commit empty stop `cherry-pick <R> <V>`
/// preserves `<V>` in `todo` and recovers cleanly via `--skip`,
/// `commit --allow-empty && --continue`, and `--quit`.
#[test]
fn saa03_multi_commit_empty_stop_recovery_defer_sa_11() {
    let setup = || {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], p),
            "switch feature",
        );
        std::fs::write(p.join("r.txt"), "same\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "r.txt"], p), "add r");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "commit R", "--no-verify"], p),
            "commit R",
        );
        let r_oid = cp_rev_parse(p, "HEAD");
        std::fs::write(p.join("v.txt"), "value\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "v.txt"], p), "add v");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "commit V", "--no-verify"], p),
            "commit V",
        );
        let v_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        std::fs::write(p.join("r.txt"), "same\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "r.txt"], p), "add main r");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main already has R", "--no-verify"], p),
            "commit main r",
        );
        let base_head = cp_rev_parse(p, "HEAD");
        (repo, r_oid, v_oid, base_head)
    };

    // 1. `--skip` drops <R> and lands <V>.
    let (repo, r_oid, v_oid, base_head) = setup();
    let p = repo.path();
    let stop = run_libra_command(&["cherry-pick", "--empty=stop", &r_oid, &v_oid], p);
    assert_eq!(stop.status.code(), Some(1), "stops at redundant R");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "--skip drops R and lands V",
    );
    assert_eq!(std::fs::read_to_string(p.join("v.txt")).unwrap(), "value\n");
    let subjects = log_subjects(p);
    assert_eq!(subjects[0], "commit V");
    assert_eq!(subjects[1], "main already has R");
    assert_ne!(cp_rev_parse(p, "HEAD"), base_head);

    // 2. `commit --allow-empty --no-edit` followed by `--continue` keeps <R> and lands <V>.
    let (repo, r_oid, v_oid, _) = setup();
    let p = repo.path();
    let stop = run_libra_command(&["cherry-pick", "--empty=stop", &r_oid, &v_oid], p);
    assert_eq!(stop.status.code(), Some(1), "stops at redundant R");
    assert_cli_success(
        &run_libra_command(&["commit", "--allow-empty", "--no-edit", "--no-verify"], p),
        "commit --allow-empty keeps R",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "--continue lands V after commit --allow-empty",
    );
    let subjects = log_subjects(p);
    assert_eq!(subjects[0], "commit V");
    assert_eq!(subjects[1], "commit R");
    assert_eq!(subjects[2], "main already has R");

    // 3. `--quit` clears state without altering HEAD or index.
    let (repo, r_oid, v_oid, base_head) = setup();
    let p = repo.path();
    let stop = run_libra_command(&["cherry-pick", "--empty=stop", &r_oid, &v_oid], p);
    assert_eq!(stop.status.code(), Some(1));
    assert_cli_success(&run_libra_command(&["cherry-pick", "--quit"], p), "--quit");
    assert_eq!(cp_rev_parse(p, "HEAD"), base_head);
    assert!(!p.join("v.txt").exists());
    let after_quit = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(!after_quit.status.success(), "no state left after --quit");
}

// ===========================================================================
// SAA-04 (#726): non-linear A..B order, syntax, -m in range, rerere controls
// ===========================================================================

/// SAA-04 AC1: non-linear DAG commit order matches `git rev-list --reverse`
/// (interleaved & equal timestamps) and supports `..B`, `A..`, `A...B`, `^A B`.
#[test]
fn saa04_non_linear_range_order_and_syntax_matches_git() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    let commit_at = |ts: &str, msg: &str, file: &str, content: &str| -> String {
        std::fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        let date = format!("{ts} +0000");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                p,
                &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
            ),
            msg,
        );
        cp_rev_parse(p, "HEAD")
    };

    let root = commit_at("1700000000", "root-base", "base.txt", "base\n");
    let m1 = commit_at("1700000100", "m1", "m1.txt", "m1\n");
    let m2 = commit_at("1700000300", "m2", "m2.txt", "m2\n");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side", &root], p),
        "branch side",
    );
    let _s1 = commit_at("1700000200", "s1", "s1.txt", "s1\n");
    let _s2 = commit_at("1700000300", "s2", "s2.txt", "s2\n");
    let s3 = commit_at("1700000400", "s3", "s3.txt", "s3\n");

    // 1. Symmetric difference `m2...s3`: expected reverse order matches Git 2.56:
    //    m1 (100), s1 (200), s2 (300), m2 (300), s3 (400).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "dest-sym", &root], p),
        "dest-sym",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &format!("{m2}...{s3}")], p),
        "cherry-pick A...B",
    );
    let sym_subjects: Vec<String> = log_subjects(p)
        .into_iter()
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    assert_eq!(sym_subjects, vec!["m1", "s1", "s2", "m2", "s3"]);

    // 2. Open-ended `..side` (HEAD=root..side => s1, s2, s3).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "dest-open-left", &root], p),
        "dest-open-left",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "..side"], p),
        "cherry-pick ..side",
    );
    let open_left: Vec<String> = log_subjects(p)
        .into_iter()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    assert_eq!(open_left, vec!["s1", "s2", "s3"]);

    // 3. Negative ref `^root side` (equivalent to root..side) and `A..` (m1..HEAD on m2).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "dest-neg", &root], p),
        "dest-neg",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &format!("^{root}"), "side"], p),
        "cherry-pick ^root side",
    );
    let neg_subjects: Vec<String> = log_subjects(p)
        .into_iter()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    assert_eq!(neg_subjects, vec!["s1", "s2", "s3"]);

    // 4. Open-ended `A..` (from m1 to HEAD=m2 -> picks m2 onto m2 with --empty=keep).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "dest-open-right", &m2], p),
        "dest-open-right",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--empty=keep", &format!("{m1}..")], p),
        "cherry-pick m1..",
    );
    assert_eq!(log_subjects(p)[0], "m2");
}

/// SAA-04 AC2: merge commits inside a range without `-m` stop mid-range with
/// clean sequencer state (`--abort`/`--skip` work); passing `-m 1` on a mixed
/// range containing single-parent and merge commits succeeds cleanly.
#[test]
fn saa04_merge_in_range_and_mixed_mainline() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let root = cp_rev_parse(p, "HEAD");

    std::fs::write(p.join("m.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "add m");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main1", "--no-verify"], p),
        "commit main1",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side", &root], p),
        "branch side",
    );
    std::fs::write(p.join("s.txt"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "s.txt"], p), "add s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side1", "--no-verify"], p),
        "commit side1",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side", "-m", "merge_side"], p),
        "merge side",
    );
    let merge_oid = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("after.txt"), "after\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "after.txt"], p), "add after");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "after", "--no-verify"], p),
        "commit after",
    );
    let after = cp_rev_parse(p, "HEAD");

    // 1. Without `-m`: lands commits before the merge, fails on merge_side
    //    keeping sequencer state active so `--abort` restores `root` cleanly.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "no-m-range", &root], p),
        "no-m-range",
    );
    let fail = run_libra_command(&["cherry-pick", &format!("{root}..{after}")], p);
    assert_eq!(fail.status.code(), Some(129), "merge in range fails");
    assert_ne!(cp_rev_parse(p, "HEAD"), root, "earlier commits landed");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "--abort rolls back mid-range merge stop",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), root);

    // 2. With `-m 1` on mixed commits `[merge_oid, after]` (a merge + single-parent).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "mixed-m1", &root], p),
        "mixed-m1",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-m", "1", &merge_oid, &after], p),
        "-m 1 applies merge + single-parent commit",
    );
    assert!(p.join("s.txt").exists(), "merge -m 1 brought s.txt");
    assert!(
        p.join("after.txt").exists(),
        "single-parent brought after.txt"
    );

    // 3. `-m 0` is rejected immediately with exit 129.
    let m0 = run_libra_command(&["cherry-pick", "-m", "0", &merge_oid], p);
    assert_eq!(m0.status.code(), Some(129));
}

/// SAA-04 AC3 (`DEFER-SA-06`): `--rerere-autoupdate` and `--no-rerere-autoupdate`
/// are mutually exclusive with ALL four sequencer controls (`--continue`,
/// `--skip`, `--abort`, `--quit`).
#[test]
fn saa04_rerere_autoupdate_conflicts_with_all_controls() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    for flag in ["--rerere-autoupdate", "--no-rerere-autoupdate"] {
        for control in ["--continue", "--skip", "--abort", "--quit"] {
            let out = run_libra_command(&["cherry-pick", control, flag], p);
            assert_eq!(
                out.status.code(),
                Some(129),
                "{control} {flag} must fail with exit 129: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let (_h, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(report.error_code, "LBR-CLI-002", "{control} {flag}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("cannot be used with")
                    && stderr.contains(control)
                    && stderr.contains(flag),
                "stderr must name {control} and {flag}: {stderr}"
            );
        }
    }
}

/// SAA-04 AC4 (`DEFER-SA-16` / `t3504#4-#6` / TC-0442..TC-0444): full range
/// `foo..bar-main` across TWO conflicts (`foo`, then `bar` after `--continue`)
/// under `--rerere-autoupdate`, `rerere.autoUpdate=true`, and `--no-rerere-autoupdate`.
#[test]
fn saa04_rerere_range_t3504_4_5_6_tc0442_0444() {
    let build_two_conflict_fixture = || {
        let (repo, foo, _foo_main, bar_main) = rerere_range_fixture();
        let p = repo.path();
        // Also pre-record the second conflict (`bar` add/add) in rerere cache.
        let _ = run_libra_command(&["cherry-pick", &bar_main], p);
        std::fs::write(p.join("bar"), "bar-resolved\n").unwrap();
        assert_cli_success(&run_libra_command(&["rerere"], p), "rerere record bar");
        assert_cli_success(
            &run_libra_command(&["cherry-pick", "--abort"], p),
            "abort bar recording",
        );
        (repo, format!("{foo}..{bar_main}"))
    };

    let is_stage0_clean = |p: &std::path::Path, file: &str| -> bool {
        let out = run_libra_command(&["ls-files", "--stage", "--", file], p);
        let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        lines.len() == 1 && lines[0].contains(&format!(" 0\t{file}"))
    };

    // t3504#4 (TC-0442): explicit `--rerere-autoupdate` stages BOTH foo and bar across `--continue`.
    let (repo, range) = build_two_conflict_fixture();
    let p = repo.path();
    let stop1 = run_libra_command(&["cherry-pick", "--rerere-autoupdate", &range], p);
    assert!(!stop1.status.success(), "t3504#4 stops on foo");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).unwrap(),
        "foo-resolved\n"
    );
    assert!(is_stage0_clean(p, "foo"), "t3504#4 foo auto-staged");
    let stop2 = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(!stop2.status.success(), "t3504#4 stops on bar");
    assert_eq!(
        std::fs::read_to_string(p.join("bar")).unwrap(),
        "bar-resolved\n"
    );
    assert!(
        is_stage0_clean(p, "bar"),
        "t3504#4 bar auto-staged after --continue"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "t3504#4 final --continue completes",
    );

    // t3504#5 (TC-0443): `rerere.autoUpdate=true` stages BOTH foo and bar across `--continue`.
    let (repo, range) = build_two_conflict_fixture();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "rerere.autoUpdate", "true"], p),
        "set rerere.autoUpdate",
    );
    let stop1 = run_libra_command(&["cherry-pick", &range], p);
    assert!(!stop1.status.success(), "t3504#5 stops on foo");
    assert!(is_stage0_clean(p, "foo"), "t3504#5 foo auto-staged");
    let stop2 = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(!stop2.status.success(), "t3504#5 stops on bar");
    assert!(is_stage0_clean(p, "bar"), "t3504#5 bar auto-staged");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "t3504#5 final --continue completes",
    );

    // t3504#6 (TC-0444): `rerere.autoUpdate=true` + `--no-rerere-autoupdate`
    // resolves BOTH foo and bar in worktree while leaving BOTH unstaged across `--continue`.
    let (repo, range) = build_two_conflict_fixture();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "rerere.autoUpdate", "true"], p),
        "set rerere.autoUpdate",
    );
    let stop1 = run_libra_command(&["cherry-pick", "--no-rerere-autoupdate", &range], p);
    assert!(!stop1.status.success(), "t3504#6 stops on foo");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).unwrap(),
        "foo-resolved\n"
    );
    assert!(
        !is_stage0_clean(p, "foo"),
        "t3504#6 foo must remain unstaged"
    );
    assert_cli_success(&run_libra_command(&["add", "foo"], p), "stage foo");
    let stop2 = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(!stop2.status.success(), "t3504#6 stops on bar");
    assert_eq!(
        std::fs::read_to_string(p.join("bar")).unwrap(),
        "bar-resolved\n"
    );
    assert!(
        !is_stage0_clean(p, "bar"),
        "t3504#6 bar must remain unstaged after --continue"
    );
    assert_cli_success(&run_libra_command(&["add", "bar"], p), "stage bar");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "t3504#6 final --continue completes",
    );
}

/// SAA-04 AC5: `cherry-pick -n first..fourth` (TC-0482 / `t3508#9`),
/// `cherry-pick --ff first..fourth` (TC-0514 / `t3508#8`), and `cherry-pick E..G`
/// inside a `rebase --continue` flow (TC-2332 / `t3430#28`).
#[test]
fn saa04_range_combinations_t3508_8_9_and_t3430_28() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let first = cp_rev_parse(p, "HEAD");
    for (name, content) in [
        ("two.txt", "2\n"),
        ("three.txt", "3\n"),
        ("four.txt", "4\n"),
    ] {
        std::fs::write(p.join(name), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", name], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], p),
            name,
        );
    }
    let fourth = cp_rev_parse(p, "HEAD");

    // 1. t3508#9 (TC-0482): `cherry-pick -n first..fourth` stages all changes without advancing HEAD.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "t3508-n", &first], p),
        "switch t3508-n",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-n", &format!("{first}..{fourth}")], p),
        "cherry-pick -n first..fourth",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), first, "-n must not advance HEAD");
    for name in ["two.txt", "three.txt", "four.txt"] {
        assert!(p.join(name).exists(), "{name} staged by -n range");
    }

    // 2. t3508#8 (TC-0514): `cherry-pick --ff first..fourth` fast-forwards HEAD directly to fourth.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &first], p),
        "reset to first",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--ff", &format!("{first}..{fourth}")], p),
        "cherry-pick --ff first..fourth",
    );
    assert_eq!(
        cp_rev_parse(p, "HEAD"),
        fourth,
        "--ff range fast-forwards directly to fourth without hash drift"
    );

    // 3. t3430#28 (TC-2332): `cherry-pick E..G` in a `rebase --continue` sequence
    //    (verify cherry-pick range works cleanly before/after rebase conflict resolution).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "base-rb", &first], p),
        "base-rb",
    );
    std::fs::write(p.join("shared.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add shared");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "E", "--no-verify"], p),
        "commit E",
    );
    let e_oid = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f.txt"), "F\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "F", "--no-verify"], p),
        "commit F",
    );
    std::fs::write(p.join("g.txt"), "G\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "g.txt"], p), "add g");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "G", "--no-verify"], p),
        "commit G",
    );
    let g_oid = cp_rev_parse(p, "HEAD");

    // Diverge upstream & feature on shared.txt, rebase feature onto upstream,
    // resolve conflict + rebase --continue, then cherry-pick E..G cleanly.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "up-rb", &e_oid], p),
        "up-rb",
    );
    std::fs::write(p.join("shared.txt"), "upstream\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add up");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "up edit", "--no-verify"], p),
        "up edit",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feat-rb", &e_oid], p),
        "feat-rb",
    );
    std::fs::write(p.join("shared.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat edit", "--no-verify"], p),
        "feat edit",
    );
    let rb_stop = run_libra_command(&["rebase", "up-rb"], p);
    assert!(!rb_stop.status.success(), "rebase stops on conflict");
    std::fs::write(p.join("shared.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], p),
        "stage resolved",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--continue"], p),
        "rebase --continue finishes",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &format!("{e_oid}..{g_oid}")], p),
        "cherry-pick E..G after rebase --continue",
    );
    assert_eq!(std::fs::read_to_string(p.join("f.txt")).unwrap(), "F\n");
    assert_eq!(std::fs::read_to_string(p.join("g.txt")).unwrap(), "G\n");
}

// ===========================================================================
// SAA-06 (#730): general unborn HEAD cherry-pick & --ff staged protection
// ===========================================================================

/// SAA-06 AC1/AC4: on an unborn branch, `--ff <root>`, `--ff <non-root>`,
/// non-`--ff` `<root>`, non-`--ff` `<non-root>`, and `-n <commit>` all work.
#[test]
fn saa06_unborn_general_cherry_pick_modes() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let c1 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f2.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add f2", "--no-verify"], p),
        "commit f2",
    );
    let c2 = cp_rev_parse(p, "HEAD");

    // 1. Unborn `--ff <non-root>` replays c2 onto empty tree and creates a root commit.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-ff-nonroot"], p),
        "orphan unborn-ff-nonroot",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--ff", &c2], p),
        "unborn --ff non-root succeeds",
    );
    assert_eq!(std::fs::read_to_string(p.join("f2.txt")).unwrap(), "two\n");
    assert!(!p.join("tracked.txt").exists(), "only f2.txt added");
    let parents = run_libra_command(&["rev-list", "--parents", "-n", "1", "HEAD"], p);
    assert_eq!(
        String::from_utf8_lossy(&parents.stdout)
            .split_whitespace()
            .count(),
        1,
        "unborn --ff non-root creates a parentless root commit"
    );

    // 2. Unborn non-`--ff` `<root>` replays c1 and creates a root commit (t3501#8-#9 building block).
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-nonff-root"], p),
        "orphan unborn-nonff-root",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &c1], p),
        "unborn non-ff root succeeds",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "tracked\n"
    );
    let parents = run_libra_command(&["rev-list", "--parents", "-n", "1", "HEAD"], p);
    assert_eq!(
        String::from_utf8_lossy(&parents.stdout)
            .split_whitespace()
            .count(),
        1,
        "unborn non-ff root creates a parentless root commit"
    );

    // 3. Unborn `-n <non-root>` stages changes without creating a commit.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-nocommit"], p),
        "orphan unborn-nocommit",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-n", &c2], p),
        "unborn -n succeeds",
    );
    assert_eq!(std::fs::read_to_string(p.join("f2.txt")).unwrap(), "two\n");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success(),
        "HEAD remains unborn after -n"
    );
}

/// SAA-06 AC2: multi-commit and conflict cherry-pick starting on an unborn
/// branch supports `--continue`, `--skip`, `--abort`, `--quit`, suppresses
/// `ORIG_HEAD` when `head_orig` is all-zero, and passes `libra gc` safely.
#[test]
fn saa06_unborn_conflict_lifecycle_orig_head_and_gc() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let c1 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f2.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "c2",
    );
    let c2 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("tracked.txt"), "modified\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "c3",
    );
    let c3 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f2.txt"), "two-mod\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add c4");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c4", "--no-verify"], p),
        "c4",
    );
    let c4 = cp_rev_parse(p, "HEAD");

    // 1. Conflict on commit #1 (c3 modifies tracked.txt absent on unborn):
    //    verify ORIG_HEAD is NOT a fake zero-OID, `libra gc` succeeds, and `--continue` creates root + lands c2.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-cont"], p),
        "orphan unborn-cont",
    );
    let conflict = run_libra_command(&["cherry-pick", &c3, &c2], p);
    assert!(!conflict.status.success(), "c3 conflicts on unborn");
    let orig_head = run_libra_command(&["rev-parse", "--verify", "ORIG_HEAD"], p);
    assert!(
        !orig_head.status.success(),
        "ORIG_HEAD must not resolve to a synthetic zero-OID on unborn cherry-pick: stdout={}",
        String::from_utf8_lossy(&orig_head.stdout)
    );
    assert_cli_success(
        &run_libra_command(&["gc"], p),
        "libra gc succeeds while unborn cherry-pick is paused",
    );
    std::fs::write(p.join("tracked.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "resolve conflict",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "unborn --continue creates root and lands c2",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "resolved\n"
    );
    assert_eq!(std::fs::read_to_string(p.join("f2.txt")).unwrap(), "two\n");
    assert_eq!(log_subjects(p), vec!["c2", "c3"]);

    // 2. Conflict on commit #1 -> `--skip` skips c3 and lands c2 as root commit.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-skip"], p),
        "orphan unborn-skip",
    );
    let conflict = run_libra_command(&["cherry-pick", &c3, &c2], p);
    assert!(!conflict.status.success());
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "unborn --skip promotes c2 to root commit",
    );
    assert!(!p.join("tracked.txt").exists());
    assert_eq!(std::fs::read_to_string(p.join("f2.txt")).unwrap(), "two\n");
    assert_eq!(log_subjects(p), vec!["c2"]);

    // 3. Conflict on commit #2 after commit #1 born the branch (`cherry-pick c1 c4`):
    //    `--abort` deletes the created branch ref and restores unborn state cleanly.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-abort2"], p),
        "orphan unborn-abort2",
    );
    std::fs::write(p.join("keep-untracked.txt"), "keep\n").unwrap();
    let conflict = run_libra_command(&["cherry-pick", &c1, &c4], p);
    assert!(!conflict.status.success(), "c4 conflicts after c1 lands");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "unborn --abort restores branch back to unborn",
    );
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success(),
        "HEAD is unborn again after --abort"
    );
    assert!(
        !p.join("tracked.txt").exists(),
        "files created during sequence cleaned up"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("keep-untracked.txt")).unwrap(),
        "keep\n",
        "unrelated untracked file preserved"
    );

    // 4. Conflict on commit #1 -> `--quit` clears state without touching worktree.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-quit"], p),
        "orphan unborn-quit",
    );
    let conflict = run_libra_command(&["cherry-pick", &c3], p);
    assert!(!conflict.status.success());
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--quit"], p),
        "unborn --quit clears state",
    );
    assert!(
        !run_libra_command(&["cherry-pick", "--abort"], p)
            .status
            .success()
    );
}

/// SAA-06 AC3 (`DEFER-SA-22`): born-branch `cherry-pick --ff` refuses staged
/// entries and dirty touched worktree files rather than discarding them via
/// `reset --hard`, while preserving unstaged edits on untouched files.
#[test]
fn saa06_born_ff_protects_staged_entries_and_preserves_untouched_edits() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let c1 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("f2.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "c2",
    );
    let c2 = cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("tracked.txt"), "tracked-v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "c3",
    );
    let c3 = cp_rev_parse(p, "HEAD");

    // 1. Staged unrelated file must block born `--ff` without discarding it.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ff-staged", &c1], p),
        "switch ff-staged",
    );
    std::fs::write(p.join("extra.txt"), "keep-staged\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "stage extra");
    let refused = run_libra_command(&["cherry-pick", "--ff", &c2], p);
    assert!(
        !refused.status.success(),
        "born --ff must refuse staged entry"
    );
    let (_h, report) = parse_cli_error_stderr(&refused.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(cp_rev_parse(p, "HEAD"), c1, "HEAD unchanged");
    assert_eq!(
        std::fs::read_to_string(p.join("extra.txt")).unwrap(),
        "keep-staged\n",
        "staged file preserved"
    );

    // 2. Unstaged modification to an UNTOUCHED file (`tracked.txt` when c1->c2 only adds `f2.txt`)
    //    must succeed AND preserve the local edit (Git `checkout_fast_forward`).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "ff-untouched", &c1], p),
        "switch ff-untouched",
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard", &c1], p), "clean");
    std::fs::write(p.join("tracked.txt"), "local-untouched-edit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--ff", &c2], p),
        "born --ff succeeds with unstaged edit on untouched file",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), c2);
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "local-untouched-edit\n",
        "unstaged edit on untouched file preserved"
    );
    assert_eq!(std::fs::read_to_string(p.join("f2.txt")).unwrap(), "two\n");

    // 3. Unstaged modification to a TOUCHED file (`tracked.txt` when c2->c3 modifies `tracked.txt`)
    //    must be refused without overwriting the worktree file.
    let dirty_refused = run_libra_command(&["cherry-pick", "--ff", &c3], p);
    assert!(
        !dirty_refused.status.success(),
        "born --ff must refuse dirty touched file"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), c2, "HEAD unchanged");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "local-untouched-edit\n",
        "dirty touched file preserved"
    );
}

/// MP2-21 (#1028, TC-3030 / `t8003-blame-corner-cases.sh#15`): conflicted
/// `cherry-pick` (including `HEAD@{1}`) exits with Git exit code 1 while
/// keeping `LBR-CONFLICT-001`, JSON `exit_code: 1`, conflict markers, index
/// stages 1/2/3, and persisted state resumable through `add` + `--continue` + `blame`.
#[test]
fn mp2_21_cherry_pick_conflict_exits_1_tc3030_t8003() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("uno"), "uno\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "uno"], p), "add uno");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial uno", "--no-verify"], p),
        "commit initial uno",
    );

    std::fs::write(p.join("uno"), "uno\ndos-a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "uno"], p), "add dos-a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dos-a", "--no-verify"], p),
        "commit dos-a",
    );

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD^"], p),
        "reset to base",
    );
    std::fs::write(p.join("uno"), "uno\ndos-b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "uno"], p), "add dos-b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "dos-b", "--no-verify"], p),
        "commit dos-b",
    );

    // HEAD@{1} points to the reset-away `dos-a` commit (note: reset moved HEAD
    // once, then commit moved HEAD again, so `dos-a` is `HEAD@{2}`).
    let conflict = run_libra_command(&["cherry-pick", "HEAD@{2}"], p);
    assert_eq!(
        conflict.status.code(),
        Some(1),
        "conflicted cherry-pick must exit 1 (MP2-21 / TC-3030): {}",
        String::from_utf8_lossy(&conflict.stderr)
    );
    let (_human, report) = parse_cli_error_stderr(&conflict.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.exit_code, 1);

    let unmerged = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&unmerged, "ls-files -u");
    let unmerged_stdout = String::from_utf8_lossy(&unmerged.stdout);
    assert!(
        unmerged_stdout.contains(" 1\tuno")
            && unmerged_stdout.contains(" 2\tuno")
            && unmerged_stdout.contains(" 3\tuno"),
        "expected stages 1/2/3 on uno: {unmerged_stdout}"
    );
    let body = std::fs::read_to_string(p.join("uno")).unwrap();
    assert!(body.contains("<<<<<<< HEAD") && body.contains(">>>>>>>"));

    // Resolve, stage, continue, and run blame.
    std::fs::write(p.join("uno"), "uno\ndos-a\ndos-b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "uno"], p), "add resolved uno");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "continue after conflict",
    );
    let blame = run_libra_command(&["blame", "uno"], p);
    assert_cli_success(&blame, "blame uno");
    let blame_stdout = String::from_utf8_lossy(&blame.stdout);
    assert!(
        blame_stdout.contains("dos-a") && blame_stdout.contains("dos-b"),
        "blame output should show resolved lines: {blame_stdout}"
    );
}

/// MP2-21 (#1028): `--json` on conflicted `cherry-pick` and `cherry-pick -n`
/// both exit 1 with `LBR-CONFLICT-001` and `exit_code: 1`.
#[test]
fn mp2_21_cherry_pick_and_no_commit_conflict_json_exit_1() {
    let (repo, feat) = conflict_repo();
    let p = repo.path();

    let nocommit = run_libra_command(&["cherry-pick", "--json", "-n", &feat], p);
    assert_eq!(
        nocommit.status.code(),
        Some(1),
        "cherry-pick -n conflict must exit 1"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&nocommit.stderr).expect("valid JSON error envelope for -n");
    assert_eq!(json["ok"], false);
    assert_eq!(json["error_code"], "LBR-CONFLICT-001");
    assert_eq!(json["exit_code"], 1);
    let body = std::fs::read_to_string(p.join("shared.txt")).unwrap();
    assert!(body.contains("<<<<<<< HEAD") && body.contains(">>>>>>>"));

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], p),
        "reset after -n conflict",
    );

    let normal = run_libra_command(&["cherry-pick", "--json", &feat], p);
    assert_eq!(
        normal.status.code(),
        Some(1),
        "cherry-pick conflict must exit 1"
    );
    let json: serde_json::Value =
        serde_json::from_slice(&normal.stderr).expect("valid JSON error envelope");
    assert_eq!(json["ok"], false);
    assert_eq!(json["error_code"], "LBR-CONFLICT-001");
    assert_eq!(json["exit_code"], 1);
}

/// SAA-05 AC3 & AC4 (`DEFER-SA-17`, `DEFER-SA-13`, `DEFER-SA-23`):
/// 1. Full `t3501#8-#9` -> `#12` sequence: orphan unborn non-fast-forward
///    cherry-pick -> `checkout --detach` -> `checkout -b side-branch` -> `cherry-pick -s -`.
/// 2. `cherry-pick -` preserves `LBR-REPO-002` / `LBR-IO-001` error passthrough
///    when the previous-checkout navigation record is corrupt.
#[test]
fn saa05_t3501_orphan_non_ff_detach_signoff_dash_and_error_passthrough() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "initial\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add initial");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial commit", "--no-verify"], p),
        "commit initial",
    );
    let initial = cp_rev_parse(p, "HEAD");

    std::fs::write(p.join("b.txt"), "second\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add second");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second commit", "--no-verify"], p),
        "commit second",
    );
    let second = cp_rev_parse(p, "HEAD");

    // t3501#8-#9: switch --orphan unborn -> non-ff cherry-pick initial -> checkout --detach.
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn"], p),
        "switch --orphan unborn",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &initial], p),
        "non-ff cherry-pick onto unborn branch",
    );
    let unborn_head = cp_rev_parse(p, "HEAD");
    assert_ne!(
        unborn_head, initial,
        "non-ff pick creates a new root commit"
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &second], p),
        "checkout --detach second",
    );

    // t3501#12: create side-branch from initial, then `cherry-pick -s -` picks @{-1} (`second`).
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side-branch", &initial], p),
        "checkout -b side-branch initial",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-s", "-"], p),
        "cherry-pick -s -",
    );
    let body = String::from_utf8_lossy(
        &run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], p).stdout,
    )
    .to_string();
    assert!(
        body.contains("second commit") && body.contains("Signed-off-by: "),
        "cherry-pick -s - must apply previous checkout target with signoff: {body:?}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("b.txt")).unwrap(),
        "second\n"
    );

    // DEFER-SA-23: missing previous-checkout navigation passes through `LBR-CLI-003`.
    let repo_bad = fixture_cache::committed_repo();
    let p_bad = repo_bad.path();
    let missing_out = run_libra_command(&["cherry-pick", "-"], p_bad);
    assert!(
        !missing_out.status.success(),
        "no previous checkout must fail"
    );
    let (_h, report) = parse_cli_error_stderr(&missing_out.stderr);
    assert_eq!(
        report.error_code, "LBR-CLI-003",
        "expected switch missing-target error passthrough, got: {report:?}"
    );
}

/// SAA-05 AC3 (`DEFER-SA-23`): corrupt previous-checkout navigation records
/// fail closed with `LBR-REPO-002` (never masked as `InvalidCommit`).
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn saa05_cherry_pick_dash_corrupt_navigation_preserves_repo_corrupt_code() {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "-c", "topic"], p), "topic");
    let db_url = format!("sqlite://{}?mode=rwc", p.join(".libra/libra.db").display());
    let db = Database::connect(db_url).await.expect("open repo db");
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "UPDATE reflog SET message = 'malformed movement' \
         WHERE id = (SELECT id FROM reflog WHERE ref_name = 'HEAD' \
         AND action IN ('switch', 'checkout') ORDER BY timestamp DESC, id DESC LIMIT 1)"
            .to_string(),
    ))
    .await
    .expect("corrupt navigation reflog");
    db.close().await.expect("close db");

    for cmd in ["cherry-pick", "revert"] {
        let out = run_libra_command(&["--json", cmd, "-"], p);
        assert_eq!(out.status.code(), Some(128), "{cmd} - corrupt nav exit");
        let json: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("valid JSON error");
        assert_eq!(json["error_code"], "LBR-REPO-002", "{cmd} -: {json}");
    }
}

#[test]
fn cherry_pick_conflict_io_failure_rolls_back_index_and_worktree() {
    // Sub-case A: directory obstacle prevents conflict-marker write after
    // `reset_workdir_tracked_only` already modified `clean.txt` and the index
    // was published with unmerged stages. Cherry-pick must fail cleanly, leave
    // ZERO unmerged entries in the index, restore `clean.txt`, and leave no
    // active cherry-pick sequence state.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        std::fs::write(p.join("clean.txt"), "clean-base\n").expect("write clean.txt");
        std::fs::write(p.join("conflict.txt"), "base\n").expect("write conflict.txt");
        assert_cli_success(
            &run_libra_command(&["add", "clean.txt", "conflict.txt"], p),
            "add base files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "create topic branch",
        );
        std::fs::write(p.join("clean.txt"), "clean-theirs\n").expect("update clean.txt");
        std::fs::write(p.join("conflict.txt"), "theirs\n").expect("update conflict.txt");
        assert_cli_success(
            &run_libra_command(&["add", "clean.txt", "conflict.txt"], p),
            "add topic files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic change", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        assert_cli_success(
            &run_libra_command(&["rm", "conflict.txt"], p),
            "rm conflict.txt on main",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", "delete conflict on main", "--no-verify"],
                p,
            ),
            "commit main delete",
        );

        // Place an empty directory obstacle at `conflict.txt` so writing the
        // delete/modify conflict markers fails with an I/O error (`EISDIR`).
        std::fs::create_dir(p.join("conflict.txt")).expect("create directory obstacle");

        let pick = run_libra_command(&["cherry-pick", &topic_oid], p);
        assert!(
            !pick.status.success(),
            "cherry-pick must fail when conflict-marker write hits directory obstacle"
        );
        assert_ne!(
            pick.status.code(),
            Some(1),
            "I/O failure must not report a normal resumable conflict; stderr:\n{}",
            String::from_utf8_lossy(&pick.stderr)
        );

        let unmerged = run_libra_command(&["ls-files", "--unmerged"], p);
        assert_cli_success(&unmerged, "ls-files --unmerged");
        assert!(
            String::from_utf8_lossy(&unmerged.stdout).trim().is_empty(),
            "index must have ZERO unmerged entries after rollback, got:\n{}",
            String::from_utf8_lossy(&unmerged.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(p.join("clean.txt")).expect("read clean.txt"),
            "clean-base\n",
            "clean.txt must be rolled back to its original content"
        );
        assert!(
            p.join("conflict.txt").is_dir(),
            "directory obstacle must remain untouched"
        );
        assert!(
            !p.join(".libra/CHERRY_PICK_HEAD").exists(),
            "CHERRY_PICK_HEAD must not be left behind after I/O rollback"
        );
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status after rollback");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "repository must be clean after rollback, got:\n{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }

    // Sub-case B (Unix): read-only parent directory blocks modify/modify
    // conflict-marker write; index and other modified worktree files roll back.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
        std::fs::write(p.join("clean.txt"), "clean-base\n").expect("write clean.txt");
        std::fs::write(p.join("sub/conflict.txt"), "base\n").expect("write sub/conflict.txt");
        assert_cli_success(
            &run_libra_command(&["add", "clean.txt", "sub/conflict.txt"], p),
            "add base files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        std::fs::write(p.join("clean.txt"), "clean-theirs\n").expect("update clean.txt");
        std::fs::write(p.join("sub/conflict.txt"), "theirs\n").expect("update sub/conflict.txt");
        assert_cli_success(
            &run_libra_command(&["add", "clean.txt", "sub/conflict.txt"], p),
            "add topic",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        std::fs::write(p.join("sub/conflict.txt"), "ours\n").expect("update ours");
        assert_cli_success(
            &run_libra_command(&["add", "sub/conflict.txt"], p),
            "add ours",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main ours", "--no-verify"], p),
            "commit ours",
        );

        let sub_dir = p.join("sub");
        let orig_perms = std::fs::metadata(&sub_dir).expect("stat sub").permissions();
        std::fs::set_permissions(&sub_dir, std::fs::Permissions::from_mode(0o555))
            .expect("chmod 0555 sub");

        // Skip only if running as root where mode 0555 does not block writes.
        let probe_path = sub_dir.join(".perm-probe");
        let enforced = std::fs::write(&probe_path, b"x").is_err();
        if !enforced {
            let _ = std::fs::remove_file(&probe_path);
            let _ = std::fs::set_permissions(&sub_dir, orig_perms);
        } else {
            let pick = run_libra_command(&["cherry-pick", &topic_oid], p);
            let _ = std::fs::set_permissions(&sub_dir, orig_perms);

            assert!(
                !pick.status.success(),
                "cherry-pick must fail when conflict-marker parent dir is read-only"
            );
            let unmerged = run_libra_command(&["ls-files", "--unmerged"], p);
            assert_cli_success(&unmerged, "ls-files --unmerged");
            assert!(
                String::from_utf8_lossy(&unmerged.stdout).trim().is_empty(),
                "index must have ZERO unmerged entries after read-only rollback, got:\n{}",
                String::from_utf8_lossy(&unmerged.stdout)
            );
            assert_eq!(
                std::fs::read_to_string(p.join("clean.txt")).expect("read clean.txt"),
                "clean-base\n",
                "clean.txt must be restored after rollback"
            );
            assert_eq!(
                std::fs::read_to_string(p.join("sub/conflict.txt")).expect("read conflict.txt"),
                "ours\n",
                "sub/conflict.txt must retain its original content"
            );
            let status = run_libra_command(&["status", "--porcelain"], p);
            assert_cli_success(&status, "status after read-only rollback");
            assert!(
                String::from_utf8_lossy(&status.stdout).trim().is_empty(),
                "status must be clean after read-only rollback, got:\n{}",
                String::from_utf8_lossy(&status.stdout)
            );
        }
    }

    // Sub-case C: `cherry-pick --no-commit` I/O failure rolls back both index
    // and previously-written worktree files.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        std::fs::write(p.join("clean.txt"), "clean-base\n").expect("write clean.txt");
        assert_cli_success(&run_libra_command(&["add", "clean.txt"], p), "add clean");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        std::fs::write(p.join("clean.txt"), "clean-theirs\n").expect("update clean.txt");
        std::fs::write(p.join("z_blocked.txt"), "new-file\n").expect("write z_blocked.txt");
        assert_cli_success(
            &run_libra_command(&["add", "clean.txt", "z_blocked.txt"], p),
            "add topic files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        std::fs::create_dir(p.join("z_blocked.txt")).expect("create directory obstacle");

        let pick = run_libra_command(&["cherry-pick", "--no-commit", &topic_oid], p);
        assert!(
            !pick.status.success(),
            "cherry-pick --no-commit must fail on directory obstacle"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("clean.txt")).expect("read clean.txt"),
            "clean-base\n",
            "--no-commit rollback must restore clean.txt"
        );
        let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
        assert_cli_success(&staged, "diff --cached");
        assert!(
            String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
            "--no-commit rollback must restore index cleanly, got:\n{}",
            String::from_utf8_lossy(&staged.stdout)
        );
    }
}

/// Write a loose object directly into `<repo>/.libra/objects` for crafted-tree
/// regression tests without touching global process state or CWD.
fn write_loose_object_in_repo(
    repo_root: &std::path::Path,
    obj_type: git_internal::internal::object::types::ObjectType,
    data: &[u8],
) -> git_internal::hash::ObjectHash {
    let oid = git_internal::hash::ObjectHash::from_type_and_data(obj_type, data);
    let storage =
        libra::utils::client_storage::ClientStorage::try_init(repo_root.join(".libra/objects"))
            .expect("open crafted object storage");
    storage
        .put(&oid, data, obj_type)
        .expect("store crafted loose object");
    oid
}

/// Build and store a crafted commit (with `parent_oid` as single parent) whose
/// root tree is `tree_id`, returning its commit hash string.
fn write_crafted_commit_in_repo(
    repo_root: &std::path::Path,
    parent_oid: &str,
    tree_id: git_internal::hash::ObjectHash,
    message: &str,
) -> String {
    use std::str::FromStr;

    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            ObjectTrait,
            commit::Commit,
            signature::{Signature, SignatureType},
            types::ObjectType,
        },
    };

    let parent = ObjectHash::from_str(parent_oid).expect("parse parent oid");
    let author = Signature::new(
        SignatureType::Author,
        "Crafted Tester".to_string(),
        "crafted@example.com".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Crafted Tester".to_string(),
        "crafted@example.com".to_string(),
    );
    let commit = Commit::new(author, committer, tree_id, vec![parent], message);
    let data = commit.to_data().expect("serialize crafted commit");
    let oid = write_loose_object_in_repo(repo_root, ObjectType::Commit, &data);
    oid.to_string()
}

/// Codex R3 #1: crafted commits carrying traversal paths (`../escape.txt`,
/// `../...` subtrees) or repository-metadata paths (`.libra/pwned`, `.git/pwned`)
/// must fail closed BEFORE mutating the index, worktree, HEAD, or sequencer.
#[test]
fn cherry_pick_rejects_unsafe_tree_paths_without_mutation() {
    use git_internal::internal::object::{
        ObjectTrait,
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    };

    let repo = fixture_cache::committed_repo();
    let p = repo.path();
    let head_oid = cp_rev_parse(p, "HEAD");

    let payload_oid = write_loose_object_in_repo(p, ObjectType::Blob, b"pwned\n");

    // Case 1: tree item with literal `../escape.txt`
    let escape_tree = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Blob,
        payload_oid,
        "../escape.txt".to_string(),
    )])
    .expect("build escape tree");
    let escape_tree_oid =
        write_loose_object_in_repo(p, ObjectType::Tree, &escape_tree.to_data().unwrap());
    let escape_commit =
        write_crafted_commit_in_repo(p, &head_oid, escape_tree_oid, "crafted traversal entry\n");

    // Case 2: nested `.libra/pwned` tree
    let inner_libra_tree = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Blob,
        payload_oid,
        "pwned".to_string(),
    )])
    .expect("build inner .libra tree");
    let inner_libra_oid =
        write_loose_object_in_repo(p, ObjectType::Tree, &inner_libra_tree.to_data().unwrap());
    let libra_tree = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Tree,
        inner_libra_oid,
        ".libra".to_string(),
    )])
    .expect("build .libra tree");
    let libra_tree_oid =
        write_loose_object_in_repo(p, ObjectType::Tree, &libra_tree.to_data().unwrap());
    let libra_commit =
        write_crafted_commit_in_repo(p, &head_oid, libra_tree_oid, "crafted .libra entry\n");

    // Case 3: nested `.git/pwned` tree
    let git_tree = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Tree,
        inner_libra_oid,
        ".git".to_string(),
    )])
    .expect("build .git tree");
    let git_tree_oid =
        write_loose_object_in_repo(p, ObjectType::Tree, &git_tree.to_data().unwrap());
    let git_commit =
        write_crafted_commit_in_repo(p, &head_oid, git_tree_oid, "crafted .git entry\n");

    let before = refusal_snapshot(p);

    for (label, commit_oid) in [
        ("../escape.txt", escape_commit.as_str()),
        (".libra/pwned", libra_commit.as_str()),
        (".git/pwned", git_commit.as_str()),
    ] {
        for mode_args in [
            vec!["cherry-pick", commit_oid],
            vec!["cherry-pick", "--no-commit", commit_oid],
            vec!["cherry-pick", "--ff", commit_oid],
        ] {
            let out = run_libra_command(&mode_args, p);
            assert_eq!(
                out.status.code(),
                Some(128),
                "{label} ({mode_args:?}) must fail with exit 128; stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let (_human, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(
                report.error_code, "LBR-REPO-002",
                "{label} ({mode_args:?}) expected RepoCorrupt, got {report:?}"
            );
            assert_eq!(
                refusal_snapshot(p),
                before,
                "{label} ({mode_args:?}) must leave index, worktree, HEAD, and state untouched"
            );
        }
    }

    assert!(
        !p.join(".libra/pwned").exists(),
        ".libra/pwned must never be created"
    );
    assert!(
        !p.join(".git/pwned").exists(),
        ".git/pwned must never be created"
    );
    if let Some(parent) = p.parent() {
        assert!(
            !parent.join("escape.txt").exists(),
            "../escape.txt must never escape worktree"
        );
    }
}

/// Codex R3 #2 (Unix): planting an ignored or untracked symlinked parent
/// directory `dir -> <outside_tempdir>` must cause cherry-pick (for both writes
/// and deletes of `dir/file`) to refuse BEFORE touching `<outside_tempdir>` or
/// mutating the index.
#[cfg(unix)]
#[test]
fn cherry_pick_refuses_symlinked_parent_dir_for_write_and_delete() {
    use std::os::unix::fs::symlink;

    // Sub-case A: picked commit writes `dir/file` while `dir` is an ignored symlink -> outside.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        let outside = tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("file");
        fs::write(&outside_file, "outside-original\n").expect("write outside file");

        fs::write(p.join(".gitignore"), "dir/\n").expect("write .gitignore");
        assert_cli_success(
            &run_libra_command(&["add", ".gitignore"], p),
            "add .gitignore",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ignore dir", "--no-verify"], p),
            "commit .gitignore",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::create_dir_all(p.join("dir")).expect("mkdir dir");
        fs::write(p.join("dir/file"), "pwned-via-cherry-pick\n").expect("write dir/file");
        assert_cli_success(
            &run_libra_command(&["add", "-f", "dir/file"], p),
            "add -f dir/file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "add dir/file", "--no-verify"], p),
            "commit dir/file",
        );
        let topic_write_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        assert!(!p.join("dir").exists());
        symlink(outside.path(), p.join("dir")).expect("plant ignored symlink dir -> outside");

        let index_before = fs::read(p.join(".libra/index")).expect("read index before");
        let head_before = cp_rev_parse(p, "HEAD");

        for args in [
            vec!["cherry-pick", topic_write_oid.as_str()],
            vec!["cherry-pick", "--no-commit", topic_write_oid.as_str()],
            vec!["cherry-pick", "--ff", topic_write_oid.as_str()],
        ] {
            let out = run_libra_command(&args, p);
            assert!(
                !out.status.success(),
                "write through symlinked parent ({args:?}) must fail"
            );
            assert_eq!(
                fs::read_to_string(&outside_file).expect("read outside file"),
                "outside-original\n",
                "outside file must NEVER be modified ({args:?})"
            );
            assert_eq!(
                fs::read(p.join(".libra/index")).expect("read index after"),
                index_before,
                "index must remain untouched ({args:?})"
            );
            assert_eq!(
                cp_rev_parse(p, "HEAD"),
                head_before,
                "HEAD must remain untouched ({args:?})"
            );
        }
    }

    // Sub-case B: picked commit deletes tracked `dir/file` while `dir` on disk was
    // replaced with a symlink -> outside containing `file`.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        let outside = tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("file");
        fs::write(&outside_file, "outside-do-not-delete\n").expect("write outside file");

        fs::create_dir_all(p.join("dir")).expect("mkdir dir");
        fs::write(p.join("dir/file"), "tracked-content\n").expect("write dir/file");
        assert_cli_success(&run_libra_command(&["add", "dir/file"], p), "add dir/file");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "track dir/file", "--no-verify"], p),
            "commit dir/file",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        assert_cli_success(&run_libra_command(&["rm", "dir/file"], p), "rm dir/file");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "delete dir/file", "--no-verify"], p),
            "commit delete",
        );
        let topic_del_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::remove_dir_all(p.join("dir")).expect("remove dir");
        symlink(outside.path(), p.join("dir")).expect("plant symlink dir -> outside");

        let index_before = fs::read(p.join(".libra/index")).expect("read index before");
        let head_before = cp_rev_parse(p, "HEAD");

        for args in [
            vec!["cherry-pick", topic_del_oid.as_str()],
            vec!["cherry-pick", "--no-commit", topic_del_oid.as_str()],
            vec!["cherry-pick", "--ff", topic_del_oid.as_str()],
        ] {
            let out = run_libra_command(&args, p);
            assert!(
                !out.status.success(),
                "delete through symlinked parent ({args:?}) must fail"
            );
            assert!(
                outside_file.exists(),
                "outside file must NEVER be unlinked ({args:?})"
            );
            assert_eq!(
                fs::read_to_string(&outside_file).expect("read outside file"),
                "outside-do-not-delete\n",
                "outside file must remain intact ({args:?})"
            );
            assert_eq!(
                fs::read(p.join(".libra/index")).expect("read index after"),
                index_before,
                "index must remain untouched ({args:?})"
            );
            assert_eq!(
                cp_rev_parse(p, "HEAD"),
                head_before,
                "HEAD must remain untouched ({args:?})"
            );
        }
    }
}

/// Codex R3 #4: cherry-pick preserves unstaged edits to unrelated tracked files
/// AND refuses cleanly (without mutating HEAD, index, or worktree) when an
/// unstaged edit overlaps a file modified or removed by the picked commit.
#[test]
fn cherry_pick_preserves_unrelated_unstaged_edits_and_refuses_dirty_overlap() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    fs::write(p.join("unrelated.txt"), "unrelated-base\n").expect("write unrelated");
    fs::write(p.join("touched.txt"), "touched-base\n").expect("write touched");
    fs::write(p.join("to_delete.txt"), "delete-base\n").expect("write to_delete");
    assert_cli_success(
        &run_libra_command(&["add", "unrelated.txt", "touched.txt", "to_delete.txt"], p),
        "add base files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base_oid = cp_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch -c topic",
    );
    fs::write(p.join("touched.txt"), "touched-theirs\n").expect("update touched");
    fs::write(p.join("added.txt"), "added-theirs\n").expect("write added");
    assert_cli_success(
        &run_libra_command(&["add", "touched.txt", "added.txt"], p),
        "add topic modify",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modify touched", "--no-verify"], p),
        "commit modify",
    );
    let modify_oid = cp_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["rm", "to_delete.txt"], p),
        "rm to_delete",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete file", "--no-verify"], p),
        "commit delete",
    );
    let delete_oid = cp_rev_parse(p, "HEAD");

    // 1. Unstaged edit to UNRELATED tracked file must survive cherry-pick intact.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("unrelated.txt"), "precious-unrelated-edit\n")
        .expect("edit unrelated unstaged");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &modify_oid], p),
        "cherry-pick with unrelated unstaged edit",
    );
    assert_eq!(
        fs::read_to_string(p.join("unrelated.txt")).expect("read unrelated"),
        "precious-unrelated-edit\n",
        "unstaged edit to unrelated tracked file must survive intact"
    );
    assert_eq!(
        fs::read_to_string(p.join("touched.txt")).expect("read touched"),
        "touched-theirs\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("added.txt")).expect("read added"),
        "added-theirs\n"
    );

    // 2. Unstaged edit to tracked file MODIFIED by picked commit must fail cleanly.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &base_oid], p),
        "reset to base",
    );
    fs::write(p.join("touched.txt"), "precious-local-work\n").expect("edit touched unstaged");
    let before_mod = refusal_snapshot(p);
    for args in [
        vec!["cherry-pick", modify_oid.as_str()],
        vec!["cherry-pick", "--no-commit", modify_oid.as_str()],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "dirty touched file ({args:?}) must exit 1; stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-001");
        assert!(
            human.contains(
                "Your local changes to the following files would be overwritten by merge"
            ) && human.contains("touched.txt"),
            "expected Git-style overwrite error naming touched.txt, got:\n{human}"
        );
        assert_eq!(
            fs::read_to_string(p.join("touched.txt")).expect("read touched"),
            "precious-local-work\n",
            "user's local edits must NOT be overwritten"
        );
        assert_eq!(
            refusal_snapshot(p),
            before_mod,
            "HEAD, index, worktree, and state must remain untouched ({args:?})"
        );
    }

    // 3. Unstaged edit to tracked file DELETED by picked commit must fail cleanly.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &base_oid], p),
        "reset to base for delete check",
    );
    fs::write(p.join("to_delete.txt"), "precious-unsaved-edit\n").expect("edit to_delete unstaged");
    let before_del = refusal_snapshot(p);
    let del_out = run_libra_command(&["cherry-pick", &delete_oid], p);
    assert_eq!(
        del_out.status.code(),
        Some(1),
        "dirty file deleted by pick must exit 1; stderr:\n{}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(p.join("to_delete.txt")).expect("read to_delete"),
        "precious-unsaved-edit\n"
    );
    assert_eq!(
        refusal_snapshot(p),
        before_del,
        "HEAD, index, worktree, and state must remain untouched on delete overlap"
    );
}

/// Codex R3 #6 & #9: rollback preserves pre-existing empty parent directories,
/// cleans up newly created parent directories even when leaf creation fails
/// before creating the leaf, spills large (> 64 KiB) snapshot files to disk
/// and cleans up the spill tempdir, and never snapshots/rewrites unchanged files.
#[test]
fn cherry_pick_rollback_preserves_preexisting_empty_dir_and_cleans_created_dirs() {
    // Sub-case A: pre-existing empty parent dir preserved, large (> 64 KiB) file
    // restored from spilled backup, spill dir cleaned up, and unchanged tracked
    // file keeps exact inode (never rewritten).
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        let large_base = vec![b'A'; 96 * 1024];
        fs::write(p.join("unchanged.txt"), "unchanged-base\n").expect("write unchanged");
        fs::write(p.join("large.bin"), &large_base).expect("write large.bin");
        assert_cli_success(
            &run_libra_command(&["add", "unchanged.txt", "large.bin"], p),
            "add base",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("large.bin"), vec![b'B'; 96 * 1024]).expect("update large.bin");
        fs::create_dir_all(p.join("pre_empty")).expect("mkdir pre_empty");
        fs::write(p.join("pre_empty/new_file.txt"), "added\n").expect("write new_file");
        fs::write(p.join("z_blocked.txt"), "blocked\n").expect("write z_blocked");
        assert_cli_success(
            &run_libra_command(
                &[
                    "add",
                    "large.bin",
                    "pre_empty/new_file.txt",
                    "z_blocked.txt",
                ],
                p,
            ),
            "add topic",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        // Plant pre-existing empty parent dir and directory obstacle at z_blocked.txt.
        fs::create_dir(p.join("pre_empty")).expect("create pre-existing empty dir");
        fs::create_dir(p.join("z_blocked.txt")).expect("create obstacle dir");

        #[cfg(unix)]
        let unchanged_ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(p.join("unchanged.txt"))
                .expect("stat unchanged before")
                .ino()
        };

        let pick = run_libra_command(&["cherry-pick", &topic_oid], p);
        assert!(
            !pick.status.success(),
            "cherry-pick must fail on directory obstacle"
        );
        assert!(
            p.join("pre_empty").is_dir(),
            "pre-existing empty parent directory must be preserved on rollback"
        );
        assert!(
            !p.join("pre_empty/new_file.txt").exists(),
            "newly created leaf inside pre_empty must be removed on rollback"
        );
        assert_eq!(
            fs::read(p.join("large.bin")).expect("read rolled-back large.bin"),
            large_base,
            "large (> 64 KiB) spilled snapshot file must roll back byte-for-byte"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let unchanged_ino_after = fs::symlink_metadata(p.join("unchanged.txt"))
                .expect("stat unchanged after")
                .ino();
            assert_eq!(
                unchanged_ino_after, unchanged_ino_before,
                "unchanged tracked file must never be rewritten"
            );
        }
        // Verify no snapshot spill tempdir leaked inside .libra/.
        let leaked_spills: Vec<_> = fs::read_dir(p.join(".libra"))
            .expect("read .libra")
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("cherry-pick-snapshot-")
            })
            .collect();
        assert!(
            leaked_spills.is_empty(),
            "snapshot spill tempdirs must be cleaned up on Drop: {leaked_spills:?}"
        );
    }

    // Sub-case B (Unix): newly created parent directory is cleaned up on
    // rollback even when creating the leaf file itself fails (ENAMETOOLONG).
    #[cfg(unix)]
    {
        use git_internal::internal::object::{
            ObjectTrait,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        };

        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        fs::write(p.join("clean.txt"), "clean-base\n").expect("write clean.txt");
        assert_cli_success(&run_libra_command(&["add", "clean.txt"], p), "add clean");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        let base_oid = cp_rev_parse(p, "HEAD");

        let clean_theirs_oid = write_loose_object_in_repo(p, ObjectType::Blob, b"clean-theirs\n");
        let leaf_blob_oid = write_loose_object_in_repo(p, ObjectType::Blob, b"leaf\n");
        let overlong_leaf = "x".repeat(300);
        let nested_tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            leaf_blob_oid,
            overlong_leaf,
        )])
        .expect("nested tree");
        let nested_tree_oid =
            write_loose_object_in_repo(p, ObjectType::Tree, &nested_tree.to_data().unwrap());
        let parent_tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Tree,
            nested_tree_oid,
            "nested".to_string(),
        )])
        .expect("parent tree");
        let parent_tree_oid =
            write_loose_object_in_repo(p, ObjectType::Tree, &parent_tree.to_data().unwrap());
        let root_tree = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Tree, parent_tree_oid, "brand_new".to_string()),
            TreeItem::new(
                TreeItemMode::Blob,
                clean_theirs_oid,
                "clean.txt".to_string(),
            ),
        ])
        .expect("root tree");
        let root_tree_oid =
            write_loose_object_in_repo(p, ObjectType::Tree, &root_tree.to_data().unwrap());
        let crafted_oid = write_crafted_commit_in_repo(
            p,
            &base_oid,
            root_tree_oid,
            "create brand_new/nested/<overlong>\n",
        );

        let pick = run_libra_command(&["cherry-pick", &crafted_oid], p);
        assert!(
            !pick.status.success(),
            "overlong leaf filename must fail worktree apply"
        );
        assert!(
            !p.join("brand_new").exists(),
            "newly created parent directories brand_new/nested must be cleaned up on rollback even though leaf was never created"
        );
        assert_eq!(
            fs::read_to_string(p.join("clean.txt")).expect("read clean.txt"),
            "clean-base\n",
            "clean.txt must be rolled back"
        );
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status after rollback");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "worktree and index must be clean after rollback, got:\n{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

/// Codex R3 #3 (Redb): simulating a crash strictly AFTER `git_store.update_ref_cas`
/// commits (`git.redb`) and BEFORE `sequencer::save(next)` / `sequencer::clear`
/// (`git_state.redb`) leaves `pending_advance` on disk; the next cherry-pick
/// invocation reconciles deterministically without re-picking the landed commit
/// or leaving a finished sequence stuck active.
#[cfg(feature = "storage-redb")]
#[test]
fn cherry_pick_redb_two_phase_reconciles_after_post_ref_crash() {
    // Sub-case A: multi-commit sequence crashes after commit 1 lands (before
    // `sequencer::save(next)`). `--continue` must advance to commit 2 without
    // re-picking commit 1.
    // Sub-case B: on commit 2 (the final commit), crash after `update_ref_cas`
    // (before `sequencer::clear`). A brand-new `cherry-pick c3` must reconcile
    // and clear the finished sequence cleanly, then apply c3!
    let (repo, ids) = feature_commits_repo(&["c1.txt", "c2.txt", "c3.txt"]);
    let p = repo.path();

    let crash1 = spawn_libra_command_with_env(
        &["cherry-pick", &ids[0], &ids[1]],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_REDB_POST_REF_ADVANCE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for Redb crash1");
    assert!(
        !crash1.status.success(),
        "failpoint must interrupt after update_ref_cas on commit 1"
    );
    assert!(
        String::from_utf8_lossy(&crash1.stderr)
            .contains("test-injected Redb interruption after update_ref_cas"),
        "expected Redb post-ref failpoint message, got:\n{}",
        String::from_utf8_lossy(&crash1.stderr)
    );
    // Commit 1 already landed in git.redb even though git_state.redb still holds
    // the pre-advance row with `pending_advance`.
    assert!(
        head_paths(p).contains("c1.txt"),
        "c1.txt must already be at HEAD after update_ref_cas"
    );
    let raw_seq_after_crash1 = repo_table_rows(p, "sequence_state").join("\n");
    assert!(
        raw_seq_after_crash1.contains("pending_advance"),
        "sequence_state must hold durable pending_advance before reconciliation: {raw_seq_after_crash1}"
    );

    // Resume with `--continue`, injecting the same Redb post-ref crash on commit 2
    // (the final commit, whose pending action is `Clear`).
    let crash2 = spawn_libra_command_with_env(
        &["cherry-pick", "--continue"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_REDB_POST_REF_ADVANCE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for Redb crash2");
    assert!(
        !crash2.status.success(),
        "failpoint must interrupt after update_ref_cas on final commit 2"
    );
    assert!(
        head_paths(p).contains("c2.txt"),
        "c2.txt must already be at HEAD after update_ref_cas"
    );
    let raw_seq_after_crash2 = repo_table_rows(p, "sequence_state").join("\n");
    assert!(
        raw_seq_after_crash2.contains("pending_advance")
            && raw_seq_after_crash2.contains("\"action\":\"clear\""),
        "sequence_state must hold durable pending_advance clear marker: {raw_seq_after_crash2}"
    );

    // Now start a brand-new `cherry-pick c3`. Reconciliation at entry must detect
    // HEAD == landed c2, clear the completed sequence, and pick c3 cleanly!
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &ids[2]], p),
        "new cherry-pick c3 must reconcile completed Redb sequence and succeed",
    );
    assert!(head_paths(p).contains("c3.txt"), "c3.txt must be landed");
    assert!(
        !status_text(p).contains("cherry-pick in progress"),
        "no cherry-pick sequence may remain active"
    );
    let subjects = log_subjects(p);
    for file in ["c1.txt", "c2.txt", "c3.txt"] {
        let subject = format!("adds {file}");
        assert_eq!(
            subjects.iter().filter(|s| **s == subject).count(),
            1,
            "{file} must be applied exactly once (no duplicate replay): {subjects:?}"
        );
    }

    // Sub-case C: simulated pre-`update_ref_cas` crash (`pending_advance` on
    // disk whose `landed_commit_oid` != HEAD). Reconciliation must strip
    // `pending_advance` and resume normally without skipping the unlanded commit!
    {
        use libra::storage::{
            git_state_store::SequenceStateRecord, runtime::open_git_state_store_read_write,
        };

        let (repo_pre, pre_ids) = feature_commits_repo(&["p1.txt", "p2.txt"]);
        let p_pre = repo_pre.path();
        let orig_head = cp_rev_parse(p_pre, "HEAD");

        let unlanded_oid = "f".repeat(40);
        let payload = serde_json::json!({
            "stopped_on_conflict": false,
            "pending_advance": {
                "landed_commit_oid": unlanded_oid,
                "next": {
                    "action": "save",
                    "head_name": "main",
                    "head_orig": orig_head,
                    "current_oid": pre_ids[1],
                    "todo": [],
                    "payload": "{\"stopped_on_conflict\":false}"
                }
            }
        })
        .to_string();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        runtime.block_on(async {
            let store = open_git_state_store_read_write(&p_pre.join(".libra"))
                .await
                .expect("open redb state store");
            store
                .put_sequence_state(&SequenceStateRecord {
                    worktree_id: String::new(),
                    kind: "cherry_pick".to_string(),
                    head_name: "main".to_string(),
                    head_orig: orig_head.clone(),
                    current_oid: pre_ids[0].clone(),
                    todo: pre_ids[1].clone(),
                    payload,
                    updated_at: "2026-12-06T00:00:00Z".to_string(),
                })
                .await
                .expect("seed pre-ref pending_advance row");
        });

        assert_cli_success(
            &run_libra_command(&["cherry-pick", "--continue"], p_pre),
            "pre-ref pending_advance must strip marker and apply both p1 and p2",
        );
        let paths = head_paths(p_pre);
        assert!(
            paths.contains("p1.txt") && paths.contains("p2.txt"),
            "both unlanded commits must be applied: {paths}"
        );
        assert!(
            repo_table_rows(p_pre, "sequence_state").is_empty(),
            "sequence_state must be cleared after completing"
        );
    }
}

/// Codex R4 #3: when a fast-forward (single or multi-commit sequence) or normal
/// commit ref update fails (CAS conflict / storage error before HEAD moves),
/// BOTH the index AND worktree roll back cleanly to the pre-pick state, and any
/// pre-written `ff_landing` / `pending_advance` sequence markers are restored.
#[test]
fn cherry_pick_rolls_back_index_and_worktree_when_ref_update_fails() {
    // Sub-case A: single-commit `--ff` fails at ref update -> worktree (modified,
    // deleted, newly added nested file + dir, pre-existing empty dir) and index
    // both roll back completely to HEAD.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        fs::write(p.join("tracked.txt"), "base-tracked\n").expect("write tracked");
        fs::write(p.join("to_delete.txt"), "base-delete\n").expect("write to_delete");
        fs::write(p.join("untouched.txt"), "untouched-base\n").expect("write untouched");
        assert_cli_success(
            &run_libra_command(&["add", "tracked.txt", "to_delete.txt", "untouched.txt"], p),
            "add base files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("tracked.txt"), "ff-tracked\n").expect("modify tracked");
        assert_cli_success(
            &run_libra_command(&["rm", "to_delete.txt"], p),
            "rm to_delete",
        );
        fs::create_dir_all(p.join("nested/sub")).expect("mkdir nested/sub");
        fs::write(p.join("nested/sub/added.txt"), "ff-added\n").expect("write added");
        assert_cli_success(
            &run_libra_command(&["add", "tracked.txt", "nested/sub/added.txt"], p),
            "add topic changes",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ff child", "--no-verify"], p),
            "commit ff child",
        );
        let child_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::create_dir(p.join("pre_empty")).expect("mkdir pre_empty");
        let head_before = cp_rev_parse(p, "HEAD");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &child_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
            ],
        )
        .wait_with_output()
        .expect("wait for failed --ff");
        assert!(
            !failed.status.success(),
            "injected ref-update failure must fail cherry-pick --ff"
        );
        assert!(
            String::from_utf8_lossy(&failed.stderr)
                .contains("test-injected cherry-pick failure before ref update"),
            "unexpected stderr:\n{}",
            String::from_utf8_lossy(&failed.stderr)
        );

        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            head_before,
            "HEAD must stay at pre-FF commit"
        );
        assert_eq!(
            fs::read_to_string(p.join("tracked.txt")).expect("read tracked"),
            "base-tracked\n",
            "modified file must roll back to pre-FF content"
        );
        assert_eq!(
            fs::read_to_string(p.join("to_delete.txt")).expect("read to_delete"),
            "base-delete\n",
            "deleted file must be restored on FF ref-update rollback"
        );
        assert!(
            !p.join("nested").exists(),
            "newly created nested file and parent dirs must be cleaned up on rollback"
        );
        assert!(
            p.join("pre_empty").is_dir(),
            "pre-existing empty dir must remain intact"
        );
        let ls_after =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();
        assert_eq!(
            ls_after, ls_before,
            "index must roll back completely to pre-FF entries"
        );
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status after FF rollback");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "worktree and index must be clean after FF rollback, got:\n{}",
            String::from_utf8_lossy(&status.stdout)
        );
        assert!(
            repo_table_rows(p, "sequence_state").is_empty(),
            "no sequence_state row may remain after single-commit FF failure"
        );
    }

    // Sub-case B: multi-commit `--ff` sequence (`c1`, `c2`) fails at `c1`'s ref
    // update -> index, worktree, and sequence claim all roll back cleanly;
    // then `c1` lands cleanly and `c2`'s ref update fails -> HEAD, index, and
    // worktree stay at `c1`, sequence pauses cleanly at `c2` without stale
    // `ff_landing` / `pending_advance`, and `--continue` finishes `c2`!
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("c1.txt"), "c1\n").expect("write c1");
        assert_cli_success(&run_libra_command(&["add", "c1.txt"], p), "add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "adds c1", "--no-verify"], p),
            "commit c1",
        );
        let c1 = cp_rev_parse(p, "HEAD");

        fs::write(p.join("c2.txt"), "c2\n").expect("write c2");
        assert_cli_success(&run_libra_command(&["add", "c2.txt"], p), "add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "adds c2", "--no-verify"], p),
            "commit c2",
        );
        let c2 = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let base_head = cp_rev_parse(p, "HEAD");

        let fail_first = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &c1, &c2],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
            ],
        )
        .wait_with_output()
        .expect("wait for multi-ff fail on c1");
        assert!(!fail_first.status.success());
        assert_eq!(cp_rev_parse(p, "HEAD"), base_head);
        assert!(
            !p.join("c1.txt").exists(),
            "c1.txt must be rolled back when first FF ref update fails"
        );
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status after multi-ff c1 rollback");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "index and worktree must be clean after multi-ff c1 rollback"
        );
        assert!(
            repo_table_rows(p, "sequence_state").is_empty(),
            "sequence claim must be released when nothing landed"
        );

        // Now let c1 land via normal `--ff` first, then run a 2-commit sequence
        // where c1 is already at HEAD and only c2 is picked — or start a 2-commit
        // sequence interrupted after c1 lands, then inject ref-update failure on
        // `--continue` for c2.
        let interrupt_after_c1 = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &c1, &c2],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_HEAD", "1"),
            ],
        )
        .wait_with_output()
        .expect("wait for interrupt after c1");
        assert!(!interrupt_after_c1.status.success());
        assert_eq!(cp_rev_parse(p, "HEAD"), c1, "c1 must have landed");

        // Now fail `--continue` BEFORE c2's ref update!
        let fail_c2 = spawn_libra_command_with_env(
            &["cherry-pick", "--continue"],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
            ],
        )
        .wait_with_output()
        .expect("wait for fail on c2 ref update");
        assert!(!fail_c2.status.success());
        assert_eq!(cp_rev_parse(p, "HEAD"), c1, "HEAD must stay at c1");
        assert!(
            !p.join("c2.txt").exists(),
            "c2.txt must be rolled back when c2 FF ref update fails"
        );
        let status2 = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status2, "status after c2 FF rollback");
        assert!(
            String::from_utf8_lossy(&status2.stdout).trim().is_empty(),
            "index and worktree must match c1 cleanly, got:\n{}",
            String::from_utf8_lossy(&status2.stdout)
        );
        let seq_rows = repo_table_rows(p, "sequence_state").join("\n");
        let c2_ff_marker = format!("\"ff_landing\":\"{c2}\"");
        assert!(
            !seq_rows.is_empty()
                && !seq_rows.contains(&c2_ff_marker)
                && !seq_rows.contains("pending_advance"),
            "sequence row must stay paused before c2 without c2's ff_landing or pending_advance: {seq_rows}"
        );

        // Retrying `--continue` without failpoint finishes c2 cleanly!
        assert_cli_success(
            &run_libra_command(&["cherry-pick", "--continue"], p),
            "retry --continue after c2 rollback must succeed",
        );
        assert_eq!(cp_rev_parse(p, "HEAD"), c2);
        assert!(p.join("c2.txt").is_file());
        assert!(repo_table_rows(p, "sequence_state").is_empty());
    }

    // Sub-case C: non-FF normal commit fails before ref update -> BOTH index
    // and worktree roll back cleanly.
    {
        let (repo, ids) = feature_commits_repo(&["normal.txt"]);
        let p = repo.path();
        let head_before = cp_rev_parse(p, "HEAD");

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", &ids[0]],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
            ],
        )
        .wait_with_output()
        .expect("wait for non-FF ref failure");
        assert!(!failed.status.success());
        assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
        assert!(
            !p.join("normal.txt").exists(),
            "normal.txt must be rolled back on non-FF ref-update failure"
        );
        let status = run_libra_command(&["status", "--porcelain"], p);
        assert_cli_success(&status, "status after non-FF rollback");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "index and worktree must be clean after non-FF rollback, got:\n{}",
            String::from_utf8_lossy(&status.stdout)
        );
    }
}

/// Codex R4 #4: `cherry-pick --continue` validates every path in the resolved
/// index before building a tree or creating a commit, refusing traversal paths
/// (`../evil.txt`) and repository metadata paths (`.libra/evil`) fail-closed.
#[test]
fn cherry_pick_continue_rejects_unsafe_index_paths() {
    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::index::{Index, IndexEntry},
    };

    for bad_path in ["../evil.txt", ".libra/evil"] {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        fs::write(p.join("conflict.txt"), "base\n").expect("write base conflict.txt");
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], p),
            "add base conflict.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("conflict.txt"), "theirs\n").expect("write theirs");
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], p),
            "add theirs",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic change", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::write(p.join("conflict.txt"), "ours\n").expect("write ours");
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add ours");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main change", "--no-verify"], p),
            "commit main",
        );

        // Start a cherry-pick that pauses on conflict.
        let conflict = run_libra_command(&["cherry-pick", &topic_oid], p);
        assert!(
            !conflict.status.success(),
            "cherry-pick must pause on conflict"
        );

        // Resolve conflict.txt cleanly, then inject an unsafe stage-0 entry directly
        // into `.libra/index` to simulate a tampered index before `--continue`.
        fs::write(p.join("conflict.txt"), "resolved\n").expect("write resolved");
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], p),
            "stage resolved conflict.txt",
        );

        let index_path = p.join(".libra/index");
        let mut idx = Index::load(&index_path).expect("load resolved index");
        let blob_hash = idx.get_hash("conflict.txt", 0).unwrap_or_else(|| {
            ObjectHash::zero_str(HashKind::Sha1)
                .parse()
                .expect("zero hash")
        });
        idx.add(IndexEntry::new_from_blob(
            bad_path.to_string(),
            blob_hash,
            9,
        ));
        idx.save(&index_path).expect("save tampered index");

        let head_before = cp_rev_parse(p, "HEAD");
        let seq_before = repo_table_rows(p, "sequence_state");

        let cont = run_libra_command(&["cherry-pick", "--continue"], p);
        assert!(
            !cont.status.success(),
            "--continue must reject unsafe index path '{bad_path}'"
        );
        let (human, report) = parse_cli_error_stderr(&cont.stderr);
        assert_eq!(
            report.error_code, "LBR-REPO-002",
            "expected RepoCorrupt stable code for '{bad_path}', stderr:\n{human}"
        );
        assert!(
            human.contains("refusing unsafe worktree path"),
            "expected unsafe path message for '{bad_path}', got:\n{human}"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            head_before,
            "HEAD must NOT advance when --continue rejects '{bad_path}'"
        );
        assert_eq!(
            repo_table_rows(p, "sequence_state"),
            seq_before,
            "sequence_state must remain intact when --continue rejects '{bad_path}'"
        );
        assert!(
            !p.join(".libra/evil").exists(),
            ".libra/evil must never be created"
        );
    }
}

/// Codex R4 #5: replacing `.libra/index` with a symlink pointing to an external
/// valid index causes `cherry-pick` (normal, `--ff`, `--no-commit`, and
/// `--continue`) to fail closed with a symlink-index error without following it.
#[cfg(unix)]
#[test]
fn cherry_pick_rejects_symlink_index() {
    use std::os::unix::fs::symlink;

    // Sub-case A: new `cherry-pick`, `--ff`, and `--no-commit` refuse symlink `.libra/index`.
    {
        let (repo, ids) = feature_commits_repo(&["feat.txt"]);
        let p = repo.path();
        let outside = tempdir().expect("outside tempdir");
        let external_index = outside.path().join("external.index");

        let index_path = p.join(".libra/index");
        let index_bytes = fs::read(&index_path).expect("read original index");
        fs::write(&external_index, &index_bytes).expect("write external index");
        fs::remove_file(&index_path).expect("remove real index");
        symlink(&external_index, &index_path).expect("symlink .libra/index -> external");

        let head_before = cp_rev_parse(p, "HEAD");

        for args in [
            vec!["cherry-pick", ids[0].as_str()],
            vec!["cherry-pick", "--ff", ids[0].as_str()],
            vec!["cherry-pick", "--no-commit", ids[0].as_str()],
        ] {
            let out = run_libra_command(&args, p);
            assert!(
                !out.status.success(),
                "{args:?} must fail closed when .libra/index is a symlink"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("symbolic-link"),
                "expected symbolic-link index error for {args:?}, got:\n{stderr}"
            );
            assert_eq!(
                cp_rev_parse(p, "HEAD"),
                head_before,
                "HEAD must not advance ({args:?})"
            );
            assert!(
                !p.join("feat.txt").exists(),
                "worktree must not be mutated ({args:?})"
            );
            assert_eq!(
                fs::read(&external_index).expect("read external index"),
                index_bytes,
                "external index target must remain untouched ({args:?})"
            );
        }
    }

    // Sub-case B: paused `cherry-pick --continue` refuses symlink `.libra/index`.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        let outside = tempdir().expect("outside tempdir");
        let external_index = outside.path().join("resolved.index");

        fs::write(p.join("conflict.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("conflict.txt"), "theirs\n").expect("write theirs");
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], p),
            "add theirs",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic", "--no-verify"], p),
            "commit topic",
        );
        let topic_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::write(p.join("conflict.txt"), "ours\n").expect("write ours");
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add ours");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
            "commit main",
        );

        let conflict = run_libra_command(&["cherry-pick", &topic_oid], p);
        assert!(!conflict.status.success());

        fs::write(p.join("conflict.txt"), "resolved\n").expect("write resolved");
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], p),
            "stage resolved",
        );

        let index_path = p.join(".libra/index");
        let resolved_bytes = fs::read(&index_path).expect("read resolved index");
        fs::write(&external_index, &resolved_bytes).expect("write external resolved index");
        fs::remove_file(&index_path).expect("remove real index");
        symlink(&external_index, &index_path).expect("symlink .libra/index -> external");

        let head_before = cp_rev_parse(p, "HEAD");
        let cont = run_libra_command(&["cherry-pick", "--continue"], p);
        assert!(
            !cont.status.success(),
            "--continue must fail closed when .libra/index is a symlink"
        );
        let stderr = String::from_utf8_lossy(&cont.stderr);
        assert!(
            stderr.contains("symbolic-link"),
            "expected symbolic-link index error on --continue, got:\n{stderr}"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            head_before,
            "HEAD must not advance on symlink-index --continue"
        );
    }
}

/// Codex R5 #1: on both SQLite and Redb, if another writer concurrently
/// advances the target branch (or switches HEAD to another branch) after
/// worktree/index apply and before ref update commits, cherry-pick (both
/// normal and `--ff`) rejects the stale update with a concurrent-modification
/// error, preserves the concurrent ref tip, and rolls back its worktree/index.
#[test]
fn cherry_pick_rejects_concurrent_ref_update_and_rolls_back() {
    // Sub-case A: normal cherry-pick rejects concurrent branch advance on SQLite & Redb.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        fs::write(p.join("base.txt"), "base\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        // Create a concurrent target commit on a side branch that we'll advance `main` to mid-pick.
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "concurrent"], p),
            "switch -c concurrent",
        );
        fs::write(p.join("concurrent.txt"), "concurrent\n").expect("write concurrent");
        assert_cli_success(
            &run_libra_command(&["add", "concurrent.txt"], p),
            "add concurrent",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "concurrent tip", "--no-verify"], p),
            "commit concurrent",
        );
        let concurrent_oid = cp_rev_parse(p, "HEAD");

        // Create a feature commit to cherry-pick onto `main`.
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("picked.txt"), "picked\n").expect("write picked");
        assert_cli_success(&run_libra_command(&["add", "picked.txt"], p), "add picked");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic pick", "--no-verify"], p),
            "commit topic",
        );
        let pick_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", &pick_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_ADVANCE_REF", &concurrent_oid),
            ],
        )
        .wait_with_output()
        .expect("wait for raced cherry-pick");
        assert!(
            !failed.status.success(),
            "cherry-pick must reject stale ref update when branch advanced concurrently"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("concurrent modification"),
            "expected concurrent-modification diagnostic, got:\n{stderr}"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            concurrent_oid,
            "concurrent ref tip must be preserved intact (not overwritten by stale pick)"
        );
        assert!(
            !p.join("picked.txt").exists(),
            "picked.txt must be rolled back from worktree after concurrent ref rejection"
        );
        let ls_after =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();
        assert_eq!(
            ls_after, ls_before,
            "index must roll back cleanly to pre-cherry-pick entries"
        );
        assert!(
            repo_table_rows(p, "sequence_state").is_empty(),
            "no sequence_state row may remain after rejected cherry-pick"
        );
    }

    // Sub-case B: `--ff` cherry-pick rejects concurrent branch advance and rolls back.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "concurrent"], p),
            "switch -c concurrent",
        );
        fs::write(p.join("concurrent.txt"), "concurrent\n").expect("write concurrent");
        assert_cli_success(
            &run_libra_command(&["add", "concurrent.txt"], p),
            "add concurrent",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "concurrent tip", "--no-verify"], p),
            "commit concurrent",
        );
        let concurrent_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "ff_topic"], p),
            "switch -c ff_topic",
        );
        fs::write(p.join("ff_file.txt"), "ff\n").expect("write ff_file");
        assert_cli_success(
            &run_libra_command(&["add", "ff_file.txt"], p),
            "add ff_file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ff child", "--no-verify"], p),
            "commit ff child",
        );
        let ff_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &ff_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_ADVANCE_REF", &concurrent_oid),
            ],
        )
        .wait_with_output()
        .expect("wait for raced --ff cherry-pick");
        assert!(
            !failed.status.success(),
            "--ff cherry-pick must reject stale ref update on concurrent branch advance"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("concurrent modification"),
            "expected concurrent-modification diagnostic on --ff, got:\n{stderr}"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            concurrent_oid,
            "concurrent ref tip must be preserved on --ff rejection"
        );
        assert!(
            !p.join("ff_file.txt").exists(),
            "ff_file.txt must be rolled back from worktree"
        );
        let ls_after =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();
        assert_eq!(
            ls_after, ls_before,
            "index must roll back cleanly after rejected --ff"
        );
    }

    // Sub-case C: concurrent HEAD branch switch (even when target branch points
    // at the same commit OID) is rejected and rolled back without moving either branch.
    {
        let (repo, ids) = feature_commits_repo(&["switched.txt"]);
        let p = repo.path();
        let main_before = cp_rev_parse(p, "HEAD");
        assert_cli_success(
            &run_libra_command(&["branch", "other"], p),
            "create branch other at same commit",
        );

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", &ids[0]],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_SWITCH_HEAD", "other"),
            ],
        )
        .wait_with_output()
        .expect("wait for branch-switched cherry-pick");
        assert!(
            !failed.status.success(),
            "cherry-pick must reject update when HEAD switched branches concurrently"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("concurrent modification"),
            "expected concurrent-modification diagnostic on branch switch, got:\n{stderr}"
        );
        assert_eq!(cp_rev_parse(p, "main"), main_before);
        assert_eq!(cp_rev_parse(p, "other"), main_before);
        assert!(
            !p.join("switched.txt").exists(),
            "switched.txt must be rolled back after concurrent HEAD switch"
        );
    }

    // Sub-case D: `--ff` cherry-pick rejects concurrent HEAD branch switch
    // (even when the original branch tip is unchanged) and rolls back without
    // mutating the old branch or the new branch.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        let main_before = cp_rev_parse(p, "HEAD");
        assert_cli_success(
            &run_libra_command(&["branch", "other"], p),
            "create branch other at same commit",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "ff_switch_topic"], p),
            "switch -c ff_switch_topic",
        );
        fs::write(p.join("ff_switched.txt"), "ff-switched\n").expect("write ff_switched");
        assert_cli_success(
            &run_libra_command(&["add", "ff_switched.txt"], p),
            "add ff_switched",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ff switched commit", "--no-verify"], p),
            "commit ff switched",
        );
        let ff_oid = cp_rev_parse(p, "HEAD");
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &ff_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_SWITCH_HEAD", "other"),
            ],
        )
        .wait_with_output()
        .expect("wait for branch-switched --ff cherry-pick");
        assert!(
            !failed.status.success(),
            "--ff cherry-pick must reject update when HEAD switched branches concurrently"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("concurrent modification"),
            "expected concurrent-modification diagnostic on --ff branch switch, got:\n{stderr}"
        );
        assert_eq!(
            cp_rev_parse(p, "main"),
            main_before,
            "old branch `main` must NOT be mutated after HEAD switched to `other`"
        );
        assert_eq!(cp_rev_parse(p, "other"), main_before);
        assert!(
            !p.join("ff_switched.txt").exists(),
            "ff_switched.txt must be rolled back after concurrent HEAD switch"
        );
        let ls_after =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();
        assert_eq!(
            ls_after, ls_before,
            "index must roll back cleanly after --ff HEAD switch rejection"
        );
    }
}

/// Codex R5 #2: when `index_tx::publish` atomically replaces `.libra/index` and
/// then fails on a post-replace sidecar (e.g. `.libra/index.index-tx-epoch` is
/// an obstacle directory), cherry-pick detects the replacement and immediately
/// rolls `.libra/index` back to `current_index` before returning the error.
#[cfg(unix)]
#[test]
fn cherry_pick_rolls_back_index_on_post_replace_publish_error() {
    let (repo, ids) = feature_commits_repo(&["epoch_fail.txt"]);
    let p = repo.path();
    let head_before = cp_rev_parse(p, "HEAD");
    let ls_before =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();

    // Make `.libra/index.index-tx-epoch` a directory obstacle so `index_tx`
    // replaces `.libra/index` with the candidate index and THEN fails writing
    // the epoch metadata file.
    let epoch_obstacle = p.join(".libra/index.index-tx-epoch");
    if epoch_obstacle.exists() {
        fs::remove_file(&epoch_obstacle).expect("remove existing epoch file");
    }
    fs::create_dir(&epoch_obstacle).expect("create epoch obstacle directory");

    let failed = run_libra_command(&["cherry-pick", &ids[0]], p);
    assert!(
        !failed.status.success(),
        "cherry-pick must fail when .libra/index.index-tx-epoch is an obstacle directory"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("failed to save index"),
        "expected index publish error, got:\n{stderr}"
    );

    assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
    assert!(
        !p.join("epoch_fail.txt").exists(),
        "worktree must not be modified when index publish fails"
    );
    let ls_after =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    assert_eq!(
        ls_after, ls_before,
        ".libra/index must roll back cleanly to current_index after post-replace publish error"
    );
    let status = run_libra_command(&["status", "--porcelain"], p);
    assert_cli_success(&status, "status after post-replace index rollback");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "index and worktree must be clean after post-replace index rollback, got:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Codex R5 #3: when a user or concurrent process edits affected worktree files
/// (both an originally-missing file in a newly-created directory and an
/// originally-existing modified file) between worktree apply and ref failure,
/// rollback preserves those concurrent edits intact while still rolling back
/// untouched cherry-pick writes.
#[test]
fn cherry_pick_rollback_preserves_concurrent_worktree_edits() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    fs::write(p.join("existing.txt"), "base-existing\n").expect("write existing");
    fs::write(p.join("to_delete.txt"), "base-delete\n").expect("write to_delete");
    assert_cli_success(
        &run_libra_command(&["add", "existing.txt", "to_delete.txt"], p),
        "add base files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch -c topic",
    );
    fs::write(p.join("existing.txt"), "topic-existing\n").expect("modify existing");
    assert_cli_success(
        &run_libra_command(&["rm", "to_delete.txt"], p),
        "rm to_delete",
    );
    fs::create_dir_all(p.join("added_dir")).expect("mkdir added_dir");
    fs::write(p.join("added_dir/added.txt"), "topic-added\n").expect("write added");
    fs::create_dir_all(p.join("untouched_dir")).expect("mkdir untouched_dir");
    fs::write(p.join("untouched_dir/clean.txt"), "topic-clean\n").expect("write clean");
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "existing.txt",
                "added_dir/added.txt",
                "untouched_dir/clean.txt",
            ],
            p,
        ),
        "add topic changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic pick", "--no-verify"], p),
        "commit topic",
    );
    let pick_oid = cp_rev_parse(p, "HEAD");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let head_before = cp_rev_parse(p, "HEAD");

    let failed = spawn_libra_command_with_env(
        &["cherry-pick", &pick_oid],
        p,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_EDIT",
                "existing.txt=user-edit-existing\n;added_dir/added.txt=user-edit-added\n",
            ),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for cherry-pick with concurrent worktree edits");
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("preserved concurrent modification"),
        "expected preserved concurrent modification warning in stderr, got:\n{stderr}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), head_before);

    // Concurrent edits to both originally-existing and originally-missing files MUST survive.
    assert_eq!(
        fs::read_to_string(p.join("existing.txt")).expect("read existing"),
        "user-edit-existing\n",
        "concurrent edit to originally-existing file must be preserved"
    );
    assert_eq!(
        fs::read_to_string(p.join("added_dir/added.txt")).expect("read added"),
        "user-edit-added\n",
        "concurrent edit to originally-missing file must be preserved"
    );
    assert!(
        p.join("added_dir").is_dir(),
        "parent dir of preserved concurrent edit must not be removed"
    );

    // Untouched cherry-pick writes MUST still roll back cleanly.
    assert!(
        !p.join("untouched_dir").exists(),
        "untouched added file and its newly-created dir must still be rolled back"
    );
    assert_eq!(
        fs::read_to_string(p.join("to_delete.txt")).expect("read restored to_delete"),
        "base-delete\n",
        "untouched removed file must still be restored"
    );
}

/// Codex R5 #4: when a concurrent writer updates `.libra/index` (e.g. a
/// concurrent `libra add`) between cherry-pick's index publish and ref-update
/// failure, rollback detects the changed index SHA-256 and preserves the
/// concurrent index update intact instead of clobbering it.
#[test]
fn cherry_pick_rollback_preserves_concurrent_index_update() {
    let (repo, ids) = feature_commits_repo(&["picked.txt"]);
    let p = repo.path();
    let head_before = cp_rev_parse(p, "HEAD");

    let failed = spawn_libra_command_with_env(
        &["cherry-pick", &ids[0]],
        p,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_CHERRY_PICK_RACE_INDEX_STAGE",
                "concurrent_staged.txt=from-concurrent-add\n",
            ),
            ("LIBRA_TEST_CHERRY_PICK_FAIL_BEFORE_REF_UPDATE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for cherry-pick with concurrent index update");
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("preserved concurrent index modification"),
        "expected preserved concurrent index diagnostic in stderr, got:\n{stderr}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), head_before);

    // Untouched worktree write MUST still roll back.
    assert!(
        !p.join("picked.txt").exists(),
        "untouched picked.txt must still roll back from worktree"
    );
    // Concurrent index staging MUST survive intact.
    let ls_after =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    assert!(
        ls_after.contains("concurrent_staged.txt"),
        "concurrently staged index entry must be preserved on rollback, got:\n{ls_after}"
    );
}

/// Codex R6 #2: when a concurrent writer updates `.libra/index` after
/// cherry-pick loads the baseline index and before it acquires `IndexTxLock` to
/// publish, cherry-pick detects the baseline SHA-256 mismatch and refuses to
/// overwrite the newer staged state, leaving both the newer index and worktree
/// untouched.
#[test]
fn cherry_pick_refuses_to_overwrite_concurrent_index_before_publish() {
    let (repo, ids) = feature_commits_repo(&["picked.txt"]);
    let p = repo.path();
    let head_before = cp_rev_parse(p, "HEAD");

    let failed = spawn_libra_command_with_env(
        &["cherry-pick", &ids[0]],
        p,
        &[
            ("LIBRA_TEST", "1"),
            (
                "LIBRA_TEST_CHERRY_PICK_RACE_INDEX_BEFORE_PUBLISH",
                "newer_staged.txt=from-concurrent-add\n",
            ),
        ],
    )
    .wait_with_output()
    .expect("wait for cherry-pick racing with pre-publish index update");
    assert!(
        !failed.status.success(),
        "cherry-pick must refuse to overwrite newer index staged before IndexTxLock"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("index changed concurrently before cherry-pick could publish"),
        "expected concurrent-index diagnostic in stderr, got:\n{stderr}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
    assert!(
        !p.join("picked.txt").exists(),
        "picked.txt must not be written to worktree when index publish is refused"
    );
    let ls_after =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();
    assert!(
        ls_after.contains("newer_staged.txt"),
        "concurrently staged entry must remain intact in index, got:\n{ls_after}"
    );
    assert!(
        !ls_after.contains("picked.txt"),
        "picked.txt must not appear in index after concurrent-index refusal, got:\n{ls_after}"
    );
}

/// Codex R7 #1: cherry-pick acquires Git's `.libra/index.lock` alongside
/// `IndexTxLock`; a pre-existing `.libra/index.lock` (from a concurrent `git`
/// process) fails publication closed without mutating `.libra/index` or
/// deleting the external lock file, and a clean run unlinks `.libra/index.lock`.
#[test]
fn cherry_pick_respects_git_index_lock() {
    let (repo, ids) = feature_commits_repo(&["picked_locked.txt"]);
    let p = repo.path();
    let head_before = cp_rev_parse(p, "HEAD");
    let ls_before =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout).to_string();

    let git_lock = p.join(".libra/index.lock");
    fs::write(&git_lock, b"external-git-lock").expect("create external index.lock");

    let blocked = run_libra_command(&["cherry-pick", &ids[0]], p);
    assert!(
        !blocked.status.success(),
        "cherry-pick must fail closed when .libra/index.lock already exists"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("Unable to create") && stderr.contains("File exists"),
        "expected Git-style index.lock error, got:\n{stderr}"
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
    assert!(!p.join("picked_locked.txt").exists());
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
        ls_before,
        "index must remain unchanged while .libra/index.lock is held"
    );
    assert_eq!(
        fs::read(&git_lock).expect("external index.lock must remain intact"),
        b"external-git-lock"
    );

    fs::remove_file(&git_lock).expect("release external index.lock");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", &ids[0]], p),
        "cherry-pick must succeed once index.lock is removed",
    );
    assert!(p.join("picked_locked.txt").is_file());
    assert!(
        !git_lock.exists(),
        ".libra/index.lock must be unlinked cleanly after cherry-pick"
    );
}

/// Codex R7 #2: kernel-atomic conditional worktree apply refuses to overwrite
/// concurrently created files (`Missing` -> `EEXIST`) and swaps back / restores
/// concurrently modified tracked files (both writes and removals) with zero
/// data loss while rolling back earlier writes and `.libra/index`.
#[cfg(unix)]
#[test]
fn cherry_pick_conditional_apply_preserves_concurrent_worktree_creation_and_edits() {
    // Sub-case A: file created concurrently at a path captured as `Missing` after snapshot.
    {
        let (repo, ids) = feature_commits_repo(&["added_after_preflight.txt"]);
        let p = repo.path();
        let head_before = cp_rev_parse(p, "HEAD");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", &ids[0]],
            p,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_BEFORE_APPLY",
                    "added_after_preflight.txt=user-untracked-after-snapshot\n",
                ),
            ],
        )
        .wait_with_output()
        .expect("wait for concurrent-create cherry-pick");
        assert!(
            !failed.status.success(),
            "cherry-pick must abort on EEXIST when path was concurrently created"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("refusing to overwrite concurrently created path"),
            "expected concurrent-creation diagnostic, got:\n{stderr}"
        );
        assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
        assert_eq!(
            fs::read_to_string(p.join("added_after_preflight.txt")).expect("read preserved file"),
            "user-untracked-after-snapshot\n",
            "concurrently created file must survive intact"
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
            ls_before,
            "index must roll back cleanly after EEXIST abort"
        );
    }

    // Sub-case B: tracked file modified concurrently after snapshot (both write and remove!).
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();

        fs::write(p.join("modified.txt"), "base-mod\n").expect("write modified.txt");
        fs::write(p.join("removed.txt"), "base-rem\n").expect("write removed.txt");
        assert_cli_success(
            &run_libra_command(&["add", "modified.txt", "removed.txt"], p),
            "add base files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch -c topic",
        );
        fs::write(p.join("modified.txt"), "topic-mod\n").expect("modify file");
        assert_cli_success(
            &run_libra_command(&["rm", "removed.txt"], p),
            "rm removed.txt",
        );
        fs::write(p.join("clean_added.txt"), "topic-clean\n").expect("write clean_added");
        assert_cli_success(
            &run_libra_command(&["add", "modified.txt", "clean_added.txt"], p),
            "add topic changes",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic changes", "--no-verify"], p),
            "commit topic",
        );
        let pick_oid = cp_rev_parse(p, "HEAD");

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let head_before = cp_rev_parse(p, "HEAD");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        // B1: concurrent edit on tracked file being overwritten -> swapped back intact!
        let failed_write = spawn_libra_command_with_env(
            &["cherry-pick", &pick_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_BEFORE_APPLY",
                    "modified.txt=user-edit-before-write\n",
                ),
            ],
        )
        .wait_with_output()
        .expect("wait for concurrent-write cherry-pick");
        assert!(!failed_write.status.success());
        let stderr_write = String::from_utf8_lossy(&failed_write.stderr);
        assert!(
            stderr_write
                .contains("refusing to overwrite concurrently modified path 'modified.txt'"),
            "expected concurrent-write diagnostic, got:\n{stderr_write}"
        );
        assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
        assert_eq!(
            fs::read_to_string(p.join("modified.txt")).expect("read swapped-back modified"),
            "user-edit-before-write\n",
            "concurrent tracked edit must be swapped back intact"
        );
        assert_eq!(
            fs::read_to_string(p.join("removed.txt")).expect("read restored removed"),
            "base-rem\n",
            "earlier removed file must be restored by rollback"
        );
        assert!(
            !p.join("clean_added.txt").exists(),
            "earlier added file must be rolled back"
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
            ls_before,
            "index must roll back cleanly"
        );

        // Restore modified.txt to clean state before testing B2 (concurrent edit before remove).
        fs::write(p.join("modified.txt"), "base-mod\n").expect("restore base-mod");

        // B2: concurrent edit on tracked file being removed -> quarantine restores it intact!
        let failed_remove = spawn_libra_command_with_env(
            &["cherry-pick", &pick_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_TEST_CHERRY_PICK_RACE_WORKTREE_BEFORE_APPLY",
                    "removed.txt=user-keep-before-delete\n",
                ),
            ],
        )
        .wait_with_output()
        .expect("wait for concurrent-remove cherry-pick");
        assert!(!failed_remove.status.success());
        let stderr_remove = String::from_utf8_lossy(&failed_remove.stderr);
        assert!(
            stderr_remove.contains("refusing to remove concurrently modified path 'removed.txt'"),
            "expected concurrent-remove diagnostic, got:\n{stderr_remove}"
        );
        assert_eq!(cp_rev_parse(p, "HEAD"), head_before);
        assert_eq!(
            fs::read_to_string(p.join("removed.txt")).expect("read preserved removed"),
            "user-keep-before-delete\n",
            "concurrent edit on removed tracked file must survive with zero data loss"
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
            ls_before,
            "index must roll back cleanly after concurrent remove conflict"
        );
    }
}

/// Codex R7 #3 (Test A): a checkout-away-and-back ABA transition (`checkout
/// other && checkout main`, returning `HEAD -> main` to the exact same parent
/// OID while advancing `HEAD` reflog) is detected and rejected on BOTH SQLite
/// and pure-Redb (normal commit AND `--ff`), preserving the post-checkout state.
#[test]
fn cherry_pick_rejects_checkout_away_and_back_aba() {
    // Sub-case A: normal single-commit cherry-pick (no sequencer row!).
    {
        let (repo, ids) = feature_commits_repo(&["aba_normal.txt"]);
        let p = repo.path();
        let main_before = cp_rev_parse(p, "HEAD");
        assert_cli_success(
            &run_libra_command(&["branch", "other"], p),
            "create branch other at same commit",
        );
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", &ids[0]],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_HEAD_ABA", "other"),
            ],
        )
        .wait_with_output()
        .expect("wait for ABA normal cherry-pick");
        assert!(
            !failed.status.success(),
            "cherry-pick must reject stale ref update after checkout-away-and-back ABA"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("HEAD transition (ABA)"),
            "expected HEAD ABA diagnostic, got:\n{stderr}"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            main_before,
            "HEAD must stay at parent commit after ABA rejection"
        );
        assert_eq!(cp_rev_parse(p, "main"), main_before);
        assert!(
            !p.join("aba_normal.txt").exists(),
            "aba_normal.txt must be rolled back after ABA rejection"
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
            ls_before,
            "index must roll back cleanly after ABA rejection"
        );
        let reflog_out = run_libra_command(&["reflog", "show", "HEAD"], p);
        assert_cli_success(&reflog_out, "reflog show HEAD after ABA");
        let reflog_text = String::from_utf8_lossy(&reflog_out.stdout);
        assert!(
            reflog_text.contains("moving from other to main"),
            "away-and-back checkout reflog entries must be preserved, got:\n{reflog_text}"
        );
    }

    // Sub-case B: `--ff` single-commit cherry-pick.
    {
        let repo = fixture_cache::committed_repo();
        let p = repo.path();
        let main_before = cp_rev_parse(p, "HEAD");
        assert_cli_success(
            &run_libra_command(&["branch", "other"], p),
            "create branch other",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "ff_aba_topic"], p),
            "switch -c ff_aba_topic",
        );
        fs::write(p.join("aba_ff.txt"), "ff-aba\n").expect("write aba_ff");
        assert_cli_success(&run_libra_command(&["add", "aba_ff.txt"], p), "add aba_ff");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "ff aba commit", "--no-verify"], p),
            "commit ff aba",
        );
        let ff_oid = cp_rev_parse(p, "HEAD");
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        let ls_before =
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout)
                .to_string();

        let failed = spawn_libra_command_with_env(
            &["cherry-pick", "--ff", &ff_oid],
            p,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_CHERRY_PICK_RACE_HEAD_ABA", "other"),
            ],
        )
        .wait_with_output()
        .expect("wait for ABA --ff cherry-pick");
        assert!(
            !failed.status.success(),
            "--ff cherry-pick must reject stale ref update after checkout-away-and-back ABA"
        );
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            stderr.contains("HEAD transition (ABA)"),
            "expected HEAD ABA diagnostic on --ff, got:\n{stderr}"
        );
        assert_eq!(cp_rev_parse(p, "HEAD"), main_before);
        assert!(
            !p.join("aba_ff.txt").exists(),
            "aba_ff.txt must be rolled back after --ff ABA rejection"
        );
        assert_eq!(
            String::from_utf8_lossy(&run_libra_command(&["ls-files", "--stage"], p).stdout),
            ls_before,
            "index must roll back cleanly after --ff ABA rejection"
        );
    }
}

/// Codex R7 #3 (Test B): `cherry-pick` holds the repository-wide
/// `branch-attach.lock` shared with `checkout`/`switch`/`worktree`:
/// 1. Holding `.libra/branch-attach.lock` blocks `cherry-pick` before it mutates
///    index/worktree or advances HEAD, then lets it complete cleanly once unlocked.
/// 2. While `cherry-pick` is inside its apply+ref-advance critical section,
///    `.libra/branch-attach.lock` is held exclusively (blocking both OS `try_lock`
///    and a concurrent `switch` in a linked worktree until `cherry-pick` finishes).
#[test]
fn cherry_pick_serializes_with_checkout_via_branch_attach_lock() {
    let (repo, ids) = feature_commits_repo(&["serialized_1.txt", "serialized_2.txt"]);
    let p = repo.path();
    let main_before = cp_rev_parse(p, "HEAD");
    assert_cli_success(
        &run_libra_command(&["branch", "other"], p),
        "create branch other",
    );

    // Part 1: externally holding `.libra/branch-attach.lock` (as `checkout`/`switch`
    // does) blocks `cherry-pick` before worktree/index/ref mutation, then unblocks cleanly.
    {
        let lock_path = p.join(".libra/branch-attach.lock");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .expect("open branch-attach.lock");
        lock_file.lock().expect("acquire branch-attach.lock");

        let mut blocked_cp = spawn_libra_command_with_env(&["cherry-pick", &ids[0]], p, &[]);
        std::thread::sleep(std::time::Duration::from_millis(250));
        if let Some(status) = blocked_cp.try_wait().expect("poll blocked cherry-pick") {
            let out = blocked_cp
                .wait_with_output()
                .expect("read blocked cherry-pick output");
            panic!(
                "cherry-pick must block while branch-attach.lock is held (exited with {status:?}, stderr={})",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(
            !p.join("serialized_1.txt").exists(),
            "cherry-pick must not mutate worktree while blocked on branch-attach.lock"
        );
        assert_eq!(
            cp_rev_parse(p, "HEAD"),
            main_before,
            "cherry-pick must not advance HEAD while blocked on branch-attach.lock"
        );

        lock_file.unlock().expect("release branch-attach.lock");
        drop(lock_file);

        let cp_out = blocked_cp
            .wait_with_output()
            .expect("wait for unblocked cherry-pick");
        assert_cli_success(
            &cp_out,
            "cherry-pick must succeed once branch-attach.lock is released",
        );
        assert!(p.join("serialized_1.txt").is_file());
    }

    // Part 2: while `cherry-pick` is inside its apply+ref-advance critical section,
    // it holds `.libra/branch-attach.lock` exclusively, blocking both direct
    // `try_lock` AND a concurrent `switch -f other` in a linked worktree.
    let main_before_second = cp_rev_parse(p, "main");
    let linked_wt_parent = tempdir().expect("linked worktree parent");
    let linked_wt = linked_wt_parent.path().join("wt-linked");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "-b",
                "wt-branch",
                linked_wt.to_str().expect("utf8 linked_wt"),
            ],
            p,
        ),
        "add linked worktree",
    );

    let rendezvous = tempdir().expect("rendezvous tempdir");
    let rdir_str = rendezvous.path().to_str().expect("utf8 rendezvous path");
    let ready_file = rendezvous.path().join("ready");
    let go_file = rendezvous.path().join("go");

    let mut cp_child = spawn_libra_command_with_env(
        &["cherry-pick", &ids[1]],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CHERRY_PICK_RENDEZVOUS_DIR", rdir_str),
        ],
    );

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for cherry-pick rendezvous ready file"
        );
        assert!(
            cp_child.try_wait().expect("poll cp child").is_none(),
            "cherry-pick exited unexpectedly before reaching rendezvous"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Confirm `.libra/branch-attach.lock` is held exclusively right now.
    let probe = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(p.join(".libra/branch-attach.lock"))
        .expect("open branch-attach.lock for probe");
    assert!(
        matches!(probe.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "cherry-pick must hold exclusive branch-attach.lock across apply and ref update"
    );

    // Spawn concurrent `switch -f other` in the linked worktree (independent
    // operation-v2 scope, sharing common `.libra/branch-attach.lock`).
    let mut switch_child =
        spawn_libra_command_with_env(&["switch", "-f", "other"], &linked_wt, &[]);
    std::thread::sleep(std::time::Duration::from_millis(250));
    if let Some(status) = switch_child.try_wait().expect("poll linked switch child") {
        let out = switch_child
            .wait_with_output()
            .expect("read linked switch output");
        panic!(
            "concurrent linked-worktree `switch -f other` must block on branch-attach.lock while cherry-pick is in its critical section (exited early with {status:?}, stdout={}, stderr={})",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    // Release cherry-pick so it completes its ref advance and drops `branch-attach.lock`.
    fs::write(&go_file, b"go\n").expect("write go file");
    let cp_out = cp_child.wait_with_output().expect("wait for cherry-pick");
    assert_cli_success(&cp_out, "cherry-pick must finish cleanly once released");
    let main_after_cp = cp_rev_parse(p, "main");
    assert_ne!(
        main_after_cp, main_before_second,
        "main must advance to the second cherry-picked commit"
    );

    // Now the linked worktree's `switch -f other` unblocks and completes cleanly.
    let switch_out = switch_child
        .wait_with_output()
        .expect("wait for linked switch");
    assert_cli_success(
        &switch_out,
        "queued linked-worktree `switch -f other` must succeed once cherry-pick releases branch-attach.lock",
    );
    assert_eq!(
        cp_rev_parse(p, "main"),
        main_after_cp,
        "main must retain the landed cherry-pick commit after serialized linked switch"
    );
    assert_eq!(
        cp_rev_parse(&linked_wt, "HEAD"),
        main_before,
        "linked worktree HEAD must now be on branch `other`"
    );
}

// ---------------------------------------------------------------------------
// PLM-07 (#543): Git conflict advice, selective --skip, unborn --abort,
// sequencer option persistence, and t3511 -s/-x footer formatting
// ---------------------------------------------------------------------------

#[test]
fn plm07_conflict_advice_no_commit_and_selective_skip() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    fs::write(p.join("tracked.txt"), "side-change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "picked", "--no-verify"], p),
        "commit picked",
    );
    let picked = cp_rev_parse(p, "HEAD");
    fs::write(p.join("extra.txt"), "extra\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add extra");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    let second = cp_rev_parse(p, "HEAD");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("tracked.txt"), "main-change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-diverge", "--no-verify"], p),
        "commit main",
    );

    // 1. --no-commit conflict emits `could not apply <short>... picked`, does NOT mention --continue/--skip, and sets no CHERRY_PICK_HEAD.
    let nc = run_libra_command(&["cherry-pick", "--no-commit", &picked], p);
    assert_eq!(nc.status.code(), Some(1));
    let nc_err = String::from_utf8_lossy(&nc.stderr);
    assert!(
        nc_err.contains(&format!("could not apply {}... picked", &picked[..7])),
        "stderr={nc_err}"
    );
    assert!(!nc_err.contains("--continue"), "stderr={nc_err}");
    assert!(!nc_err.contains("--skip"), "stderr={nc_err}");
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "CHERRY_PICK_HEAD"], p)
            .status
            .success(),
        "cherry-pick --no-commit must not set CHERRY_PICK_HEAD"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], p),
        "reset after nc",
    );

    // 2. Normal cherry-pick conflict emits `could not apply <short>... picked` + --continue/--skip/--abort hints.
    let cp = run_libra_command(&["cherry-pick", &picked, &second], p);
    assert_eq!(cp.status.code(), Some(1));
    let cp_err = String::from_utf8_lossy(&cp.stderr);
    assert!(
        cp_err.contains(&format!("could not apply {}... picked", &picked[..7])),
        "stderr={cp_err}"
    );
    assert!(
        cp_err.contains("After resolving the conflicts"),
        "stderr={cp_err}"
    );
    assert!(
        cp_err.contains("libra cherry-pick --continue"),
        "stderr={cp_err}"
    );
    assert!(
        cp_err.contains("libra cherry-pick --skip"),
        "stderr={cp_err}"
    );
    assert!(
        cp_err.contains("libra cherry-pick --abort"),
        "stderr={cp_err}"
    );

    // 3. Selective --skip advice (TC-0428): while stopped on conflict, launching another cherry-pick advises --skip.
    let mid_stopped = run_libra_command(&["cherry-pick", &second], p);
    assert!(!mid_stopped.status.success());
    let mid_stopped_err = String::from_utf8_lossy(&mid_stopped.stderr);
    assert!(
        mid_stopped_err.contains("--skip"),
        "expected --skip advice: {mid_stopped_err}"
    );

    // Resolve and commit externally (stop_concluded = true): launching another cherry-pick omits --skip.
    fs::write(p.join("tracked.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "stage resolved",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "manual resolution", "--no-verify"], p),
        "manual commit",
    );
    let mid_concluded = run_libra_command(&["cherry-pick", &second], p);
    assert!(!mid_concluded.status.success());
    let mid_concluded_err = String::from_utf8_lossy(&mid_concluded.stderr);
    assert!(
        !mid_concluded_err.contains("--skip"),
        "concluded stop must omit --skip advice: {mid_concluded_err}"
    );
    assert_cli_success(&run_libra_command(&["cherry-pick", "--quit"], p), "quit");
}

#[test]
fn plm07_unborn_abort_refuses_branch_yet_to_be_born_tc0470() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    fs::write(p.join("tracked.txt"), "mod\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "c2",
    );
    let c2 = cp_rev_parse(p, "HEAD");
    fs::write(p.join("fresh.txt"), "fresh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "fresh.txt"], p), "add fresh");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "c3",
    );
    let c3 = cp_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-tc0470"], p),
        "switch orphan",
    );
    let conflict = run_libra_command(&["cherry-pick", &c2, &c3], p);
    assert!(!conflict.status.success());

    // Abort while HEAD is still unborn fails with `cannot abort from a branch yet to be born`.
    let abort = run_libra_command(&["cherry-pick", "--abort"], p);
    assert_eq!(abort.status.code(), Some(128));
    let abort_err = String::from_utf8_lossy(&abort.stderr);
    assert!(
        abort_err.contains("cannot abort from a branch yet to be born"),
        "expected Git unborn abort message, got: {abort_err}"
    );

    // Skipping the conflicted commit still works cleanly and lands c3 as root commit.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "skip works after refused unborn abort",
    );
    assert_eq!(log_subjects(p), vec!["c3"]);
}

#[test]
fn plm07_continue_nil_patch_and_option_persistence() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "switch side",
    );
    fs::write(p.join("tracked.txt"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side-commit", "--no-verify"], p),
        "commit side",
    );
    let side = cp_rev_parse(p, "HEAD");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("tracked.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-commit", "--no-verify"], p),
        "commit main",
    );

    // 1. Default pick resolved to nil patch (ours) stops on --continue and allows --skip (TC-0438/0449).
    let cp = run_libra_command(&["cherry-pick", &side], p);
    assert!(!cp.status.success());
    fs::write(p.join("tracked.txt"), "main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "resolve to ours",
    );
    let cont = run_libra_command(&["cherry-pick", "--continue"], p);
    assert!(
        !cont.status.success(),
        "nil resolution without --keep-redundant-commits must stop"
    );
    assert!(
        String::from_utf8_lossy(&cont.stderr).contains("The previous cherry-pick is now empty"),
        "stderr={}",
        String::from_utf8_lossy(&cont.stderr)
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--skip"], p),
        "skip nil patch",
    );

    // 2. `--keep-redundant-commits -x -s` persists through conflict + `--continue` (TC-0430/0440/0485).
    let cp2 = run_libra_command(
        &["cherry-pick", "--keep-redundant-commits", "-x", "-s", &side],
        p,
    );
    assert!(!cp2.status.success());
    fs::write(p.join("tracked.txt"), "main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "resolve to ours",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--continue"], p),
        "--continue remembers --keep-redundant-commits -x -s",
    );
    let msg = cp_head_message(p);
    assert!(
        msg.contains(&format!("(cherry picked from commit {side})")),
        "{msg}"
    );
    assert!(msg.contains("Signed-off-by:"), "{msg}");
}

#[test]
fn plm07_dash_x_and_signoff_footer_formatting_t3511() {
    let repo = fixture_cache::committed_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "user.email",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "src"], p),
        "switch src",
    );
    // 1. One-line subject with no trailing NL.
    fs::write(p.join("f1.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f1.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=verbatim",
                "-m",
                "one-liner",
                "--no-verify",
            ],
            p,
        ),
        "commit f1",
    );
    let c1 = cp_rev_parse(p, "HEAD");

    // 2. Commit with existing `(cherry picked from commit ...)` footer.
    fs::write(p.join("f2.txt"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    let msg2 = format!("has-x-footer\n\n(cherry picked from commit {c1})");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--cleanup=verbatim", "-m", &msg2, "--no-verify"],
            p,
        ),
        "commit f2",
    );
    let c2 = cp_rev_parse(p, "HEAD");

    // 3. Commit ending with committer's own Signed-off-by.
    fs::write(p.join("f3.txt"), "3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f3.txt"], p), "add f3");
    let msg3 = "has-sob\n\nSigned-off-by: Test User <test@example.com>\n";
    assert_cli_success(
        &run_libra_command(
            &["commit", "--cleanup=verbatim", "-m", msg3, "--no-verify"],
            p,
        ),
        "commit f3",
    );
    let c3 = cp_rev_parse(p, "HEAD");

    // 4. Commit with dirty whitespace for `-x` cleanup (TC-0530).
    fs::write(p.join("f4.txt"), "4\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f4.txt"], p), "add f4");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--cleanup=verbatim",
                "-m",
                "msg   \n\n\nbody   \n\n",
                "--no-verify",
            ],
            p,
        ),
        "commit f4",
    );
    let c4 = cp_rev_parse(p, "HEAD");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    let head_body = || {
        let raw = cp_head_message(p);
        raw.split_once("\n\n")
            .map(|(_, body)| body.trim_end_matches('\n').to_string())
            .unwrap_or(raw)
    };

    // TC-0488/0525: -x -s on one-liner inserts blank line before footer, no blank line between -x and -s.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-x", "-s", &c1], p),
        "pick c1",
    );
    assert_eq!(
        head_body(),
        format!(
            "one-liner\n\n(cherry picked from commit {c1})\nSigned-off-by: Test User <test@example.com>"
        )
    );

    // TC-0498/0499/0529: existing `(cherry picked from ...)` treated as conforming footer (single \n).
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-s", &c2], p),
        "pick c2 -s",
    );
    assert_eq!(
        head_body(),
        format!(
            "has-x-footer\n\n(cherry picked from commit {c1})\nSigned-off-by: Test User <test@example.com>"
        )
    );

    // TC-0494: -s refrains from duplicating trailing committer SOB.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-s", &c3], p),
        "pick c3 -s",
    );
    assert_eq!(
        head_body(),
        "has-sob\n\nSigned-off-by: Test User <test@example.com>"
    );

    // TC-0495: -x -s adds SOB after -x even when trailing SOB already matched committer.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~1"], p),
        "reset c3",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-x", "-s", &c3], p),
        "pick c3 -x -s",
    );
    assert_eq!(
        head_body(),
        format!(
            "has-sob\n\nSigned-off-by: Test User <test@example.com>\n(cherry picked from commit {c3})\nSigned-off-by: Test User <test@example.com>"
        )
    );

    // TC-0530: -x cleans trailing spaces and extra blank lines.
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-x", &c4], p),
        "pick c4 -x",
    );
    assert_eq!(
        head_body(),
        format!("msg\n\nbody\n\n(cherry picked from commit {c4})")
    );
}

/// CSR2-03 AC4 (`TC-0515` / `t/t3501-revert-cherry-pick.sh#9`):
/// `switch --orphan unborn` -> `cherry-pick --ff initial` -> `checkout --detach`
/// -> `branch -D unborn` -> `switch --orphan unborn` ->
/// `cherry-pick initial --allow-empty` creates a new root commit on `unborn`
/// whose tree matches `initial` (`diff --exit-code initial`) and whose OID
/// differs from `initial`; also verifies an originally-empty root commit on an
/// unborn branch is blocked without `--allow-empty` and succeeds with
/// `--allow-empty`.
#[test]
fn cherry_pick_unborn_allow_empty_t3501_tc0515() {
    let repo = tempdir().expect("t3501 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("foo"), "initial content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "foo"], p), "add foo");
    let c1_out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .args(["commit", "-m", "initial", "--no-verify"])
        .output()
        .expect("commit initial");
    assert_cli_success(&c1_out, "commit initial");
    let initial = cp_rev_parse(p, "HEAD");

    // 1. Sequence mirroring t3501#8 -> #9:
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn"], p),
        "switch --orphan unborn (1)",
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--ff", &initial], p),
        "cherry-pick --ff initial",
    );
    assert_eq!(cp_rev_parse(p, "HEAD"), initial);

    assert_cli_success(
        &run_libra_command(&["checkout", "--detach"], p),
        "checkout --detach",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "unborn"], p),
        "branch -D unborn",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn"], p),
        "switch --orphan unborn (2)",
    );

    let pick_allow_empty = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_COMMITTER_DATE", "2020-01-02T00:00:00Z")
        .args(["cherry-pick", &initial, "--allow-empty"])
        .output()
        .expect("cherry-pick initial --allow-empty");
    assert_cli_success(&pick_allow_empty, "cherry-pick initial --allow-empty");

    let new_head = cp_rev_parse(p, "HEAD");
    assert_ne!(
        new_head, initial,
        "non-ff cherry-pick --allow-empty must create a new root commit"
    );
    assert_cli_success(
        &run_libra_command(&["diff", "--exit-code", &initial], p),
        "diff --exit-code initial",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout).trim(),
        "unborn"
    );

    // 2. Originally-empty root commit on an unborn branch:
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "empty-src"], p),
        "switch --orphan empty-src",
    );
    let empty_root_out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_AUTHOR_DATE", "2020-01-03T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2020-01-03T00:00:00Z")
        .args(["commit", "--allow-empty", "-m", "empty root", "--no-verify"])
        .output()
        .expect("commit empty root");
    assert_cli_success(&empty_root_out, "commit empty root");
    let empty_root = cp_rev_parse(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "unborn-empty"], p),
        "switch --orphan unborn-empty",
    );
    let blocked = run_libra_command(&["cherry-pick", &empty_root], p);
    assert!(
        !blocked.status.success(),
        "empty root cherry-pick without --allow-empty must fail"
    );
    let allowed = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(p))
        .current_dir(p)
        .env("GIT_COMMITTER_DATE", "2020-01-04T00:00:00Z")
        .args(["cherry-pick", &empty_root, "--allow-empty"])
        .output()
        .expect("cherry-pick empty root --allow-empty");
    assert_cli_success(&allowed, "cherry-pick empty root --allow-empty");
    assert_ne!(cp_rev_parse(p, "HEAD"), empty_root);
}
