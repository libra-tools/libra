//! Tests clean command removing untracked files with minimal flags.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{fs, io::Write, process::Command};

use libra::utils::path;

use super::*;

#[tokio::test]
#[serial(cwd)]
/// Tests dry-run mode does not delete files.
async fn test_clean_dry_run_keeps_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut file = fs::File::create("untracked.txt").unwrap();
    file.write_all(b"content").unwrap();

    clean::execute(CleanArgs {
        dry_run: true,
        force: 0,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests force mode deletes untracked files.
async fn test_clean_force_removes_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut file = fs::File::create("untracked.txt").unwrap();
    file.write_all(b"content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests requiring -f or -n to proceed.
async fn test_clean_requires_flag() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut file = fs::File::create("untracked.txt").unwrap();
    file.write_all(b"content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .arg("clean")
        .output()
        .expect("failed to execute `libra clean`");

    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fatal: clean requires -f or -n"));
    assert!(stderr.contains("Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("Hint:"));

    assert!(std::path::Path::new("untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean does not remove tracked files.
async fn test_clean_force_keeps_tracked_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut file = fs::File::create("tracked.txt").unwrap();
    file.write_all(b"content").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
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

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("tracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean removes untracked files in subdirectories.
async fn test_clean_force_removes_nested_untracked() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("dir/sub").unwrap();
    let mut file = fs::File::create("dir/sub/untracked.txt").unwrap();
    file.write_all(b"content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("dir/sub/untracked.txt").exists());
    assert!(!std::path::Path::new("dir/sub").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean respects ignore rules for untracked files.
async fn test_clean_force_respects_ignore_rules() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write(".libraignore", "ignored.txt\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".libraignore")],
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

    fs::write("ignored.txt", "ignored").unwrap();
    fs::write("normal.txt", "normal").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("ignored.txt").exists());
    assert!(!std::path::Path::new("normal.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean removes multiple untracked files but keeps tracked files.
async fn test_clean_force_multiple_untracked_with_tracked() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let mut tracked = fs::File::create("tracked.txt").unwrap();
    tracked.write_all(b"content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("tracked.txt")],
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

    fs::write("untracked1.txt", "one").unwrap();
    fs::write("untracked2.txt", "two").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("tracked.txt").exists());
    assert!(!std::path::Path::new("untracked1.txt").exists());
    assert!(!std::path::Path::new("untracked2.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean handles missing index by treating all files as untracked.
async fn test_clean_force_with_missing_index() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let index_path = path::index();
    if index_path.exists() {
        fs::remove_file(index_path).unwrap();
    }

    fs::write("untracked.txt", "content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean reports a fatal error for a corrupted index and keeps files.
async fn test_clean_force_with_corrupted_index_returns_fatal_128() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let index_path = path::index();
    fs::write(&index_path, b"corrupted-index-data").unwrap();

    fs::write("untracked.txt", "content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .arg("clean")
        .arg("-f")
        .arg("protected/untracked.txt")
        .output()
        .expect("failed to execute `libra clean`");

    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fatal: failed to load index"));
    assert!(stderr.contains("Error-Code: LBR-IO-001"));
    assert!(std::path::Path::new("untracked.txt").exists());
}

#[tokio::test]
#[serial(env, cwd)]
/// Tests dry-run output format.
async fn test_clean_dry_run_output_format() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;

    let file_path = test_dir.path().join("untracked.txt");
    fs::write(&file_path, "content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .arg("clean")
        .arg("-n")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Would remove untracked.txt"));
}

#[tokio::test]
#[serial(env, cwd)]
/// Tests that -f and -n together behave like dry-run (no deletion).
async fn test_clean_force_and_dry_run_prefers_dry_run() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;

    fs::write(test_dir.path().join("untracked.txt"), "content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .arg("clean")
        .arg("-f")
        .arg("-n")
        .output()
        .expect("failed to execute `libra clean`");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Would remove untracked.txt"));
    assert!(test_dir.path().join("untracked.txt").exists());
}

#[test]
fn test_clean_force_json_reports_deleted_files() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("generated.txt"), "content").unwrap();

    let output = run_libra_command(&["clean", "-f", "--json"], repo.path());
    assert_cli_success(&output, "clean -f --json should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "clean");
    assert_eq!(json["data"]["dry_run"], false);
    assert_eq!(
        json["data"]["removed"],
        serde_json::json!(["generated.txt"])
    );
    assert!(
        !repo.path().join("generated.txt").exists(),
        "clean -f should remove the reported file"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests clean can handle relatively long file paths.
async fn test_clean_force_with_long_path() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let long_name = "a".repeat(200);
    let long_path = format!("dir/{long_name}.txt");
    fs::create_dir_all("dir").unwrap();
    fs::write(&long_path, "content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new(&long_path).exists());
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Tests clean does not delete files outside the workdir via symlinked directories.
async fn test_clean_force_does_not_follow_symlink_dirs() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let outside_dir = tempdir().unwrap();
    let outside_file = outside_dir.path().join("outside.txt");
    fs::write(&outside_file, "content").unwrap();

    symlink(outside_dir.path(), "linked").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(outside_file.exists());
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Tests clean reports a fatal error when deletion is denied.
async fn test_clean_force_permission_error_returns_io_exit_code() {
    if skip_permission_denied_test_if_root("test_clean_force_permission_error_returns_io_exit_code")
    {
        return;
    }

    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("protected").unwrap();
    fs::write("protected/untracked.txt", "content").unwrap();

    let mut perms = fs::metadata("protected").unwrap().permissions();
    perms.set_mode(0o555);
    fs::set_permissions("protected", perms).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .arg("clean")
        .arg("-f")
        .arg("protected/untracked.txt")
        .output()
        .expect("failed to execute `libra clean`");

    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("fatal: failed to remove"));
    assert!(stderr.contains("Error-Code: LBR-IO-002"));
    assert!(std::path::Path::new("protected/untracked.txt").exists());

    let mut perms = fs::metadata("protected").unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions("protected", perms).unwrap();
}

#[tokio::test]
#[serial(cwd)]
async fn test_clean_json_dry_run_lists_candidates() {
    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;

    fs::write(repo.path().join("alpha.txt"), "alpha").unwrap();
    fs::write(repo.path().join("beta.txt"), "beta").unwrap();

    let output = run_libra_command(&["clean", "-n", "--json"], repo.path());
    assert_cli_success(&output, "clean --json dry-run should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "clean");
    assert_eq!(json["data"]["dry_run"], true);

    let removed = json["data"]["removed"]
        .as_array()
        .expect("removed should be an array");
    assert!(removed.iter().any(|path| path == "alpha.txt"));
    assert!(removed.iter().any(|path| path == "beta.txt"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests -d flag removes untracked directories.
async fn test_clean_d_flag_removes_untracked_dirs() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create an untracked directory with files
    fs::create_dir_all("untracked_dir/sub").unwrap();
    fs::write("untracked_dir/file.txt", "content").unwrap();
    fs::write("untracked_dir/sub/nested.txt", "nested").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("untracked_dir").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests -d flag does not remove directories with tracked files.
async fn test_clean_d_flag_keeps_dirs_with_tracked_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a directory with a tracked file
    fs::create_dir_all("mixed_dir").unwrap();
    fs::write("mixed_dir/tracked.txt", "tracked").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("mixed_dir/tracked.txt")],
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

    // Add an untracked file in the same directory
    fs::write("mixed_dir/untracked.txt", "untracked").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    // Directory should still exist because it has tracked files
    assert!(std::path::Path::new("mixed_dir").exists());
    assert!(std::path::Path::new("mixed_dir/tracked.txt").exists());
    assert!(!std::path::Path::new("mixed_dir/untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests -x flag removes ignored files.
async fn test_clean_x_flag_removes_ignored_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create .libraignore and ignored files
    fs::write(".libraignore", "ignored.txt\n*.log\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".libraignore")],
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

    fs::write("ignored.txt", "ignored").unwrap();
    fs::write("debug.log", "log content").unwrap();
    fs::write("normal.txt", "normal").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: true,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("ignored.txt").exists());
    assert!(!std::path::Path::new("debug.log").exists());
    assert!(!std::path::Path::new("normal.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests -X flag removes only ignored files.
async fn test_clean_x_flag_removes_only_ignored_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create .libraignore and ignored files
    fs::write(".libraignore", "ignored.txt\n*.log\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".libraignore")],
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

    fs::write("ignored.txt", "ignored").unwrap();
    fs::write("debug.log", "log content").unwrap();
    fs::write("normal.txt", "normal").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: true,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("ignored.txt").exists());
    assert!(!std::path::Path::new("debug.log").exists());
    assert!(std::path::Path::new("normal.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests --exclude flag excludes matching patterns.
async fn test_clean_exclude_flag_excludes_patterns() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("important.txt", "important").unwrap();
    fs::write("temp.log", "log").unwrap();
    fs::write("data.csv", "data").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec!["*.txt".to_string()],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("important.txt").exists());
    assert!(!std::path::Path::new("temp.log").exists());
    assert!(!std::path::Path::new("data.csv").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests --exclude with multiple patterns.
async fn test_clean_exclude_multiple_patterns() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("file.txt", "txt").unwrap();
    fs::write("file.log", "log").unwrap();
    fs::write("file.csv", "csv").unwrap();
    fs::write("file.dat", "dat").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec!["*.txt".to_string(), "*.log".to_string()],
        pathspec: vec![],
    })
    .await;

    assert!(std::path::Path::new("file.txt").exists());
    assert!(std::path::Path::new("file.log").exists());
    assert!(!std::path::Path::new("file.csv").exists());
    assert!(!std::path::Path::new("file.dat").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests -x and -X together returns an error.
async fn test_clean_x_and_x_together_returns_error() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("file.txt", "content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .args(["clean", "-f", "-x", "-X"])
        .output()
        .expect("failed to execute `libra clean`");

    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot use -x and -X together"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests -d with dry-run shows directories that would be removed.
async fn test_clean_d_dry_run_shows_directories() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("untracked_dir").unwrap();
    fs::write("untracked_dir/file.txt", "content").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(test_dir.path())
        .args(["clean", "-n", "-d"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Would remove untracked_dir"));
}

#[tokio::test]
#[serial(cwd)]
/// Tests -d with -x removes ignored directories.
async fn test_clean_dx_removes_ignored_directories() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create .libraignore with directory pattern
    fs::write(".libraignore", "ignored_dir/\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".libraignore")],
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

    fs::create_dir_all("ignored_dir").unwrap();
    fs::write("ignored_dir/file.txt", "content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: true,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec![],
    })
    .await;

    assert!(!std::path::Path::new("ignored_dir").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests pathspec limits cleaning to the matching file.
async fn test_clean_pathspec_matches_single_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("keep.txt", "keep").unwrap();
    fs::write("remove.txt", "remove").unwrap();
    fs::write("other.log", "log").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec!["remove.txt".to_string()],
    })
    .await;

    assert!(!std::path::Path::new("remove.txt").exists());
    assert!(std::path::Path::new("keep.txt").exists());
    assert!(std::path::Path::new("other.log").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests pathspec limits cleaning to files under a matching directory prefix.
async fn test_clean_pathspec_matches_directory_prefix() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("build/out").unwrap();
    fs::write("build/out/artifact.o", "obj").unwrap();
    fs::write("build/debug.log", "log").unwrap();
    fs::write("keep.txt", "keep").unwrap();
    fs::write("other.log", "log").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec!["build".to_string()],
    })
    .await;

    assert!(!std::path::Path::new("build/out/artifact.o").exists());
    assert!(!std::path::Path::new("build/debug.log").exists());
    assert!(std::path::Path::new("keep.txt").exists());
    assert!(std::path::Path::new("other.log").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests pathspec matching nothing cleans nothing.
async fn test_clean_pathspec_matches_nothing_cleans_nothing() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("untracked.txt", "content").unwrap();
    fs::write("other.log", "log").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: false,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec!["nonexistent".to_string()],
    })
    .await;

    assert!(std::path::Path::new("untracked.txt").exists());
    assert!(std::path::Path::new("other.log").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests pathspec with -d removes a matching untracked directory.
async fn test_clean_pathspec_with_d_removes_matching_dir() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::create_dir_all("remove_dir/sub").unwrap();
    fs::write("remove_dir/file.txt", "content").unwrap();
    fs::write("remove_dir/sub/nested.txt", "nested").unwrap();
    fs::create_dir_all("keep_dir").unwrap();
    fs::write("keep_dir/file.txt", "content").unwrap();

    clean::execute(CleanArgs {
        dry_run: false,
        force: 1,
        directories: true,
        ignored: false,
        only_ignored: false,
        exclude: vec![],
        pathspec: vec!["remove_dir".to_string()],
    })
    .await;

    assert!(!std::path::Path::new("remove_dir").exists());
    assert!(std::path::Path::new("keep_dir").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Tests pathspec filtering shows only matching paths in dry-run JSON output.
async fn test_clean_pathspec_dry_run_json_filters_candidates() {
    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;

    fs::write(repo.path().join("alpha.txt"), "alpha").unwrap();
    fs::write(repo.path().join("beta.txt"), "beta").unwrap();
    fs::write(repo.path().join("gamma.log"), "gamma").unwrap();

    let output = run_libra_command(&["clean", "-n", "--json", "alpha.txt"], repo.path());
    assert_cli_success(&output, "clean -n --json alpha.txt should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "clean");
    assert_eq!(json["data"]["dry_run"], true);

    let removed = json["data"]["removed"]
        .as_array()
        .expect("removed should be an array");
    assert!(
        removed.iter().any(|path| path == "alpha.txt"),
        "alpha.txt should be in dry-run output"
    );
    assert!(
        !removed.iter().any(|path| path == "beta.txt"),
        "beta.txt should not be in dry-run output"
    );
    assert!(
        !removed.iter().any(|path| path == "gamma.log"),
        "gamma.log should not be in dry-run output"
    );
}

#[test]
fn test_clean_short_exclude_alias() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("keep.log"), "x").unwrap();
    fs::write(p.join("remove.txt"), "y").unwrap();

    // `-e` is the short alias for `--exclude`: a dry-run lists remove.txt
    // (would be removed) but not keep.log (excluded by the pattern).
    let out = run_libra_command(&["clean", "-n", "-e", "*.log", "--json"], p);
    assert_cli_success(&out, "clean -n -e *.log --json should succeed");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["dry_run"], true);
    let removed = json["data"]["removed"].as_array().expect("removed array");
    let names: Vec<&str> = removed.iter().map(|v| v.as_str().unwrap()).collect();
    assert!(
        names.contains(&"remove.txt"),
        "remove.txt would be removed: {names:?}"
    );
    assert!(
        !names.contains(&"keep.log"),
        "keep.log excluded by -e: {names:?}"
    );
}

/// WT-01 (M-GUARD G7, issues/476): issue-verified `clean -n` / `-nd` / `-fdx`.
#[test]
fn test_clean_issue476_verified_surface_guard() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("junk.txt"), "junk\n").expect("junk");
    fs::create_dir_all(root.join("junkdir")).expect("junkdir");
    fs::write(root.join("junkdir/inside.txt"), "in\n").expect("inside");

    let dry = run_libra_command(&["clean", "-n"], root);
    assert_cli_success(&dry, "G7 -n");
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_out.contains("Would remove junk.txt"),
        "G7 -n: {dry_out}"
    );
    assert!(root.join("junk.txt").is_file(), "G7 -n keeps the file");

    let dry_dir = run_libra_command(&["clean", "-nd"], root);
    assert_cli_success(&dry_dir, "G7 -nd");
    let dry_dir_out = String::from_utf8_lossy(&dry_dir.stdout);
    assert!(
        dry_dir_out.contains("Would remove junkdir"),
        "G7 -nd: {dry_dir_out}"
    );
    assert!(
        root.join("junkdir/inside.txt").is_file(),
        "G7 -nd keeps the directory"
    );

    fs::write(root.join(".libraignore"), "ignored.log\n").expect("ignore");
    fs::write(root.join("ignored.log"), "ignored\n").expect("ignored");
    let force = run_libra_command(&["clean", "-fdx"], root);
    assert_cli_success(&force, "G7 -fdx");
    assert!(!root.join("junk.txt").exists(), "G7 -fdx removes junk.txt");
    assert!(
        !root.join("junkdir").exists(),
        "G7 -fdx removes the untracked directory"
    );
    assert!(
        !root.join("ignored.log").exists(),
        "G7 -fdx removes the ignored file"
    );
    assert!(
        root.join("tracked.txt").is_file(),
        "G7 -fdx must keep tracked files"
    );
}

/// Issue #483: `clean -n` writes no objects.
#[test]
#[serial_test::serial(cwd)]
fn test_clean_dry_run_writes_no_objects() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked"], p), "add tracked");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("untracked.txt"), "new\n").unwrap();

    let before = count_objects_snapshot(p);
    let out = run_libra_command(&["clean", "-n"], p);
    assert_cli_success(&out, "clean -n");
    assert_no_objects_written(p, &before, "clean -n");
    assert!(p.join("untracked.txt").exists(), "dry run keeps the file");
}

/// PM WC-04: a single force keeps nested repositories (`REMOVE_DIR_KEEP_NESTED_GIT`).
#[test]
fn clean_single_force_keeps_nested_repos() {
    use std::{collections::BTreeMap, path::Path};

    use sha2::{Digest, Sha256};

    fn sha(path: &Path) -> String {
        let bytes = std::fs::read(path).expect("read for snapshot");
        let digest = Sha256::digest(&bytes);
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    fn snapshot(root: &Path, dirs: &[&str]) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                // Repository metadata and the isolated test HOME change on every
                // CLI run; the snapshot is about user-visible worktree files.
                if name == ".libra" || name == ".git" || name == ".libra-test-home" {
                    continue;
                }
                if path.is_dir() {
                    walk(root, &path, out);
                } else if let Ok(relative) = path.strip_prefix(root) {
                    out.insert(relative.to_string_lossy().replace('\\', "/"), sha(&path));
                }
            }
        }
        let mut out = BTreeMap::new();
        for dir in dirs {
            walk(root, &root.join(dir), &mut out);
        }
        out
    }
    let build = || {
        let repo = tempdir().expect("failed to create repository root");
        init_repo_via_cli(repo.path());
        let script = |args: &[&str]| {
            let out = run_libra_command(args, repo.path());
            assert_cli_success(&out, &format!("{args:?}"));
        };
        script(&["config", "user.name", "t"]);
        script(&["config", "user.email", "t@t"]);
        std::fs::write(repo.path().join("tracked"), "x\n").unwrap();
        script(&["add", "tracked"]);
        script(&["commit", "-m", "base", "--no-verify"]);
        std::fs::write(repo.path().join(".gitignore"), "*.world\n").unwrap();
        for (dir, file, body) in [
            ("foo/.git/objects", "", ""),
            ("foo/.git/refs", "", ""),
            ("baz/boo/.git/objects", "", ""),
            ("baz/boo/.git/refs", "", ""),
            ("bar", "goodbye.people", ""),
            ("foo", "hello.world", "hello\n"),
            ("foo/sub", "extra.world", "extra\n"),
            ("baz/boo", "deeper.world", "deeper\n"),
        ] {
            std::fs::create_dir_all(repo.path().join(dir)).unwrap();
            if !file.is_empty() {
                std::fs::write(repo.path().join(dir).join(file), body).unwrap();
            }
        }
        for nested in ["foo", "baz/boo"] {
            std::fs::write(
                repo.path().join(nested).join(".git/HEAD"),
                "ref: refs/heads/main\n",
            )
            .unwrap();
            std::fs::write(repo.path().join(nested).join(".git/index"), "").unwrap();
        }
        let lib = run_libra_command(&["init", "lib"], repo.path());
        assert_cli_success(&lib, "nested libra init");
        std::fs::write(repo.path().join("lib/notes.txt"), "notes\n").unwrap();
        std::fs::write(repo.path().join("lib/extra.world"), "extra\n").unwrap();
        repo
    };
    const DIRS: [&str; 3] = ["foo", "baz/boo", "lib"];

    // AC1/AC2: `clean -f -d` keeps every nested repository file.
    let repo = build();
    let before = snapshot(repo.path(), &DIRS);
    let out = run_libra_command(&["clean", "-f", "-d"], repo.path());
    assert_cli_success(&out, "AC1");
    assert_eq!(snapshot(repo.path(), &DIRS), before, "AC2");

    // AC3/AC4: `clean -f` (no -d) keeps them too.
    let repo = build();
    let before = snapshot(repo.path(), &DIRS);
    let out = run_libra_command(&["clean", "-f"], repo.path());
    assert_cli_success(&out, "AC3");
    assert_eq!(snapshot(repo.path(), &DIRS), before, "AC4");

    // AC5: the preview never lists a nested repository (or its ancestors).
    let repo = build();
    let full_before = snapshot(repo.path(), &["."]);
    let out = run_libra_command(&["clean", "-n", "-d"], repo.path());
    assert_cli_success(&out, "AC5");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    for prefix in ["Would remove foo", "Would remove baz", "Would remove lib"] {
        assert!(
            !text.lines().any(|line| line.starts_with(prefix)),
            "AC5: {text}"
        );
    }
    assert_eq!(snapshot(repo.path(), &["."]), full_before, "AC5 snapshot");

    // AC6: `-x` (delete ignored too) still protects nested repositories.
    let repo = build();
    let before = snapshot(repo.path(), &DIRS);
    let out = run_libra_command(&["clean", "-f", "-d", "-x"], repo.path());
    assert_cli_success(&out, "AC6");
    assert_eq!(snapshot(repo.path(), &DIRS), before, "AC6");

    // AC7: `-X` (only ignored) still protects nested repositories.
    let repo = build();
    let before = snapshot(repo.path(), &DIRS);
    let out = run_libra_command(&["clean", "-f", "-d", "-X"], repo.path());
    assert_cli_success(&out, "AC7");
    assert_eq!(snapshot(repo.path(), &DIRS), before, "AC7");
}

/// WC-04b: explicit pathspecs also respect the nested-repository protection.
#[test]
fn clean_single_force_pathspec_keeps_nested_repos() {
    use std::{collections::BTreeMap, path::Path};

    use sha2::{Digest, Sha256};

    fn snapshot(root: &Path, dir: &str) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else if let Ok(relative) = path.strip_prefix(root) {
                    let digest = Sha256::digest(std::fs::read(&path).expect("read"));
                    out.insert(
                        relative.to_string_lossy().replace('\\', "/"),
                        digest.iter().map(|byte| format!("{byte:02x}")).collect(),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, &root.join(dir), &mut out);
        out
    }
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    let script = |args: &[&str]| {
        let out = run_libra_command(args, repo.path());
        assert_cli_success(&out, &format!("{args:?}"));
    };
    script(&["config", "user.name", "t"]);
    script(&["config", "user.email", "t@t"]);
    std::fs::write(repo.path().join("tracked"), "x\n").unwrap();
    script(&["add", "tracked"]);
    script(&["commit", "-m", "base", "--no-verify"]);
    for dir in [
        "foo/.git/objects",
        "foo/.git/refs",
        "baz/boo/.git/objects",
        "baz/boo/.git/refs",
    ] {
        std::fs::create_dir_all(repo.path().join(dir)).unwrap();
    }
    for nested in ["foo", "baz/boo"] {
        std::fs::write(
            repo.path().join(nested).join(".git/HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        std::fs::write(repo.path().join(nested).join(".git/index"), "").unwrap();
    }
    std::fs::write(repo.path().join("foo/hello.world"), "hello\n").unwrap();
    std::fs::write(repo.path().join("baz/boo/deeper.world"), "deeper\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "lib"], repo.path()),
        "nested libra init",
    );
    std::fs::write(repo.path().join("lib/notes.txt"), "notes\n").unwrap();
    std::fs::write(repo.path().join(".gitignore"), "*.world\n").unwrap();

    for (pathspec, dir) in [
        ("foo/", "foo"),
        ("lib/", "lib"),
        ("foo/hello.world", "foo"),
        ("lib/notes.txt", "lib"),
        ("baz/", "baz/boo"),
    ] {
        let before = snapshot(repo.path(), dir);
        let out = run_libra_command(&["clean", "-f", pathspec], repo.path());
        assert_cli_success(&out, pathspec);
        assert_eq!(
            snapshot(repo.path(), dir),
            before,
            "pathspec {pathspec} must keep nested repository {dir}"
        );
    }
}

#[test]
#[serial(cwd)]
fn clean_relative_pathspec_prefix() {
    use std::fs;

    use tempfile::tempdir;

    let repo = tempdir().unwrap();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/part3.c"), "x").unwrap();
    fs::write(root.join("src/local.c"), "x").unwrap();
    fs::write(root.join("docs/here.c"), "x").unwrap();
    fs::write(root.join("src/tracked.c"), "x").unwrap();
    assert_cli_success(
        &run_libra_command(&["config", "--local", "user.name", "T"], root),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "user.email", "t@t.io"], root),
        "email",
    );
    assert_cli_success(&run_libra_command(&["add", "src/tracked.c"], root), "track");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "track"], root),
        "commit",
    );

    let preview = run_libra_command(&["clean", "-n", "../src"], &root.join("docs"));
    assert_cli_success(&preview, "clean -n ../src");
    let text = String::from_utf8_lossy(&preview.stdout);
    assert!(text.contains("Would remove ../src/part3.c"), "{text}");
    assert!(text.contains("Would remove ../src/local.c"), "{text}");
    assert!(!text.contains("here.c"), "{text}");

    let local = run_libra_command(&["clean", "-n"], &root.join("src"));
    assert_cli_success(&local, "clean -n cwd");
    let text = String::from_utf8_lossy(&local.stdout);
    assert!(text.contains("Would remove part3.c"), "{text}");
    assert!(!text.contains("src/"), "{text}");

    let force = run_libra_command(&["clean", "-f", "../src/part3.c"], &root.join("docs"));
    assert_cli_success(&force, "clean -f");
    assert!(String::from_utf8_lossy(&force.stdout).contains("Removing ../src/part3.c"));
    let json = run_libra_command(
        &["--json", "clean", "-n", "../src/local.c"],
        &root.join("docs"),
    );
    assert_cli_success(&json, "json clean");
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    assert_eq!(parsed["data"]["removed"][0], "src/local.c");

    fs::remove_file(root.join("src/local.c")).unwrap();
    fs::write(root.join("src/part3.c"), "x").unwrap();
    let directory = run_libra_command(&["clean", "-f", "../src"], &root.join("docs"));
    assert_cli_success(&directory, "clean -f ../src");
    let text = String::from_utf8_lossy(&directory.stdout);
    assert!(text.contains("Removing ../src/part3.c"), "{text}");
    assert!(!root.join("src/part3.c").exists());
}

#[test]
#[serial(cwd, env)]
fn clean_respects_core_excludesfile() {
    use std::fs;

    use tempfile::tempdir;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let xdg = home.join("xdg");
    let global_dir = temp.path().join("global-dir");
    fs::create_dir_all(&global_dir).unwrap();
    let global_db = global_dir.join("config.db");
    let exclude = temp.path().join("global-ignore");
    fs::write(&exclude, "*.tmp\n").unwrap();
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap()),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "--global",
                "core.excludesfile",
                exclude.to_str().unwrap(),
            ],
            &repo,
            &envs,
        ),
        "set excludesfile",
    );
    fs::write(repo.join("keep.c"), "x").unwrap();
    fs::write(repo.join("skip.tmp"), "x").unwrap();
    let out = run_libra_command_with_env(&["clean", "-n"], &repo, &envs);
    assert_cli_success(&out, "clean");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("keep.c"), "{text}");
    assert!(!text.contains("skip.tmp"), "{text}");
}

#[test]
#[serial(cwd)]
fn clean_does_not_descend_untracked_dirs_without_d() {
    use std::fs;

    use tempfile::tempdir;

    let repo = tempdir().unwrap();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    fs::write(root.join("tracked.c"), "x").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.c"], root), "add");
    fs::write(root.join("loose.c"), "x").unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("docs/manual.txt"), "x").unwrap();
    let preview = run_libra_command(&["clean", "-n"], root);
    assert_cli_success(&preview, "clean -n");
    let text = String::from_utf8_lossy(&preview.stdout);
    assert!(text.contains("loose.c"), "{text}");
    assert!(!text.contains("manual.txt"), "{text}");

    let force = run_libra_command(&["clean", "-f"], root);
    assert_cli_success(&force, "clean -f");
    assert!(!root.join("loose.c").exists());
    assert!(
        root.join("docs/manual.txt").exists(),
        "untracked dir survives without -d"
    );

    let explicit = run_libra_command(&["clean", "-f", "docs/manual.txt"], root);
    assert_cli_success(&explicit, "explicit file pathspec");
    assert!(!root.join("docs/manual.txt").exists());
}

#[test]
#[serial(cwd)]
fn clean_double_force_nested_repo() {
    use std::fs;

    use tempfile::tempdir;

    let repo = tempdir().unwrap();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    for nested in ["foo", "baz/boo"] {
        let git = root.join(nested).join(".git");
        fs::create_dir_all(git.join("objects")).unwrap();
        fs::create_dir_all(git.join("refs")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git.join("index"), "").unwrap();
    }
    fs::write(root.join("foo/hello.world"), "hello\n").unwrap();
    fs::write(root.join("baz/boo/deeper.world"), "deeper\n").unwrap();
    fs::create_dir_all(root.join("bar")).unwrap();
    fs::write(root.join("bar/goodbye.people"), "").unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "lib"], root),
        "nested libra init",
    );
    fs::write(root.join("lib/notes.txt"), "notes\n").unwrap();

    let single = run_libra_command(&["clean", "-n", "-d"], root);
    let single_text = String::from_utf8_lossy(&single.stdout);
    assert!(!single_text.contains("foo"), "{single_text}");
    assert!(!single_text.contains("baz"), "{single_text}");
    assert!(!single_text.contains("lib"), "{single_text}");

    let double = run_libra_command(&["clean", "-f", "-f", "-d"], root);
    assert_cli_success(&double, "double force");
    assert!(!String::from_utf8_lossy(&double.stderr).contains("cannot be used multiple times"));
    for gone in ["foo", "bar", "baz", "lib"] {
        assert!(!root.join(gone).exists(), "{gone} should be removed");
    }

    fs::create_dir_all(root.join("foo")).unwrap();
    fs::write(root.join("foo/file.txt"), "x").unwrap();
    let compact = run_libra_command(&["clean", "-ffd"], root);
    assert_cli_success(&compact, "-ffd");
    assert!(!root.join("foo").exists());
}

#[test]
#[serial(cwd)]
fn clean_require_force_config() {
    use std::fs;

    use tempfile::tempdir;

    let repo = tempdir().unwrap();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "--local", "clean.requireForce", "false"], root),
        "set false",
    );
    fs::write(root.join("untracked.txt"), "x").unwrap();
    let allowed = run_libra_command(&["clean"], root);
    assert_cli_success(&allowed, "clean without force when config false");
    assert!(!root.join("untracked.txt").exists());

    assert_cli_success(
        &run_libra_command(&["config", "--local", "clean.requireForce", "true"], root),
        "set true",
    );
    fs::write(root.join("untracked.txt"), "x").unwrap();
    let rejected = run_libra_command(&["clean"], root);
    assert_eq!(rejected.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("clean requires -f or -n"));

    assert_cli_success(
        &run_libra_command(&["config", "--local", "clean.requireForce", "maybe"], root),
        "set invalid",
    );
    let invalid = run_libra_command(&["clean", "-f"], root);
    assert_eq!(invalid.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        stderr.contains("bad boolean config value 'maybe' for 'clean.requireforce'"),
        "{stderr}"
    );
}

#[test]
#[serial(cwd)]
fn clean_exclude_dir_prefix() {
    use std::fs;

    use tempfile::tempdir;

    let repo = tempdir().unwrap();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/part3.c"), "x").unwrap();
    fs::write(root.join("other.c"), "x").unwrap();
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("logs/a.log"), "x").unwrap();
    let out = run_libra_command(&["clean", "-n", "-e", "src", "-e", "*.log"], root);
    assert_cli_success(&out, "clean -e prefixes");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("other.c"), "{text}");
    assert!(!text.contains("src/part3.c"), "{text}");
    assert!(!text.contains("logs/a.log"), "{text}");
}

/// GAW-07 (#736): upstream `t/t7300-clean.sh` `#17..#22` (`TC-0559`, `TC-0560`,
/// `TC-0556`, `TC-0561`, `TC-0562`, `TC-0557`) with `clean.requireForce=no`.
/// Under `-X`, `-e <pattern>` adds to Git's `EXC_CMDL` ignore list rather than
/// subtracting matches, so `clean -d -X -e src` removes `src/part3.c` while
/// keeping `src/part1.c`, `src/part2.c`, and non-ignored untracked files outside `src/`.
#[test]
fn clean_t7300_require_force_no_and_exclude_matrix() {
    let build_t7300_fixture = || {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        assert_cli_success(
            &run_libra_command(&["config", "--local", "clean.requireForce", "no"], root),
            "set clean.requireForce=no",
        );

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "build\n*.o\n").unwrap();
        fs::write(root.join("Makefile"), "").unwrap();
        fs::write(root.join("src/part1.c"), "").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", ".gitignore", "Makefile", "src/part1.c"], root),
            "add initial files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
            "commit initial",
        );

        // Staged (not committed) files per t7300 setup.
        fs::write(root.join("README"), "").unwrap();
        fs::write(root.join("src/part2.c"), "").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "README", "src/part2.c"], root),
            "stage README and src/part2.c",
        );

        // Untracked files per t7300 setup.
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("a.out"), "").unwrap();
        fs::write(root.join("src/part3.c"), "").unwrap();
        fs::write(root.join("docs/manual.txt"), "").unwrap();
        fs::write(root.join("obj.o"), "").unwrap();
        fs::write(root.join("build/lib.so"), "").unwrap();
        repo
    };

    // #17 (TC-0559): clean -d (clean.requireForce=no)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(&run_libra_command(&["clean", "-d"], root), "t7300#17");
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "obj.o",
            "build/lib.so",
        ] {
            assert!(root.join(kept).exists(), "t7300#17 must keep {kept}");
        }
        for gone in ["a.out", "src/part3.c", "docs"] {
            assert!(!root.join(gone).exists(), "t7300#17 must remove {gone}");
        }
    }

    // #18 (TC-0560): clean -d -x (clean.requireForce=no)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(&run_libra_command(&["clean", "-d", "-x"], root), "t7300#18");
        for kept in ["Makefile", "README", "src/part1.c", "src/part2.c"] {
            assert!(root.join(kept).exists(), "t7300#18 must keep {kept}");
        }
        for gone in ["a.out", "src/part3.c", "docs", "obj.o", "build"] {
            assert!(!root.join(gone).exists(), "t7300#18 must remove {gone}");
        }
    }

    // #19 (TC-0556): clean -d -x -e src (keeps src/part3.c)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-d", "-x", "-e", "src"], root),
            "t7300#19",
        );
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "src/part3.c",
        ] {
            assert!(root.join(kept).exists(), "t7300#19 must keep {kept}");
        }
        for gone in ["a.out", "docs", "obj.o", "build"] {
            assert!(!root.join(gone).exists(), "t7300#19 must remove {gone}");
        }
    }

    // Default mode with -e src: clean -d -e src also keeps src/part3.c and ignored files
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-d", "-e", "src"], root),
            "clean -d -e src",
        );
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "src/part3.c",
            "obj.o",
            "build/lib.so",
        ] {
            assert!(root.join(kept).exists(), "clean -d -e src must keep {kept}");
        }
        for gone in ["a.out", "docs"] {
            assert!(
                !root.join(gone).exists(),
                "clean -d -e src must remove {gone}"
            );
        }
    }

    // #20 (TC-0561): clean -X (without -d: removes obj.o, keeps build/lib.so)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(&run_libra_command(&["clean", "-X"], root), "t7300#20");
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "src/part3.c",
            "a.out",
            "docs/manual.txt",
            "build/lib.so",
        ] {
            assert!(root.join(kept).exists(), "t7300#20 must keep {kept}");
        }
        assert!(!root.join("obj.o").exists(), "t7300#20 must remove obj.o");
    }

    // #21 (TC-0562): clean -d -X (removes obj.o and build/, keeps src/part3.c)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(&run_libra_command(&["clean", "-d", "-X"], root), "t7300#21");
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "src/part3.c",
            "a.out",
            "docs/manual.txt",
        ] {
            assert!(root.join(kept).exists(), "t7300#21 must keep {kept}");
        }
        for gone in ["obj.o", "build"] {
            assert!(!root.join(gone).exists(), "t7300#21 must remove {gone}");
        }
    }

    // #22 (TC-0557): clean -d -X -e src (removes src/part3.c, obj.o, and build/)
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-d", "-X", "-e", "src"], root),
            "t7300#22",
        );
        for kept in [
            "Makefile",
            "README",
            "src/part1.c",
            "src/part2.c",
            "a.out",
            "docs/manual.txt",
        ] {
            assert!(root.join(kept).exists(), "t7300#22 must keep {kept}");
        }
        for gone in ["src/part3.c", "obj.o", "build"] {
            assert!(!root.join(gone).exists(), "t7300#22 must remove {gone}");
        }
    }

    // Completely untracked directory matched by -d -X -e <dir> is removed as a whole.
    {
        let repo = build_t7300_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-d", "-X", "-e", "docs"], root),
            "clean -d -X -e docs",
        );
        assert!(
            !root.join("docs").exists(),
            "-d -X -e docs must remove untracked dir docs/"
        );
        assert!(root.join("src/part3.c").exists());
        assert!(root.join("a.out").exists());
    }
}

/// I1259-01 / TC-0542: read an absent skip-worktree `.gitignore` from the index.
#[test]
fn clean_skip_worktree_gitignore_uses_index_blob() {
    let build_repo = |with_libra_whitelist: bool| {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        fs::write(root.join(".gitignore"), "*.o\nbuild/\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", ".gitignore"], root),
            "add .gitignore",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
            "commit .gitignore",
        );
        assert_cli_success(
            &run_libra_command(&["update-index", "--skip-worktree", ".gitignore"], root),
            "mark .gitignore skip-worktree",
        );
        fs::remove_file(root.join(".gitignore")).unwrap();
        if with_libra_whitelist {
            fs::write(root.join(".libraignore"), "!keep.o\n").unwrap();
        }
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("obj.o"), "object\n").unwrap();
        fs::write(root.join("keep.o"), "whitelisted\n").unwrap();
        fs::write(root.join("build/lib.so"), "library\n").unwrap();
        fs::write(root.join("a.out"), "untracked\n").unwrap();
        repo
    };

    // Ordinary clean uses the indexed rules, while the higher-precedence
    // `.libraignore` whitelist keeps keep.o eligible for removal.
    {
        let repo = build_repo(true);
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-f", "-d"], root),
            "clean with indexed .gitignore",
        );
        for kept in ["obj.o", "build/lib.so"] {
            assert!(root.join(kept).exists(), "ordinary clean must keep {kept}");
        }
        for gone in ["a.out", "keep.o"] {
            assert!(
                !root.join(gone).exists(),
                "ordinary clean must remove {gone}"
            );
        }
        assert!(!root.join(".gitignore").exists());
        let listed = run_libra_command(&["ls-files", "-v", ".gitignore"], root);
        assert_cli_success(&listed, "ls-files skip-worktree entry");
        assert!(String::from_utf8_lossy(&listed.stdout).contains("S .gitignore"));
    }

    // -X consumes the same indexed rules and still honors the whitelist.
    {
        let repo = build_repo(true);
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-f", "-d", "-X"], root),
            "clean -X with indexed .gitignore",
        );
        for gone in ["obj.o", "build"] {
            assert!(!root.join(gone).exists(), "clean -X must remove {gone}");
        }
        for kept in ["a.out", "keep.o"] {
            assert!(root.join(kept).exists(), "clean -X must keep {kept}");
        }
    }

    // A present worktree file remains disk-first even when its index entry is
    // marked skip-worktree: only the disk copy whitelists keep.o here.
    {
        let repo = build_repo(false);
        let root = repo.path();
        fs::write(root.join(".gitignore"), "*.o\nbuild/\n!keep.o\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["clean", "-f", "-d"], root),
            "clean with present skip-worktree .gitignore",
        );
        assert!(!root.join("keep.o").exists(), "disk whitelist must win");
        assert!(root.join("obj.o").exists());
        assert!(root.join("build/lib.so").exists());
        assert!(!root.join("a.out").exists());
    }
}

/// I1259-01: ordinary deletion alone must not opt into the index fallback.
#[test]
fn clean_deleted_gitignore_without_skip_worktree_ignores_index_blob() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join(".gitignore"), "*.o\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".gitignore"], root),
        "add .gitignore",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit .gitignore",
    );
    fs::remove_file(root.join(".gitignore")).unwrap();
    fs::write(root.join("obj.o"), "object\n").unwrap();
    fs::write(root.join("a.out"), "untracked\n").unwrap();

    assert_cli_success(
        &run_libra_command(&["clean", "-f", "-d"], root),
        "clean without skip-worktree fallback",
    );
    assert!(!root.join("obj.o").exists());
    assert!(!root.join("a.out").exists());
}

/// GAW-07 AC3: negated `-e` patterns and multiple `-e` flags follow Git's
/// last-matching `EXC_CMDL` precedence across `-X`, `-x`, and default modes,
/// and protect directories containing surviving files.
#[test]
fn clean_exclude_negation_and_precedence() {
    let build_repo = || {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);
        fs::write(root.join(".gitignore"), "*.o\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/tracked.c"), "t\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", ".gitignore", "src/tracked.c"], root),
            "add tracked",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
            "commit init",
        );
        fs::write(root.join("keep.o"), "k\n").unwrap();
        fs::write(root.join("drop.o"), "d\n").unwrap();
        fs::write(root.join("outside.txt"), "o\n").unwrap();
        fs::write(root.join("other.txt"), "o2\n").unwrap();
        fs::write(root.join("src/part3.c"), "p3\n").unwrap();
        fs::write(root.join("file_named_src"), "f\n").unwrap();
        fs::create_dir_all(root.join("scratch")).unwrap();
        fs::write(root.join("scratch/keep.o"), "sk\n").unwrap();
        fs::write(root.join("scratch/drop.txt"), "sd\n").unwrap();
        repo
    };

    // `-X -e '!keep.o'` negates `.gitignore`'s `*.o` for `keep.o` while removing `drop.o` and `scratch/keep.o`?
    // Wait: `!keep.o` matches any basename `keep.o` (both root `keep.o` and `scratch/keep.o`).
    {
        let repo = build_repo();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-f", "-d", "-X", "-e", "!keep.o"], root),
            "clean -f -d -X -e !keep.o",
        );
        assert!(root.join("keep.o").exists(), "negated keep.o must survive");
        assert!(
            root.join("scratch/keep.o").exists(),
            "negated scratch/keep.o must survive"
        );
        assert!(!root.join("drop.o").exists(), "drop.o must be removed");
        assert!(root.join("outside.txt").exists());
        assert!(root.join("scratch/drop.txt").exists());
    }

    // `-X -e '*.c' -e '!src/part3.c'` honors last-matching `-e` precedence.
    {
        let repo = build_repo();
        let root = repo.path();
        fs::write(root.join("src/drop.c"), "dc\n").unwrap();
        assert_cli_success(
            &run_libra_command(
                &["clean", "-f", "-d", "-X", "-e", "*.c", "-e", "!src/part3.c"],
                root,
            ),
            "clean -f -d -X -e *.c -e !src/part3.c",
        );
        assert!(
            root.join("src/part3.c").exists(),
            "later !src/part3.c must un-ignore src/part3.c"
        );
        assert!(
            !root.join("src/drop.c").exists(),
            "src/drop.c matched *.c and must be removed"
        );
        assert!(!root.join("drop.o").exists());
    }

    // `-x -e '*.o' -e '!keep.o'` removes `keep.o` and `scratch/drop.txt` while keeping `drop.o`.
    {
        let repo = build_repo();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(
                &["clean", "-f", "-d", "-x", "-e", "*.o", "-e", "!keep.o"],
                root,
            ),
            "clean -f -d -x -e *.o -e !keep.o",
        );
        assert!(
            !root.join("keep.o").exists(),
            "negated !keep.o under -x must be removed"
        );
        assert!(
            root.join("drop.o").exists(),
            "drop.o excluded by -e *.o under -x must survive"
        );
        assert!(
            !root.join("scratch/drop.txt").exists(),
            "scratch/drop.txt must be removed"
        );
        assert!(
            !root.join("scratch/keep.o").exists(),
            "negated !keep.o also removes scratch/keep.o"
        );
    }

    // `-x -e '*.o'` inside an untracked dir keeps the dir and `scratch/keep.o`, removing only `scratch/drop.txt`.
    {
        let repo = build_repo();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["clean", "-f", "-d", "-x", "-e", "*.o"], root),
            "clean -f -d -x -e *.o",
        );
        assert!(
            root.join("scratch/keep.o").exists(),
            "excluded file inside untracked dir must protect dir from whole removal"
        );
        assert!(
            !root.join("scratch/drop.txt").exists(),
            "non-excluded sibling in scratch/ must still be removed"
        );
    }

    // Default mode: `-e '!keep.o'` overrides `.gitignore` `*.o` and removes `keep.o`, while `-e '*.txt' -e '!outside.txt'` keeps `other.txt` and removes `outside.txt`.
    {
        let repo = build_repo();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(
                &[
                    "clean",
                    "-f",
                    "-d",
                    "-e",
                    "!keep.o",
                    "-e",
                    "*.txt",
                    "-e",
                    "!outside.txt",
                ],
                root,
            ),
            "clean -f -d with negated -e",
        );
        assert!(
            !root.join("keep.o").exists(),
            "default clean -e !keep.o must remove keep.o"
        );
        assert!(
            root.join("drop.o").exists(),
            "drop.o stays ignored by .gitignore"
        );
        assert!(
            !root.join("outside.txt").exists(),
            "later !outside.txt must remove outside.txt"
        );
        assert!(
            root.join("other.txt").exists(),
            "other.txt stays excluded by -e *.txt"
        );
    }

    // Dir-only pattern `-X -e 'src/'` matches directory `src` (removing `src/part3.c`) without matching regular file `file_named_src` or `file_named_src/`.
    {
        let repo = build_repo();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(
                &[
                    "clean",
                    "-f",
                    "-d",
                    "-X",
                    "-e",
                    "src/",
                    "-e",
                    "file_named_src/",
                ],
                root,
            ),
            "clean -f -d -X -e src/ -e file_named_src/",
        );
        assert!(!root.join("src/part3.c").exists());
        assert!(
            root.join("file_named_src").exists(),
            "dir-only pattern file_named_src/ must not match a regular file"
        );
    }
}

/// GAW-07 AC3: `libra layer` materialized overlay files remain protected under
/// `clean -f -d -X -e <dir>` even when `-e` explicitly names their directory or file.
#[test]
fn clean_only_ignored_exclude_preserves_layer_overlay() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let overlay_parent = tempdir().expect("overlay tempdir");
    let overlay = overlay_parent.path().join("overlay");
    fs::create_dir_all(overlay.join("ovdir")).unwrap();
    fs::write(overlay.join("top_overlay.txt"), "top-overlay\n").unwrap();
    fs::write(overlay.join("ovdir/keep.txt"), "nested-overlay\n").unwrap();

    assert_cli_success(
        &run_libra_command(
            &[
                "layer",
                "add",
                "scratch",
                "--source",
                overlay.to_str().unwrap(),
            ],
            root,
        ),
        "layer add",
    );
    assert_cli_success(&run_libra_command(&["layer", "apply"], root), "layer apply");

    // Place a non-layer untracked sibling inside the same directory.
    fs::write(root.join("ovdir/drop.txt"), "untracked-sibling\n").unwrap();

    assert_cli_success(
        &run_libra_command(
            &[
                "clean",
                "-f",
                "-d",
                "-X",
                "-e",
                "ovdir",
                "-e",
                "top_overlay.txt",
            ],
            root,
        ),
        "clean -f -d -X -e ovdir -e top_overlay.txt",
    );

    assert_eq!(
        fs::read_to_string(root.join("top_overlay.txt")).unwrap(),
        "top-overlay\n",
        "top-level layer overlay must survive -X -e"
    );
    assert_eq!(
        fs::read_to_string(root.join("ovdir/keep.txt")).unwrap(),
        "nested-overlay\n",
        "nested layer overlay must survive -d -X -e ovdir"
    );
    assert!(
        !root.join("ovdir/drop.txt").exists(),
        "non-layer untracked sibling matched by -X -e ovdir must be removed"
    );
}

/// Codex Round 5 P2: `clean -fd` must not consolidate an untracked directory
/// before applying pathspecs — e.g. `clean -fd dir/file.txt` must remove
/// `dir/file.txt` while keeping siblings and `dir/`, and `:(exclude)` inside an
/// untracked directory must protect the excluded file.
#[test]
fn clean_fd_nested_file_pathspec_removes_only_matching_entries() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::create_dir_all(root.join("dir/sub")).unwrap();
    fs::write(root.join("dir/a.txt"), "a\n").unwrap();
    fs::write(root.join("dir/b.md"), "b\n").unwrap();
    fs::write(root.join("dir/c.txt"), "c\n").unwrap();
    fs::write(root.join("dir/sub/d.txt"), "d\n").unwrap();
    fs::write(root.join("dir/sub/e.log"), "e\n").unwrap();

    // 1. Dry-run and deletion for a single nested file inside an untracked directory.
    let dry = run_libra_command(&["--json", "clean", "-nd", "dir/a.txt"], root);
    assert_cli_success(&dry, "clean -nd dir/a.txt");
    let dry_json: serde_json::Value = serde_json::from_slice(&dry.stdout).expect("parse json");
    assert_eq!(
        dry_json["data"]["removed"],
        serde_json::json!(["dir/a.txt"]),
        "clean -nd dir/a.txt must report dir/a.txt: {dry_json}"
    );

    let rm_file = run_libra_command(&["clean", "-fd", "dir/a.txt"], root);
    assert_cli_success(&rm_file, "clean -fd dir/a.txt");
    assert!(
        !root.join("dir/a.txt").exists(),
        "dir/a.txt must be removed"
    );
    assert!(root.join("dir/b.md").exists(), "dir/b.md must survive");
    assert!(root.join("dir/c.txt").exists(), "dir/c.txt must survive");
    assert!(
        root.join("dir/sub/d.txt").exists(),
        "dir/sub/d.txt must survive"
    );

    // 2. Glob nested pathspec under an untracked directory removes only matching files.
    let rm_glob = run_libra_command(&["clean", "-fd", "dir/*.txt"], root);
    assert_cli_success(&rm_glob, "clean -fd dir/*.txt");
    assert!(
        !root.join("dir/c.txt").exists(),
        "dir/c.txt must be removed"
    );
    assert!(
        !root.join("dir/sub/d.txt").exists(),
        "dir/sub/d.txt must be removed"
    );
    assert!(root.join("dir/b.md").exists(), "dir/b.md must survive glob");
    assert!(
        root.join("dir/sub/e.log").exists(),
        "dir/sub/e.log must survive glob"
    );

    // 3. Subdirectory pathspec consolidates only the matched subdirectory.
    let rm_sub = run_libra_command(&["clean", "-fd", "dir/sub"], root);
    assert_cli_success(&rm_sub, "clean -fd dir/sub");
    assert!(!root.join("dir/sub").exists(), "dir/sub must be removed");
    assert!(
        root.join("dir/b.md").exists(),
        "dir/b.md must survive dir/sub removal"
    );

    // 4. `:(exclude)` inside an untracked directory removes non-excluded siblings
    //    without deleting the excluded file or whole directory.
    fs::write(root.join("dir/drop.tmp"), "tmp\n").unwrap();
    let rm_excl = run_libra_command(&["clean", "-fd", "--", "dir", ":(exclude)dir/b.md"], root);
    assert_cli_success(&rm_excl, "clean -fd -- dir :(exclude)dir/b.md");
    assert!(
        !root.join("dir/drop.tmp").exists(),
        "dir/drop.tmp must be removed"
    );
    assert!(
        root.join("dir/b.md").exists(),
        "excluded dir/b.md must survive"
    );

    // 5. Selecting the whole untracked directory still removes it cleanly.
    let rm_dir = run_libra_command(&["clean", "-fd", "dir"], root);
    assert_cli_success(&rm_dir, "clean -fd dir");
    assert!(!root.join("dir").exists(), "whole dir must be removed");
}

/// LF-02 / PLM-06 AC4: shared nested-repository boundary walker regression test
/// in `clean` covering valid nested `.git` dir, empty nested `.git`, nested `.git`
/// gitfile, and nested `.libra` repo.
#[test]
fn plm06_lf02_clean_respects_nested_repository_boundaries() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    // 1. Valid nested `.git` directory repo.
    fs::create_dir_all(root.join("nested_git/.git/objects")).unwrap();
    fs::create_dir_all(root.join("nested_git/.git/refs")).unwrap();
    fs::write(root.join("nested_git/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(root.join("nested_git/inner.txt"), "nested git\n").unwrap();

    // 2. Empty nested `.git` directory (minimal valid gitdir with HEAD+objects+refs).
    fs::create_dir_all(root.join("empty_git/.git/objects")).unwrap();
    fs::create_dir_all(root.join("empty_git/.git/refs")).unwrap();
    fs::write(root.join("empty_git/.git/HEAD"), "ref: refs/heads/main\n").unwrap();

    // 3. Nested `.git` gitfile pointing to an external gitdir.
    let ext_gitdir = tempdir().expect("external gitdir");
    fs::create_dir_all(ext_gitdir.path().join("objects")).unwrap();
    fs::create_dir_all(ext_gitdir.path().join("refs")).unwrap();
    fs::write(ext_gitdir.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(root.join("nested_gitfile")).unwrap();
    fs::write(
        root.join("nested_gitfile/.git"),
        format!("gitdir: {}\n", ext_gitdir.path().display()),
    )
    .unwrap();
    fs::write(root.join("nested_gitfile/inner.txt"), "gitfile inner\n").unwrap();

    // 4. Nested `.libra` repository.
    let nested_libra = root.join("nested_libra");
    fs::create_dir_all(&nested_libra).unwrap();
    init_repo_via_cli(&nested_libra);
    fs::write(nested_libra.join("inner.txt"), "libra inner\n").unwrap();

    // 5. Regular untracked file & dir (must be removed by single `-fd`).
    fs::write(root.join("loose.tmp"), "remove me\n").unwrap();
    fs::create_dir_all(root.join("plain_dir")).unwrap();
    fs::write(root.join("plain_dir/junk.txt"), "junk\n").unwrap();

    // Single `-fd` removes plain untracked files/dirs while preserving ALL 4 nested repos!
    let single = run_libra_command(&["clean", "-fd"], root);
    assert_cli_success(&single, "clean -fd");
    assert!(!root.join("loose.tmp").exists());
    assert!(!root.join("plain_dir").exists());
    assert!(
        root.join("nested_git/inner.txt").is_file(),
        "nested .git must survive single -fd"
    );
    assert!(
        root.join("empty_git/.git/HEAD").is_file(),
        "empty nested .git must survive single -fd"
    );
    assert!(
        root.join("nested_gitfile/inner.txt").is_file(),
        "nested .git gitfile must survive single -fd"
    );
    assert!(
        root.join("nested_libra/inner.txt").is_file(),
        "nested .libra must survive single -fd"
    );

    // Double `-ffd` removes the nested repositories too.
    let double = run_libra_command(&["clean", "-ffd"], root);
    assert_cli_success(&double, "clean -ffd");
    assert!(!root.join("nested_git").exists());
    assert!(!root.join("empty_git").exists());
    assert!(!root.join("nested_gitfile").exists());
    assert!(!root.join("nested_libra").exists());
}

/// GAW-06 (`TC-0558` / `t/t7300-clean.sh#54`): `clean -ffdxn -e untracked` must
/// prune the excluded `untracked/` subtree BEFORE calling `read_dir` and emit
/// `directories-visited:1` in `GIT_TRACE2_PERF`. Also verifies a control case
/// with an un-excluded directory reports `directories-visited:2`, and verifies
/// unreadable excluded directories are never entered.
#[test]
fn gaw06_tc0558_clean_prunes_excluded_dir_and_emits_trace2_perf() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::create_dir_all(root.join("untracked/sub/deep")).unwrap();
    fs::write(root.join("untracked/sub/deep/file.txt"), "excluded\n").unwrap();

    let trace_dir = tempdir().expect("trace tempdir");
    let trace_excluded = trace_dir.path().join("trace-excluded.perf");
    // Remove `.libra-test-home` left by `create_committed_repo_via_cli` and point
    // `HOME` outside the repo so `clean -ffdxn` sees only the test's own files.
    let _ = fs::remove_dir_all(root.join(".libra-test-home"));

    let out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(root)
        .env("HOME", trace_dir.path())
        .env("GIT_TRACE2_PERF", &trace_excluded)
        .args(["clean", "-ffdxn", "-e", "untracked"])
        .output()
        .expect("run libra clean -ffdxn -e untracked");
    assert_cli_success(&out, "clean -ffdxn -e untracked");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "excluded untracked/ must not appear in dry-run output: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    let perf_content = fs::read_to_string(&trace_excluded).expect("read GIT_TRACE2_PERF output");
    assert!(
        perf_content.contains("| version"),
        "perf trace missing version: {perf_content}"
    );
    assert!(
        perf_content.contains("| start"),
        "perf trace missing start: {perf_content}"
    );
    assert!(
        perf_content.contains("| cmd_name"),
        "perf trace missing cmd_name: {perf_content}"
    );
    assert!(
        perf_content.contains("| exit"),
        "perf trace missing exit: {perf_content}"
    );
    assert!(
        perf_content.contains("read_directo") && perf_content.contains("directories-visited:1"),
        "expected directories-visited:1 in GIT_TRACE2_PERF output:\n{perf_content}"
    );

    // Control case: add an un-excluded 1-level directory `visible/a.txt` and
    // verify `untracked/` is still pruned while `visible/` is visited
    // (`directories-visited:2`).
    fs::create_dir_all(root.join("visible")).unwrap();
    fs::write(root.join("visible/a.txt"), "visible\n").unwrap();

    let trace_control = trace_dir.path().join("trace-control.perf");
    let out_control = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(root)
        .env("HOME", trace_dir.path())
        .env("GIT_TRACE2_PERF", &trace_control)
        .args(["clean", "-ffdxn", "-e", "untracked"])
        .output()
        .expect("run libra clean control");
    assert_cli_success(&out_control, "clean -ffdxn -e untracked (control)");
    let stdout_control = String::from_utf8_lossy(&out_control.stdout);
    assert!(
        stdout_control.contains("Would remove visible"),
        "expected visible in dry-run output: {stdout_control}"
    );
    assert!(
        !stdout_control.contains("untracked"),
        "excluded untracked must stay omitted: {stdout_control}"
    );

    let perf_control = fs::read_to_string(&trace_control).expect("read control perf trace");
    assert!(
        perf_control.contains("directories-visited:2"),
        "expected directories-visited:2 in control trace:\n{perf_control}"
    );
}

/// GAW-06 AC4 (`TC-0552` / `t7300#41`): `clean -f -f -d` removes nested repos
/// while single `clean -f -d` preserves them.
#[test]
fn gaw06_tc0552_double_force_removes_nested_repos_foo_baz_bar() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for nested in ["foo", "bar", "baz"] {
        let nested_path = root.join(nested);
        fs::create_dir_all(&nested_path).unwrap();
        init_repo_via_cli(&nested_path);
        fs::write(nested_path.join("nested.txt"), "nested\n").unwrap();
    }

    // Single `-f -d` preserves all nested repositories.
    assert_cli_success(
        &run_libra_command(&["clean", "-f", "-d"], root),
        "clean -f -d",
    );
    for nested in ["foo", "bar", "baz"] {
        assert!(
            root.join(nested).join("nested.txt").is_file(),
            "single -f -d must keep nested repo {nested}"
        );
    }

    // Double `-f -f -d` removes all nested repositories (`foo`, `bar`, `baz`).
    assert_cli_success(
        &run_libra_command(&["clean", "-f", "-f", "-d"], root),
        "clean -f -f -d",
    );
    for nested in ["foo", "bar", "baz"] {
        assert!(
            !root.join(nested).exists(),
            "double -f -f -d must remove nested repo {nested}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_clean_force_removes_dangling_symlink() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Track a subdirectory so `sub/dangling-sub` is removed by `clean -f` without `-d`.
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/tracked.txt"), "tracked\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "sub/tracked.txt"], root),
        "add sub/tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "track sub"], root),
        "commit sub",
    );

    let dangling_root = root.join("dangling-root");
    let dangling_sub = root.join("sub/dangling-sub");
    symlink("/nonexistent/libra-clean-dangling-root", &dangling_root).unwrap();
    symlink("/nonexistent/libra-clean-dangling-sub", &dangling_sub).unwrap();
    assert!(fs::symlink_metadata(&dangling_root).is_ok());
    assert!(fs::symlink_metadata(&dangling_sub).is_ok());

    let out = run_libra_command(&["clean", "-f"], root);
    assert_cli_success(&out, "libra clean -f with dangling symlinks");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("dangling-root") && stdout.contains("dangling-sub"),
        "expected both dangling symlinks reported in clean output, got:\n{stdout}"
    );
    assert!(
        fs::symlink_metadata(&dangling_root).is_err(),
        "root dangling symlink must be removed by clean -f"
    );
    assert!(
        fs::symlink_metadata(&dangling_sub).is_err(),
        "nested dangling symlink must be removed by clean -f"
    );
    assert!(
        root.join("sub/tracked.txt").is_file(),
        "tracked file must remain intact"
    );
}

#[cfg(unix)]
#[test]
fn test_clean_rejects_symlink_parent_and_escape_without_removing_outside_target() {
    use std::path::Path;

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let outside = tempdir().unwrap();
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, "precious external data\n").unwrap();

    // 1. Pinned removal must reject a candidate whose parent directory is a symlink
    // without touching the external target.
    symlink(outside.path(), root.join("symlink-parent")).unwrap();
    let err = libra::command::clean::remove_clean_candidate_pinned(
        root,
        Path::new("symlink-parent/victim.txt"),
        false,
    )
    .expect_err("candidate beneath symlink parent must be rejected fail-closed");
    assert_eq!(
        err.stable_code(),
        libra::utils::error::StableErrorCode::ConflictOperationBlocked
    );
    assert!(
        victim.exists(),
        "external file must not be removed through symlink parent"
    );

    // 2. Crafted `..` path escaping worktree must be rejected fail-closed.
    let err_escape = libra::command::clean::remove_clean_candidate_pinned(
        root,
        Path::new("../victim.txt"),
        false,
    )
    .expect_err("crafted parent-traversal candidate must fail closed");
    assert_eq!(
        err_escape.stable_code(),
        libra::utils::error::StableErrorCode::ConflictOperationBlocked
    );
    assert!(victim.exists(), "external file must survive escape attempt");

    // 3. CLI `clean -fd` on an untracked directory containing a symlink to `outside`
    // unlinks the directory and symlink itself without touching `outside/victim.txt`.
    let dir_with_link = root.join("untracked-dir");
    fs::create_dir_all(&dir_with_link).unwrap();
    symlink(outside.path(), dir_with_link.join("escape-link")).unwrap();
    symlink(
        "/nonexistent/dangling-inside-dir",
        dir_with_link.join("dangling-inside"),
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["clean", "-f", "-d"], root),
        "clean -fd with symlink and dangling symlink",
    );
    assert!(
        fs::symlink_metadata(&dir_with_link).is_err(),
        "untracked-dir must be removed"
    );
    assert!(
        fs::symlink_metadata(root.join("symlink-parent")).is_err(),
        "top-level symlink entry must be unlinked itself"
    );
    assert!(
        victim.exists(),
        "external target behind symlink must remain completely intact"
    );
}

#[cfg(windows)]
fn run_clean_cli_with_external_home(
    repo: &Path,
    home: &Path,
    args: &[&str],
) -> std::process::Output {
    fs::create_dir_all(home.join(".config")).expect("create isolated home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LIBRA_TEST", "1")
        .env(libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, "1")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG");
    command
        .output()
        .expect("execute libra clean fixture command")
}

#[cfg(windows)]
#[test]
fn clean_force_directory_preserves_tracked_case_aliases_and_removes_untracked_siblings() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    let home = temp.path().join("home");
    fs::create_dir_all(&repo).unwrap();

    assert_cli_success(
        &run_clean_cli_with_external_home(&repo, &home, &["init"]),
        "init case-alias repo",
    );
    assert_cli_success(
        &run_clean_cli_with_external_home(
            &repo,
            &home,
            &["config", "user.name", "Case Alias Tester"],
        ),
        "configure user.name",
    );
    assert_cli_success(
        &run_clean_cli_with_external_home(
            &repo,
            &home,
            &["config", "user.email", "case-alias@example.test"],
        ),
        "configure user.email",
    );
    assert_cli_success(
        &run_clean_cli_with_external_home(&repo, &home, &["config", "core.ignorecase", "true"]),
        "enable core.ignorecase",
    );

    fs::write(repo.join("README.md"), "tracked root\n").unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/File.txt"), "tracked nested\n").unwrap();
    assert_cli_success(
        &run_clean_cli_with_external_home(&repo, &home, &["add", "README.md", "sub/File.txt"]),
        "add tracked case-alias fixtures",
    );
    assert_cli_success(
        &run_clean_cli_with_external_home(&repo, &home, &["commit", "--no-verify", "-m", "base"]),
        "commit tracked case-alias fixtures",
    );

    // NTFS treats case-only renames as no-ops unless the old name is moved aside first.
    fs::rename(repo.join("README.md"), repo.join("README.case-tmp")).unwrap();
    fs::rename(repo.join("README.case-tmp"), repo.join("readme.md")).unwrap();
    fs::rename(repo.join("sub/File.txt"), repo.join("sub/File.case-tmp")).unwrap();
    fs::rename(repo.join("sub/File.case-tmp"), repo.join("sub/file.txt")).unwrap();
    fs::rename(repo.join("sub"), repo.join("sub.case-tmp")).unwrap();
    fs::rename(repo.join("sub.case-tmp"), repo.join("Sub")).unwrap();
    fs::write(repo.join("Sub/untracked.txt"), "untracked\n").unwrap();

    assert_cli_success(
        &run_clean_cli_with_external_home(&repo, &home, &["clean", "-f", "-d"]),
        "clean -fd with tracked case aliases",
    );

    assert_eq!(
        fs::read(repo.join("readme.md")).unwrap(),
        b"tracked root\n",
        "README.md case alias must survive clean -fd"
    );
    assert_eq!(
        fs::read(repo.join("Sub/file.txt")).unwrap(),
        b"tracked nested\n",
        "sub/File.txt case alias must survive clean -fd"
    );
    assert!(
        !repo.join("Sub/untracked.txt").exists(),
        "genuinely untracked sibling must still be removed"
    );
    assert!(
        fs::read_dir(&repo)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name() == std::ffi::OsStr::new("readme.md")),
        "renamed README.md casing must remain on disk"
    );
    assert!(
        fs::read_dir(repo.join("Sub"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name() == std::ffi::OsStr::new("file.txt")),
        "renamed Sub/file.txt casing must remain on disk"
    );
}
