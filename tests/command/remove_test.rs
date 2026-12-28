//! Tests rm command removing files from the index and working tree while respecting flags.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, io::Write, path::PathBuf};

use super::*;

// Except for the force test, all tests must also include checking for the presence of
// a force situation. Because under normal circumstances, if the commit stage and the working
// area are not consistent, deletion is prohibited.

/// Helper function to create a file with content.
fn create_file(path: &str, content: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::File::create(&path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
    path
}

#[test]
fn test_remove_cli_missing_pathspec_returns_cli_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["rm", "no-such.txt"], repo.path());

    assert_eq!(output.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("fatal: pathspec 'no-such.txt' did not match any files")
    );
}

#[test]
fn test_remove_json_reports_successful_file_removal() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "rm", "tracked.txt"], repo.path());

    assert_cli_success(&output, "json rm tracked file");
    assert!(
        output.stderr.is_empty(),
        "json rm should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "rm");
    assert_eq!(
        parsed["data"]["pathspecs"],
        serde_json::json!(["tracked.txt"])
    );
    assert_eq!(parsed["data"]["cached"], false);
    assert_eq!(parsed["data"]["recursive"], false);
    assert_eq!(parsed["data"]["forced"], false);
    assert_eq!(parsed["data"]["dry_run"], false);
    let paths = parsed["data"]["paths"]
        .as_array()
        .expect("paths should be an array");
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0]["path"], "tracked.txt");
    assert_eq!(paths[0]["removed_from_index"], true);
    assert_eq!(paths[0]["removed_from_disk"], true);
    assert!(
        parsed["data"]["directories"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "file removal should not report directories: {parsed}",
    );
    assert!(
        !repo.path().join("tracked.txt").exists(),
        "rm without --cached should remove the tracked file from disk"
    );
}

#[test]
fn test_remove_machine_dry_run_reports_single_json_line_without_side_effects() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--machine", "rm", "--dry-run", "tracked.txt"],
        repo.path(),
    );

    assert_cli_success(&output, "machine rm dry-run");
    assert!(
        output.stderr.is_empty(),
        "machine rm should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 1, "machine output should be one JSON line");
    let parsed: serde_json::Value = serde_json::from_str(lines[0])
        .unwrap_or_else(|e| panic!("expected machine JSON line, got: {}\nerror: {e}", lines[0]));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "rm");
    assert_eq!(parsed["data"]["dry_run"], true);
    let paths = parsed["data"]["paths"]
        .as_array()
        .expect("paths should be an array");
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0]["path"], "tracked.txt");
    assert_eq!(paths[0]["removed_from_index"], false);
    assert_eq!(paths[0]["removed_from_disk"], false);
    assert!(
        repo.path().join("tracked.txt").exists(),
        "rm --dry-run must keep the tracked file on disk"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests the basic remove functionality by removing a single file
async fn test_remove_single_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    let file_path = create_file("test_file.txt", "Test content");

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_file.txt")],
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

    // Make sure the file exists
    assert!(file_path.exists(), "File should exist before removal");

    // Remove the file
    let mut args = RemoveArgs {
        pathspec: vec![String::from("test_file.txt")],
        cached: false,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args.clone()).await;
    assert!(
        file_path.exists(),
        "File should exist after removal if force is false"
    );
    args.force = true;
    remove::execute(args).await;
    // Verify the file was removed from the filesystem
    assert!(
        !file_path.exists(),
        "File should be removed from filesystem"
    );

    // Verify file is no longer in the index
    let changes = changes_to_be_staged().unwrap();
    assert!(
        !changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as new"
    );
    assert!(
        !changes
            .modified
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as modified"
    );
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as deleted"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests removing a file with --cached flag, which only removes from the index but keeps the file
async fn test_remove_cached() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    let file_path = create_file("test_file.txt", "Test content");

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_file.txt")],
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

    // Make sure the file exists
    assert!(file_path.exists(), "File should exist before removal");

    // Remove the file with --cached flag
    let args = RemoveArgs {
        pathspec: vec![String::from("test_file.txt")],
        cached: true,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;

    // Verify the file still exists in the filesystem
    assert!(file_path.exists(), "File should still exist in filesystem");

    // Verify file appears as new (untracked) in the index
    let changes = changes_to_be_staged().unwrap();
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should appear in changes as new/untracked"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests recursive removal of a directory
async fn test_remove_directory_recursive() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a directory with files
    let file1 = create_file("test_dir/file1.txt", "File 1 content");
    let file2 = create_file("test_dir/file2.txt", "File 2 content");
    let file3 = create_file("test_dir/subdir/file3.txt", "File 3 content");

    // Add all files to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_dir")],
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

    // Make sure the directory and files exist
    assert!(fs::metadata("test_dir").is_ok(), "Directory should exist");
    assert!(file1.exists(), "File 1 should exist");
    assert!(file2.exists(), "File 2 should exist");
    assert!(file3.exists(), "File 3 should exist");

    // Remove the directory recursively
    let mut args = RemoveArgs {
        pathspec: vec![String::from("test_dir")],
        cached: false,
        recursive: true,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args.clone()).await;
    // Verify the directory and files still exists if force is false
    assert!(
        fs::metadata("test_dir").is_ok(),
        "Directory should still exist"
    );
    assert!(file1.exists(), "File 1 should still exist");
    assert!(file2.exists(), "File 2 should still exist");
    assert!(file3.exists(), "File 3 should still exist");

    args.force = true;
    remove::execute(args).await;
    // Verify the directory and files were removed if force is true
    assert!(
        fs::metadata("test_dir").is_err(),
        "Directory should be removed"
    );
    assert!(!file1.exists(), "File 1 should be removed");
    assert!(!file2.exists(), "File 2 should be removed");
    assert!(!file3.exists(), "File 3 should be removed");

    // Verify files are no longer in the index
    let changes = changes_to_be_staged().unwrap();
    for file in &[file1, file2, file3] {
        let file_str = file.to_str().unwrap();
        assert!(
            !changes.new.iter().any(|x| x.to_str().unwrap() == file_str),
            "File should not appear in changes as new"
        );
        assert!(
            !changes
                .modified
                .iter()
                .any(|x| x.to_str().unwrap() == file_str),
            "File should not appear in changes as modified"
        );
        assert!(
            !changes
                .deleted
                .iter()
                .any(|x| x.to_str().unwrap() == file_str),
            "File should not appear in changes as deleted"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
/// Tests attempting to remove a directory without -r flag should fail
async fn test_remove_directory_without_recursive() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a directory with files
    let file1 = create_file("test_dir/file1.txt", "File 1 content");
    let file2 = create_file("test_dir/file2.txt", "File 2 content");

    // Add all files to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_dir")],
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

    // Make sure the directory and files exist
    assert!(fs::metadata("test_dir").is_ok(), "Directory should exist");
    assert!(file1.exists(), "File 1 should exist");
    assert!(file2.exists(), "File 2 should exist");

    // Attempt to remove the directory without recursive flag
    let args = RemoveArgs {
        pathspec: vec![String::from("test_dir")],
        cached: false,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;
    // Removing a directory without recursive should fail - the function should handle this internally

    // Verify the directory and files still exist
    assert!(
        fs::metadata("test_dir").is_ok(),
        "Directory should still exist"
    );
    assert!(file1.exists(), "File 1 should still exist");
    assert!(file2.exists(), "File 2 should still exist");
}

#[tokio::test]
#[serial(cwd)]
/// Tests removing a file that does not exist in the index
async fn test_remove_untracked_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file but don't add it to the index
    let file_path = create_file("untracked_file.txt", "Untracked content");

    // Make sure the file exists
    assert!(file_path.exists(), "File should exist");

    // Attempt to remove the untracked file (should fail/do nothing)
    let mut args = RemoveArgs {
        pathspec: vec![String::from("untracked_file.txt")],
        cached: false,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args.clone()).await;
    // Removing an untracked file should return an error - the function should handle this internally

    // Verify the file still exists
    assert!(file_path.exists(), "File should still exist");
    args.force = true;
    remove::execute(args).await;
    assert!(file_path.exists(), "File should still exist");
}

#[tokio::test]
#[serial(cwd)]
/// Tests removing a file that has been modified after being added to the index
async fn test_remove_modified_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    let file_path = create_file("test_file.txt", "Initial content");

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_file.txt")],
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

    // Modify the file
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&file_path)
        .unwrap();
    file.write_all(b" - Modified").unwrap();
    drop(file);

    // Remove the file
    let args = RemoveArgs {
        pathspec: vec![String::from("test_file.txt")],
        cached: false,
        recursive: false,
        force: true,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;

    // Verify the file was removed.
    assert!(!file_path.exists(), "File should be removed");

    // Verify file is not in the index.
    let changes = changes_to_be_staged().unwrap();
    assert!(
        !changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as new"
    );
    assert!(
        !changes
            .modified
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as modified"
    );
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear in changes as deleted"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests removing multiple files at once
async fn test_remove_multiple_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create multiple files
    let file1 = create_file("file1.txt", "File 1 content");
    let file2 = create_file("file2.txt", "File 2 content");
    let file3 = create_file("file3.txt", "File 3 content");

    // Add all files to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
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

    // Make sure all files exist
    assert!(file1.exists(), "File 1 should exist");
    assert!(file2.exists(), "File 2 should exist");
    assert!(file3.exists(), "File 3 should exist");

    // Remove multiple files at once
    let mut args = RemoveArgs {
        pathspec: vec![String::from("file1.txt"), String::from("file3.txt")],
        cached: false,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args.clone()).await;
    // Verify the specified files were removed
    assert!(file1.exists(), "File 1 should still exist");
    assert!(file2.exists(), "File 2 should still exist");
    assert!(file3.exists(), "File 3 should still exist");
    args.force = true;
    remove::execute(args).await;
    // Verify the specified files were removed
    assert!(!file1.exists(), "File 1 should be removed");
    assert!(file2.exists(), "File 2 should still exist");
    assert!(!file3.exists(), "File 3 should be removed");
}

#[tokio::test]
#[serial(cwd)]
/// Tests the --dry-run flag which shows what would be removed without actually removing anything
async fn test_remove_dry_run() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create multiple files
    let file1 = create_file("file1.txt", "File 1 content");
    let file2 = create_file("file2.txt", "File 2 content");
    let file3 = create_file("subdir/file3.txt", "File 3 content");

    // Add all files to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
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

    // Make sure all files exist before dry-run
    assert!(file1.exists(), "File 1 should exist before dry-run");
    assert!(file2.exists(), "File 2 should exist before dry-run");
    assert!(file3.exists(), "File 3 should exist before dry-run");

    // Run rm with --dry-run flag
    let args = RemoveArgs {
        pathspec: vec![String::from("file1.txt"), String::from("file2.txt")],
        cached: false,
        recursive: false,
        force: false,
        dry_run: true,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;

    // Verify that no files were actually removed
    assert!(file1.exists(), "File 1 should still exist after dry-run");
    assert!(file2.exists(), "File 2 should still exist after dry-run");
    assert!(file3.exists(), "File 3 should still exist after dry-run");

    // Verify files are still in the index by checking they don't appear as deleted
    let changes = changes_to_be_staged().unwrap();
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap() == "file1.txt"),
        "File 1 should not appear as deleted"
    );
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap() == "file2.txt"),
        "File 2 should not appear as deleted"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --dry-run with --cached flag
async fn test_remove_dry_run_cached() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    let file_path = create_file("test_file.txt", "Test content");

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_file.txt")],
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

    // Run rm with --dry-run and --cached flags
    let args = RemoveArgs {
        pathspec: vec![String::from("test_file.txt")],
        cached: true,
        recursive: false,
        force: false,
        dry_run: true,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;

    // Verify the file still exists in both filesystem and index
    assert!(file_path.exists(), "File should still exist in filesystem");

    // Verify file doesn't appear as deleted in changes
    let changes = changes_to_be_staged().unwrap();
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file.txt"),
        "File should not appear as deleted"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests --dry-run with recursive directory removal
async fn test_remove_dry_run_recursive() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a directory with files
    let file1 = create_file("test_dir/file1.txt", "File 1 content");
    let file2 = create_file("test_dir/file2.txt", "File 2 content");
    let file3 = create_file("test_dir/subdir/file3.txt", "File 3 content");

    // Add all files to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_dir")],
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

    // Run rm with --dry-run and --recursive flags
    let args = RemoveArgs {
        pathspec: vec![String::from("test_dir")],
        cached: false,
        recursive: true,
        force: false,
        dry_run: true,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args).await;

    // Verify that no files or directories were actually removed
    assert!(file1.exists(), "File 1 should still exist after dry-run");
    assert!(file2.exists(), "File 2 should still exist after dry-run");
    assert!(file3.exists(), "File 3 should still exist after dry-run");
    assert!(
        PathBuf::from("test_dir").exists(),
        "Directory should still exist"
    );
    assert!(
        PathBuf::from("test_dir/subdir").exists(),
        "Subdirectory should still exist"
    );

    // Verify files are still tracked by checking they don't appear as deleted
    let changes = changes_to_be_staged().unwrap();
    assert!(
        !changes
            .deleted
            .iter()
            .any(|x| x.to_str().unwrap().starts_with("test_dir/")),
        "No files in test_dir should appear as deleted"
    );
}
#[tokio::test]
#[serial(cwd)]
/// Tests --ignore-unmatch with recursive directory removal
async fn test_remove_ignore_unmatch() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a directory with files
    let file1 = create_file("test_dir/file1.txt", "File 1 content");
    let file2 = create_file("test_dir/file2.txt", "File 2 content");

    // Add file 1 to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test_dir/file1.txt")],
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

    // Run rm without ignore_unmatch flag
    let mut args = RemoveArgs {
        pathspec: vec![
            String::from("test_dir/file1.txt"),
            String::from("test_dir/file2.txt"),
        ],
        cached: false,
        recursive: true,
        force: true,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    };
    remove::execute(args.clone()).await;

    // Verify that no files or directories were removed
    assert!(file1.exists(), "File 1 should still exist");
    assert!(file2.exists(), "File 2 should still exist");

    args.ignore_unmatch = true;
    remove::execute(args).await;

    assert!(!file1.exists(), "File 1 should be remove");
    assert!(file2.exists(), "File 2 should still exist");
}
#[tokio::test]
#[serial(cwd)]
/// Tests rm --pathspec-from-file with newline-separated file
async fn test_remove_pathspec_from_file_newline() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create files
    let file1 = create_file("file1.txt", "File 1 content");
    let file2 = create_file("file2.txt", "File 2 content");

    // Add all files to index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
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

    // Create newline-separated pathspec file
    fs::write("paths.txt", "file1.txt\n").unwrap();

    let args = RemoveArgs {
        pathspec: vec![], // pathspec comes from file
        cached: false,
        recursive: false,
        force: true,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: Some(String::from("paths.txt")),
        pathspec_file_nul: false,
        sparse: false,
    };

    remove::execute(args).await;

    assert!(!file1.exists(), "file1.txt should be removed");
    assert!(file2.exists(), "file2.txt should still exist");
}
#[tokio::test]
#[serial(cwd)]
/// Tests rm --pathspec-from-file with NUL-separated file
async fn test_remove_pathspec_from_file_nul() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create files
    let file1 = create_file("file1.txt", "File 1 content");
    let file2 = create_file("file2.txt", "File 2 content");

    // Add all files to index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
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

    // Create NUL-separated pathspec file
    let mut data = Vec::new();
    data.extend_from_slice(b"file1.txt\0");
    fs::write("paths.bin", data).unwrap();

    let args = RemoveArgs {
        pathspec: vec![],
        cached: false,
        recursive: false,
        force: true,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: Some(String::from("paths.bin")),
        pathspec_file_nul: true,
        sparse: false,
    };

    remove::execute(args).await;

    assert!(!file1.exists(), "file1.txt should be removed");
    assert!(file2.exists(), "file2.txt should still exist");
}
#[tokio::test]
#[serial(cwd)]
/// Tests rm --pathspec-from-file with --ignore-unmatch
async fn test_remove_pathspec_from_file_ignore_unmatch() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    let file1 = create_file("file1.txt", "File 1 content");

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file1.txt")],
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

    // Pathspec file contains one valid and one invalid path
    fs::write("paths.txt", "file1.txt\nnot_exist.txt\n").unwrap();

    let mut args = RemoveArgs {
        pathspec: vec![],
        cached: false,
        recursive: false,
        force: true,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: Some(String::from("paths.txt")),
        pathspec_file_nul: false,
        sparse: false,
    };

    // Without --ignore-unmatch: should not remove
    remove::execute(args.clone()).await;
    assert!(file1.exists(), "file1.txt should still exist");

    // With --ignore-unmatch: should remove valid file
    args.ignore_unmatch = true;
    remove::execute(args).await;
    assert!(!file1.exists(), "file1.txt should be removed");
}

/// `libra rm --help` surfaces the EXAMPLES banner so users see the
/// single-file, recursive, `--cached`, force, dry-run, pathspec-from-file,
/// and JSON forms before they hit one of `rm`'s strict
/// conflicting-state safety errors. Cross-cutting `--help` EXAMPLES
/// rollout per `docs/development/commands/_general.md` item B.
#[test]
fn test_rm_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for rm --help");
    let output = run_libra_command(&["rm", "--help"], repo.path());
    assert!(
        output.status.success(),
        "rm --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "rm --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra rm stale.txt",
        "libra rm -r logs/",
        "libra rm --cached secrets.env",
        "libra rm -f conflicted.txt",
        "libra rm --dry-run",
        "libra rm --pathspec-from-file",
        "libra rm --json",
    ] {
        assert!(
            stdout.contains(invocation),
            "rm --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

/// `rm --sparse` is accepted on the CLI as a no-op (Libra has no
/// sparse-checkout cone). Driven through the real binary so the clap flag is
/// proven to parse; combined with `--cached`, the file is untracked from the
/// index but kept on disk exactly as a plain `rm --cached` would.
#[test]
fn test_remove_sparse_flag_is_noop() {
    let repo = create_committed_repo_via_cli();
    let tracked = repo.path().join("tracked.txt");
    assert!(tracked.exists(), "tracked.txt exists before removal");

    let output = run_libra_command(&["rm", "--cached", "--sparse", "tracked.txt"], repo.path());
    assert_cli_success(&output, "rm --cached --sparse should be accepted");

    // Working-tree file is kept (--cached), proving --sparse changed nothing.
    assert!(
        tracked.exists(),
        "rm --cached --sparse keeps the working-tree file"
    );

    // The index no longer tracks the file (the --cached removal still applied).
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert_cli_success(&ls, "ls-files should succeed");
    let tracked_list = String::from_utf8_lossy(&ls.stdout);
    assert!(
        !tracked_list.contains("tracked.txt"),
        "rm --cached --sparse untracks the file from the index: {tracked_list}"
    );
}

/// WT-04 (M-RM R1–R5, issues/476): the three `rm` refusal classes are
/// `LBR-CONFLICT-002` (category=conflict, exit 128) with Git's wording and its
/// 4-space file-list indent.
#[test]
fn test_remove_refusal_error_code_matrix() {
    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let repo = tempdir().expect("tempdir");
        let root = repo.path().to_path_buf();
        init_repo_via_cli(&root);
        configure_identity_via_cli(&root);
        fs::write(root.join("a.txt"), "a\n").expect("write a");
        fs::write(root.join("b.txt"), "b\n").expect("write b");
        assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], &root), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], &root),
            "commit",
        );
        (repo, root)
    }

    // R1: a staged change is refused with the conflict code and 4-space indent.
    let (_repo, root) = setup();
    fs::write(root.join("a.txt"), "a2\n").expect("stage change");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &root), "add staged");
    let refused = run_libra_command(&["rm", "a.txt"], &root);
    assert_eq!(refused.status.code(), Some(128), "R1 exit");
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("the following file has changes staged in the index:"),
        "R1 wording: {stderr}"
    );
    assert!(
        stderr.contains("\n    a.txt\n"),
        "R1 4-space indent: {stderr}"
    );
    assert!(
        !stderr.contains("\ta.txt"),
        "R1 must not use tabs: {stderr}"
    );
    assert!(stderr.contains("LBR-CONFLICT-002"), "R1 code: {stderr}");
    assert!(
        !stderr.contains("LBR-INTERNAL-001"),
        "R1 old code: {stderr}"
    );

    // R2: a local modification.
    let (_repo, root) = setup();
    fs::write(root.join("a.txt"), "a3\n").expect("modify");
    let refused = run_libra_command(&["rm", "a.txt"], &root);
    assert_eq!(refused.status.code(), Some(128), "R2 exit");
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("the following file has local modifications:"),
        "R2 wording: {stderr}"
    );
    assert!(stderr.contains("\n    a.txt\n"), "R2 indent: {stderr}");
    assert!(stderr.contains("LBR-CONFLICT-002"), "R2 code: {stderr}");

    // R3: staged content differs from both the worktree file and HEAD.
    let (_repo, root) = setup();
    fs::write(root.join("a.txt"), "staged\n").expect("stage");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &root), "add");
    fs::write(root.join("a.txt"), "worktree\n").expect("modify after stage");
    let refused = run_libra_command(&["rm", "--cached", "a.txt"], &root);
    assert_eq!(refused.status.code(), Some(128), "R3 exit");
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("staged content different from both the\nfile and the HEAD:"),
        "R3 wording: {stderr}"
    );
    assert!(
        stderr.contains("(use -f to force removal)"),
        "R3 hint: {stderr}"
    );
    assert!(stderr.contains("LBR-CONFLICT-002"), "R3 code: {stderr}");

    // R4: two refused files use the plural heading.
    let (_repo, root) = setup();
    fs::write(root.join("a.txt"), "a4\n").expect("stage a");
    fs::write(root.join("b.txt"), "b4\n").expect("stage b");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], &root),
        "add both",
    );
    let refused = run_libra_command(&["rm", "a.txt", "b.txt"], &root);
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("the following files have changes staged in the index:"),
        "R4 plural heading: {stderr}"
    );
    assert!(stderr.contains("\n    a.txt\n"), "R4 first file: {stderr}");
    assert!(stderr.contains("\n    b.txt\n"), "R4 second file: {stderr}");

    // R5: the structured envelope carries the same classification, dry-run too.
    let (_repo, root) = setup();
    fs::write(root.join("a.txt"), "a5\n").expect("stage");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &root), "add");
    for args in [
        &["--json", "rm", "a.txt"][..],
        &["--json", "rm", "--dry-run", "a.txt"][..],
    ] {
        let refused = run_libra_command(args, &root);
        assert_eq!(refused.status.code(), Some(128), "R5 {args:?} exit");
        let parsed: serde_json::Value =
            serde_json::from_slice(&refused.stderr).unwrap_or_else(|error| {
                panic!(
                    "R5 {args:?}: not JSON: {error}: {}",
                    String::from_utf8_lossy(&refused.stderr)
                )
            });
        assert_eq!(parsed["ok"], serde_json::json!(false), "R5 {args:?}");
        assert_eq!(parsed["error_code"], "LBR-CONFLICT-002", "R5 {args:?}");
        assert_eq!(parsed["category"], "conflict", "R5 {args:?}");
        assert!(
            parsed["message"]
                .as_str()
                .unwrap_or_default()
                .contains("changes staged in the index:"),
            "R5 {args:?} message: {parsed}"
        );
    }
    // Regression: `nosuch.txt` and `rm -f a.txt` keep their behavior (R6).
    let (_repo, root) = setup();
    let missing = run_libra_command(&["rm", "nosuch.txt"], &root);
    assert_ne!(missing.status.code(), Some(0), "R6 unmatched path");
    let forced = run_libra_command(&["rm", "-f", "a.txt"], &root);
    assert_cli_success(&forced, "R6 -f removes");
}

/// WT-04 (M-RM R7, issues/476): the t3600 staged-content refusal cases.
#[test]
fn test_t3600_staged_content_refusals() {
    // t3600:35-59 — a staged change is refused; `-f` overrides.
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("f.txt"), "one\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("f.txt"), "two\n").expect("modify");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "stage");
    let refused = run_libra_command(&["rm", "f.txt"], root);
    assert_eq!(refused.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("LBR-CONFLICT-002"));
    assert_cli_success(&run_libra_command(&["rm", "-f", "f.txt"], root), "rm -f");

    // t3600:809 / :823 — `--cached` refusals keep the file and the index.
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("g.txt"), "base\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    // Staged content differs from the worktree AND from HEAD.
    fs::write(root.join("g.txt"), "staged\n").expect("stage edit");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], root), "add staged");
    fs::write(root.join("g.txt"), "worktree\n").expect("worktree edit");
    let refused = run_libra_command(&["rm", "--cached", "g.txt"], root);
    assert_eq!(refused.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("staged content different from both the\nfile and the HEAD:"),
    );
    assert!(
        root.join("g.txt").exists(),
        "refusal keeps the worktree file"
    );
    let listing = run_libra_command(&["ls-files"], root);
    assert!(
        String::from_utf8_lossy(&listing.stdout).contains("g.txt"),
        "refusal keeps the index entry"
    );
}

/// Issue #483: `rm --dry-run` writes no objects.
#[test]
#[serial_test::serial(cwd)]
fn test_rm_dry_run_writes_no_objects() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("f"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    let before = count_objects_snapshot(p);
    let out = run_libra_command(&["rm", "--dry-run", "f"], p);
    assert_cli_success(&out, "rm --dry-run f");
    assert_no_objects_written(p, &before, "rm --dry-run");
    assert!(p.join("f").exists(), "dry run keeps the working file");
}

/// WT-07 / issue #476 M-ITA-WRITE W7 / `t3600:809`: `rm --cached` succeeds for
/// an intent-to-add entry (there is no staged content to protect), while a
/// worktree `rm` reports Git's "staged content different" refusal.
#[test]
fn test_rm_cached_intent_to_add_entry() {
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    let refused = run_libra_command(&["rm", "new.txt"], root);
    assert_eq!(refused.status.code(), Some(128), "worktree rm refuses");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("staged content different from both the"),
        "worktree rm message: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let files = libra_stdout(&["ls-files", "-s"], root);
    assert!(
        files.contains(EMPTY_BLOB) && files.contains("new.txt"),
        "refused rm must keep the entry: {files}"
    );

    let removed = run_libra_command(&["rm", "--cached", "new.txt"], root);
    assert_cli_success(&removed, "rm --cached");
    let files = libra_stdout(&["ls-files"], root);
    assert!(
        !files.contains("new.txt"),
        "rm --cached must drop it: {files}"
    );
    let status = libra_stdout(&["status", "-s"], root);
    assert!(
        status.contains("?? new.txt"),
        "rm --cached keeps the worktree file untracked: {status}"
    );
}

#[test]
#[serial(cwd)]
fn remove_pathspec_from_file_stdin_and_validation() {
    use std::fs;

    let repo = create_committed_repo_via_cli();
    for name in ["a", "b"] {
        create_file(repo.path().join(name).to_str().unwrap(), name);
    }
    assert_cli_success(
        &run_libra_command(&["add", "a", "b"], repo.path()),
        "add a b",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add a b"], repo.path()),
        "commit a b",
    );
    let stdin =
        run_libra_command_with_stdin(&["rm", "--pathspec-from-file=-"], repo.path(), "a\nb\n");
    assert_cli_success(&stdin, "rm from stdin");
    assert!(!repo.path().join("a").exists());
    assert!(!repo.path().join("b").exists());

    fs::write(repo.path().join("c"), "c").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c"], repo.path()), "add c");
    let nul = run_libra_command_with_stdin(
        &["rm", "-f", "--pathspec-from-file=-", "--pathspec-file-nul"],
        repo.path(),
        "c\0",
    );
    assert_cli_success(&nul, "rm nul stdin");
    assert!(!repo.path().join("c").exists());

    // Re-seed committed files for TC-2678 / WC-12 validation and empty-input checks.
    for (name, body) in [("fileA.t", "A\n"), ("fileB.t", "B\n")] {
        fs::write(repo.path().join(name), body).unwrap();
    }
    fs::write(repo.path().join("list"), "fileB.t\n").unwrap();
    fs::write(repo.path().join("empty.list"), "").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "fileB.t"], repo.path()),
        "add fileA.t fileB.t",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed tc2678", "--no-verify"], repo.path()),
        "commit seed tc2678",
    );

    let ls_before = libra_stdout(&["ls-files", "-s"], repo.path());
    let assert_unchanged = |label: &str| {
        assert_eq!(
            fs::read_to_string(repo.path().join("fileA.t")).unwrap(),
            "A\n",
            "{label}: fileA.t must remain unchanged"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join("fileB.t")).unwrap(),
            "B\n",
            "{label}: fileB.t must remain unchanged"
        );
        assert_eq!(
            libra_stdout(&["ls-files", "-s"], repo.path()),
            ls_before,
            "{label}: index must remain unchanged"
        );
    };

    // WC-12 AC3/AC4 / TC-2678 (t3601#5): --pathspec-from-file + positional pathspec.
    for (label, argv) in [
        (
            "file + positional after --",
            &["rm", "--pathspec-from-file=list", "--", "fileA.t"][..],
        ),
        (
            "stdin + positional",
            &["rm", "--pathspec-from-file=-", "fileA.t"][..],
        ),
    ] {
        let out = run_libra_command(argv, repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label}: expected exit 128, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr
                .contains("'--pathspec-from-file' and pathspec arguments cannot be used together"),
            "{label}: unexpected stderr: {stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label}: expected LBR-CLI-002 in stderr: {stderr}"
        );
        assert!(
            !stderr.contains("fatal: fatal:"),
            "{label}: must not double fatal prefix: {stderr}"
        );
        assert_unchanged(label);
    }

    // WC-12 AC5 / TC-2678 (t3601#5): --pathspec-file-nul without --pathspec-from-file.
    let bare_nul = run_libra_command(&["rm", "--pathspec-file-nul", "fileA.t"], repo.path());
    assert_eq!(
        bare_nul.status.code(),
        Some(128),
        "bare --pathspec-file-nul expected exit 128, stderr={}",
        String::from_utf8_lossy(&bare_nul.stderr)
    );
    let bare_nul_stderr = String::from_utf8_lossy(&bare_nul.stderr);
    assert!(
        bare_nul_stderr
            .contains("the option '--pathspec-file-nul' requires '--pathspec-from-file'"),
        "unexpected bare_nul stderr: {bare_nul_stderr}"
    );
    assert!(
        bare_nul_stderr.contains("Error-Code: LBR-CLI-002"),
        "expected LBR-CLI-002 in bare_nul stderr: {bare_nul_stderr}"
    );
    assert!(
        !bare_nul_stderr.contains("fatal: fatal:"),
        "must not double fatal prefix: {bare_nul_stderr}"
    );
    assert_unchanged("bare --pathspec-file-nul");

    // WC-12 AC6/AC7 / GAW-14 AC3: empty stdin and empty file (line & NUL modes).
    for (label, out) in [
        (
            "empty stdin line mode",
            run_libra_command_with_stdin(&["rm", "--pathspec-from-file=-"], repo.path(), ""),
        ),
        (
            "empty stdin nul mode",
            run_libra_command_with_stdin(
                &["rm", "--pathspec-from-file=-", "--pathspec-file-nul"],
                repo.path(),
                "",
            ),
        ),
        (
            "empty file line mode",
            run_libra_command(&["rm", "--pathspec-from-file=empty.list"], repo.path()),
        ),
        (
            "empty file nul mode",
            run_libra_command(
                &[
                    "rm",
                    "--pathspec-from-file=empty.list",
                    "--pathspec-file-nul",
                ],
                repo.path(),
            ),
        ),
    ] {
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label}: expected exit 128, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("No pathspec was given. Which files should I remove?"),
            "{label}: expected empty-pathspec diagnostic, got: {stderr}"
        );
        assert_unchanged(label);
    }

    // Badly quoted line fails closed with exit 128 and zero mutations.
    let bad_quote = run_libra_command_with_stdin(
        &["rm", "--pathspec-from-file=-"],
        repo.path(),
        "\"unterminated\n",
    );
    assert_eq!(
        bad_quote.status.code(),
        Some(128),
        "bad quote expected exit 128, stderr={}",
        String::from_utf8_lossy(&bad_quote.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad_quote.stderr)
            .contains("line is badly quoted in --pathspec-from-file"),
        "expected badly quoted diagnostic, got: {}",
        String::from_utf8_lossy(&bad_quote.stderr)
    );
    assert_unchanged("badly quoted line");

    // C-quoted line mode path (e.g., spaces / escaped quotes) decodes cleanly per t3601.
    fs::write(repo.path().join("space file.t"), "sp\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "space file.t"], repo.path()),
        "add space file",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add space file", "--no-verify"],
            repo.path(),
        ),
        "commit space file",
    );
    let quoted_out = run_libra_command_with_stdin(
        &["rm", "--pathspec-from-file=-"],
        repo.path(),
        "\"space file.t\"\r\n",
    );
    assert_cli_success(&quoted_out, "rm C-quoted line from stdin");
    assert!(
        !repo.path().join("space file.t").exists(),
        "C-quoted path must be removed"
    );
}

#[test]
#[serial(cwd)]
fn remove_dry_run_short_flag() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let status = || {
        let out = run_libra_command(&["status", "--porcelain"], root);
        assert_cli_success(&out, "status --porcelain");
        out.stdout
    };
    let before = status();
    let index = root.join(".libra/index");
    let snapshot = || {
        [
            fs::read(&index).expect("read index"),
            fs::read(libra::utils::index_tx::epoch_path(&index)).expect("read index epoch"),
            fs::read(libra::utils::index_tx::journal_path(&index)).expect("read resolve-undo"),
            fs::read(root.join("tracked.txt")).expect("read tracked file"),
        ]
    };
    let original = snapshot();
    for flag in ["-n", "--dry-run"] {
        let out = run_libra_command(&["rm", flag, "tracked.txt"], root);
        assert_cli_success(&out, flag);
        assert_eq!(out.stdout, b"rm 'tracked.txt'\n");
        assert!(out.stderr.is_empty(), "unexpected stderr for rm {flag}");
        assert_eq!(snapshot(), original, "rm {flag} must not publish the index");
        assert_eq!(status(), before);
    }
}

#[cfg(unix)]
#[test]
#[serial(cwd)]
fn remove_dry_run_sigpipe_keeps_index() {
    let repo = create_committed_repo_via_cli();
    let index = repo.path().join(".libra/index");
    let before = fs::read(&index).expect("read index before dry-run");
    let (reader, writer) = std::io::pipe().expect("create stdout pipe");
    // Ensure the first write encounters a broken pipe regardless of scheduling.
    drop(reader);
    let output = base_libra_command(&["rm", "-n", "tracked.txt"], repo.path())
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dry-run with closed stdout pipe")
        .wait_with_output()
        .expect("wait for dry-run");
    assert_eq!(
        unix_exit_signal(output.status),
        Some(libc::SIGPIPE),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(index).expect("read index after dry-run"), before);
    assert!(!repo.path().join(".libra/index.lock").exists());
    assert!(repo.path().join("tracked.txt").exists());
}

fn rm_commit_file(p: &std::path::Path, path: &str, content: &str, message: &str) {
    std::fs::write(p.join(path), content).unwrap();
    assert_cli_success(&run_libra_command(&["add", path], p), "add fixture");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-gpg-sign"], p),
        "commit fixture",
    );
}

fn rm_unmerged_fixture() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    rm_commit_file(p, "a", "a0\n", "a0");
    rm_commit_file(p, "k", "k\n", "k");
    assert_cli_success(&run_libra_command(&["branch", "D"], p), "branch D");
    assert_cli_success(&run_libra_command(&["checkout", "D"], p), "co D");
    std::fs::remove_file(p.join("a")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "delete a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete", "--no-gpg-sign"], p),
        "commit delete",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    rm_commit_file(p, "a", "a1\n", "a1");
    let out = run_libra_command(&["merge", "D"], p);
    assert_ne!(out.status.code(), Some(0));
    repo
}

#[test]
fn rm_unmerged_path_removes_all_stages() {
    let repo = rm_unmerged_fixture();
    let p = repo.path();
    let before = run_libra_command(&["ls-files", "-u"], p);
    assert_eq!(String::from_utf8_lossy(&before.stdout).lines().count(), 2);
    assert_cli_success(&run_libra_command(&["rm", "a"], p), "rm unmerged");
    assert!(run_libra_command(&["ls-files", "-u"], p).stdout.is_empty());
    assert!(!p.join("a").exists());

    let repo = rm_unmerged_fixture();
    let p = repo.path();
    std::fs::remove_file(p.join("a")).unwrap();
    assert_cli_success(&run_libra_command(&["rm", "a"], p), "rm missing");
    assert!(run_libra_command(&["ls-files", "-u"], p).stdout.is_empty());

    let repo = rm_unmerged_fixture();
    let p = repo.path();
    std::fs::write(p.join("a"), "locally edited\n").unwrap();
    assert_cli_success(&run_libra_command(&["rm", "a"], p), "rm modified");
    assert!(run_libra_command(&["ls-files", "-u"], p).stdout.is_empty());
    assert!(!p.join("a").exists());
}

/// I1041-07: `src/command/remove.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn remove_routes_index_publish() {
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

    std::fs::write(p.join("a.txt"), "hello\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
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

    assert_cli_success(&run_libra_command(&["rm", "a.txt"], p), "rm a.txt");
    let after = read_epoch();
    assert!(
        after > before,
        "remove must bump index-tx epoch (before={before}, after={after})"
    );
}

fn setup_lf08a_rm_repo() -> tempfile::TempDir {
    let repo = super::case_sensitive_tempdir();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo/SubDir/Nested")).expect("mkdir fOo/SubDir/Nested");
    fs::create_dir_all(root.join("foo/SubDir")).expect("mkdir foo/SubDir");
    fs::write(root.join("fOo/SubDir/a.txt"), "a\n").expect("write a.txt");
    fs::write(root.join("fOo/SubDir/Nested/c.txt"), "c\n").expect("write c.txt");
    fs::write(root.join("foo/SubDir/b.txt"), "b\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );
    repo
}

#[test]
fn lf08a_icase_directory() {
    let repo = setup_lf08a_rm_repo();
    let root = repo.path();
    let sub = root.join("fOo");

    // Without -r, :(icase)subdir must refuse recursive directory removal.
    let no_r = run_libra_command(&["rm", ":(icase)subdir"], &sub);
    assert!(
        !no_r.status.success(),
        "rm :(icase)subdir without -r must fail; stdout={}",
        String::from_utf8_lossy(&no_r.stdout)
    );
    let stderr = String::from_utf8_lossy(&no_r.stderr);
    assert!(
        stderr.contains("recursively without -r"),
        "expected recursive refusal, got: {stderr}"
    );
    assert!(root.join("fOo/SubDir/a.txt").exists());
    assert!(root.join("foo/SubDir/b.txt").exists());

    // Exact file under mixed-case subdir succeeds without -r.
    let single_file = run_libra_command(&["rm", ":(icase)subdir/a.txt"], &sub);
    assert_cli_success(&single_file, "rm exact icase file without -r");
    assert!(!root.join("fOo/SubDir/a.txt").exists());
    assert!(root.join("fOo/SubDir/Nested/c.txt").exists());
    assert!(root.join("foo/SubDir/b.txt").exists());

    // With -r, :(icase)subdir removes only under literal fOo/, leaving foo/SubDir untouched.
    let with_r = run_libra_command(&["rm", "-r", ":(icase)subdir"], &sub);
    assert_cli_success(&with_r, "rm -r :(icase)subdir from fOo");
    assert!(!root.join("fOo/SubDir/Nested/c.txt").exists());
    assert!(
        root.join("foo/SubDir/b.txt").exists(),
        "foo/SubDir/b.txt outside literal cwd must remain on disk"
    );

    let tracked = run_libra_command(&["ls-files"], root);
    assert_cli_success(&tracked, "ls-files after rm -r");
    let lines: Vec<&str> = std::str::from_utf8(&tracked.stdout)
        .expect("utf8 ls-files")
        .lines()
        .collect();
    assert_eq!(lines, vec!["foo/SubDir/b.txt"]);
}

#[test]
fn lf08a_read_only_probe() {
    let repo = setup_lf08a_rm_repo();
    let root = repo.path();
    let sub = root.join("fOo");

    let index_before = fs::read(root.join(".libra/index")).expect("read index before");
    let out = run_libra_command(&["rm", "-r", "--dry-run", ":(icase)subdir"], &sub);
    assert_cli_success(&out, "rm -r --dry-run :(icase)subdir");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("fOo/SubDir/a.txt") && stdout.contains("fOo/SubDir/Nested/c.txt"),
        "dry-run must report fOo/SubDir entries, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("foo/SubDir/b.txt"),
        "dry-run must not report foo/SubDir/b.txt outside literal cwd, got:\n{stdout}"
    );
    assert!(root.join("fOo/SubDir/a.txt").exists());
    assert!(root.join("fOo/SubDir/Nested/c.txt").exists());
    assert!(root.join("foo/SubDir/b.txt").exists());
    let index_after = fs::read(root.join(".libra/index")).expect("read index after");
    assert_eq!(
        index_before, index_after,
        "rm --dry-run must not mutate index bytes"
    );
}

/// Codex Round 6 P1: `rm --pathspec-from-file` must bound both file and stdin
/// inputs to 16 MiB and fail closed (`LBR-IO-001`, exit 128) without mutating
/// the index or working tree.
#[test]
fn rm_pathspec_from_file_enforces_size_limit_for_file_and_stdin() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let index_before = fs::read(root.join(".libra/index")).expect("read index before");

    // 1. Oversized file (> 16 MiB) fails closed before any mutation.
    let big_dir = tempdir().expect("big pathspec dir");
    let big_file = big_dir.path().join("huge.list");
    fs::write(&big_file, vec![b'a'; 16 * 1024 * 1024 + 1]).expect("write oversized file");
    let file_out = run_libra_command(
        &[
            "rm",
            "--pathspec-from-file",
            big_file.to_str().expect("utf8 path"),
        ],
        root,
    );
    assert_eq!(
        file_out.status.code(),
        Some(128),
        "oversized --pathspec-from-file must exit 128: {}",
        String::from_utf8_lossy(&file_out.stderr)
    );
    let file_stderr = String::from_utf8_lossy(&file_out.stderr);
    assert!(
        file_stderr.contains("LBR-IO-001") && file_stderr.contains("exceeds"),
        "expected LBR-IO-001 size-limit diagnostic for file: {file_stderr}"
    );
    assert_eq!(fs::read(root.join("tracked.txt")).unwrap(), b"tracked\n");
    assert_eq!(
        fs::read(root.join(".libra/index")).expect("read index after file err"),
        index_before
    );

    // 2. Unending stdin stream (`/dev/zero`) fails closed promptly without OOM.
    #[cfg(unix)]
    {
        let dev_zero = fs::File::open("/dev/zero").expect("open /dev/zero");
        let stdin_out = super::base_libra_command(&["rm", "--pathspec-from-file=-"], root)
            .stdin(std::process::Stdio::from(dev_zero))
            .output()
            .expect("run rm --pathspec-from-file=- with /dev/zero");
        assert_eq!(
            stdin_out.status.code(),
            Some(128),
            "unbounded stdin --pathspec-from-file=- must exit 128: {}",
            String::from_utf8_lossy(&stdin_out.stderr)
        );
        let stdin_stderr = String::from_utf8_lossy(&stdin_out.stderr);
        assert!(
            stdin_stderr.contains("LBR-IO-001") && stdin_stderr.contains("exceeds"),
            "expected LBR-IO-001 size-limit diagnostic for stdin: {stdin_stderr}"
        );
        assert_eq!(fs::read(root.join("tracked.txt")).unwrap(), b"tracked\n");
        assert_eq!(
            fs::read(root.join(".libra/index")).expect("read index after stdin err"),
            index_before
        );
    }
}

/// DFP-20 (#853 / t4013#216): `rm -f <file>` succeeds when a tracked file has
/// been replaced on disk by a directory (without requiring `-r` and without
/// failing on `EISDIR`), while genuine recursive directory removal (`rm dir`
/// where tracked paths exist under `dir/`) still fails without `-r`.
#[test]
fn dfp20_rm_force_tracked_file_replaced_by_directory() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "RM Tester"], root),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "rm@example.com"], root),
        "user.email",
    );

    fs::write(root.join("file2"), "tracked file2\n").expect("write file2");
    fs::write(root.join("file3"), "tracked file3\n").expect("write file3");
    fs::create_dir_all(root.join("dir")).expect("mkdir dir");
    fs::write(root.join("dir/child.txt"), "child\n").expect("write dir/child.txt");
    assert_cli_success(
        &run_libra_command(&["add", "file2", "file3", "dir/child.txt"], root),
        "add tracked files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit init",
    );

    // AC1: Tracked file `file2` replaced on disk by an empty directory.
    fs::remove_file(root.join("file2")).expect("rm file2");
    fs::create_dir(root.join("file2")).expect("mkdir file2");
    let rm_empty_dir = run_libra_command(&["rm", "-f", "file2"], root);
    assert_cli_success(&rm_empty_dir, "rm -f file2 replaced by empty dir");
    assert!(
        !root.join("file2").exists(),
        "empty replacement dir file2 should be cleaned up"
    );

    // Tracked file `file3` replaced on disk by a non-empty directory: index
    // entry is dropped cleanly while untracked directory contents stay intact.
    fs::remove_file(root.join("file3")).expect("rm file3");
    fs::create_dir(root.join("file3")).expect("mkdir file3");
    fs::write(root.join("file3/keep.txt"), "keep\n").expect("write file3/keep.txt");
    let rm_nonempty_dir = run_libra_command(&["rm", "-f", "file3"], root);
    assert_cli_success(&rm_nonempty_dir, "rm -f file3 replaced by non-empty dir");
    assert!(
        root.join("file3/keep.txt").exists(),
        "non-empty replacement dir contents must not be destroyed"
    );

    let ls_after = run_libra_command(&["ls-files"], root);
    assert_cli_success(&ls_after, "ls-files after rm -f");
    let tracked = String::from_utf8_lossy(&ls_after.stdout);
    assert!(
        !tracked.lines().any(|l| l == "file2" || l == "file3"),
        "file2 and file3 must be removed from index, got:\n{tracked}"
    );
    assert!(
        tracked.lines().any(|l| l == "dir/child.txt"),
        "dir/child.txt must remain tracked, got:\n{tracked}"
    );

    // AC2: Genuine recursive directory removal without `-r` must still fail.
    let rm_dir_no_r = run_libra_command(&["rm", "dir"], root);
    assert!(
        !rm_dir_no_r.status.success(),
        "rm dir without -r must fail when tracked files live under dir/"
    );
    let stderr = String::from_utf8_lossy(&rm_dir_no_r.stderr);
    assert!(
        stderr.contains("not removing 'dir' recursively without -r"),
        "expected recursive refusal diagnostic, got:\n{stderr}"
    );
}

/// CSR2-01 AC4 (#551 / `t3602` TC-2671..2674): `libra rm` refuses out-of-cone
/// `skip-worktree` paths without `--sparse`, supports mixed in-cone + out-of-cone
/// pathspecs, and allows removing sparse files and directories with `--sparse`.
#[test]
fn csr2_01_rm_sparse_semantics() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("in_cone")).expect("mkdir in_cone");
    fs::create_dir_all(p.join("out_cone/sub")).expect("mkdir out_cone/sub");
    fs::write(p.join("in_cone/a.txt"), "in-a\n").expect("write in a");
    fs::write(p.join("out_cone/x.txt"), "out-x\n").expect("write out x");
    fs::write(p.join("out_cone/sub/y.txt"), "out-y\n").expect("write out y");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], p),
        "core.sparseCheckout=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckoutCone", "true"], p),
        "core.sparseCheckoutCone=true",
    );
    fs::create_dir_all(p.join(".libra/info")).expect("mkdir .libra/info");
    fs::write(
        p.join(".libra/info/sparse-checkout"),
        "/*\n!/*/\n/in_cone/\n",
    )
    .expect("write sparse-checkout rules");
    for sp in ["out_cone/x.txt", "out_cone/sub/y.txt"] {
        assert_cli_success(
            &run_libra_command(&["update-index", "--skip-worktree", sp], p),
            "mark skip-worktree",
        );
    }
    fs::remove_dir_all(p.join("out_cone")).expect("prune out_cone");

    // 1. Plain `rm out_cone/x.txt` fails with exit 1 + sparse advisory; index entry survives.
    let refuse = run_libra_command(&["rm", "out_cone/x.txt"], p);
    assert_eq!(
        refuse.status.code(),
        Some(1),
        "rm out-of-cone without --sparse must exit 1; stderr={}",
        String::from_utf8_lossy(&refuse.stderr)
    );
    let stderr = String::from_utf8_lossy(&refuse.stderr);
    assert!(
        stderr.contains("outside of your sparse-checkout definition")
            && stderr.contains("--sparse"),
        "expected sparse advisory, got:\n{stderr}"
    );
    assert!(super::skip_worktree_set(p, "out_cone/x.txt"));

    // 2. Mixed `rm in_cone/a.txt out_cone/x.txt`: removes in_cone/a.txt, refuses out_cone/x.txt (exit 1).
    let mixed = run_libra_command(&["rm", "in_cone/a.txt", "out_cone/x.txt"], p);
    assert_eq!(mixed.status.code(), Some(1), "mixed rm must exit 1");
    assert!(!p.join("in_cone/a.txt").exists(), "in-cone file removed");
    assert!(
        super::skip_worktree_set(p, "out_cone/x.txt"),
        "out-of-cone entry preserved on mixed rm"
    );

    // 3. `rm --sparse out_cone/x.txt` removes the skip-worktree index entry cleanly.
    assert_cli_success(
        &run_libra_command(&["rm", "--sparse", "out_cone/x.txt"], p),
        "rm --sparse out_cone/x.txt",
    );
    let ls1 = String::from_utf8_lossy(&run_libra_command(&["ls-files"], p).stdout).to_string();
    assert!(!ls1.lines().any(|l| l == "out_cone/x.txt"));
    assert!(ls1.lines().any(|l| l == "out_cone/sub/y.txt"));

    // 4. `rm -r --sparse out_cone` removes remaining sparse directory entries.
    assert_cli_success(
        &run_libra_command(&["rm", "-r", "--sparse", "out_cone"], p),
        "rm -r --sparse out_cone",
    );
    let ls2 = String::from_utf8_lossy(&run_libra_command(&["ls-files"], p).stdout).to_string();
    assert!(
        ls2.trim().is_empty(),
        "expected empty index after removing all entries, got:\n{ls2}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn rm_sparse_refuses_symlink_or_junction_ancestor_even_with_force() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("in_cone")).expect("mkdir in_cone");
    fs::create_dir_all(p.join("out_cone/sub")).expect("mkdir out_cone/sub");
    fs::write(p.join("in_cone/keep.txt"), "keep\n").expect("write keep");
    fs::write(p.join("out_cone/sub/target.txt"), "tracked\n").expect("write target");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "set", "in_cone"], p),
        "sparse-checkout set in_cone",
    );

    // Replace `out_cone` with a symlink (Unix) or directory junction (Windows)
    // pointing to an external directory holding `sub/target.txt`.
    let outside = tempdir().expect("outside dir");
    fs::create_dir_all(outside.path().join("sub")).expect("mkdir outside/sub");
    let external_file = outside.path().join("sub/target.txt");
    fs::write(&external_file, "do-not-delete\n").expect("write external file");
    if p.join("out_cone").exists() {
        fs::remove_dir_all(p.join("out_cone")).expect("remove out_cone");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), p.join("out_cone"))
        .expect("symlink out_cone -> outside");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &p.join("out_cone").to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .status()
            .expect("spawn mklink /J");
        assert!(status.success(), "mklink /J failed: {status}");
    }

    for args in [
        &["rm", "--sparse", "out_cone/sub/target.txt"][..],
        &["rm", "-f", "--sparse", "out_cone/sub/target.txt"][..],
    ] {
        let out = run_libra_command(args, p);
        assert!(
            !out.status.success(),
            "{args:?} across symlinked ancestor must fail closed; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("beyond a symbolic link"),
            "expected symlink refusal for {args:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(&external_file).expect("external file must survive"),
            "do-not-delete\n"
        );
        assert!(
            super::skip_worktree_set(p, "out_cone/sub/target.txt"),
            "index entry must remain intact when rm fails closed"
        );
    }
}
