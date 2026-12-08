//! Integration tests for the mv command covering tracked validation and move behaviors.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, process::Command};

use git_internal::internal::index::{Index, IndexEntry};
use libra::utils::{output::OutputConfig, path};

use super::*;

#[test]
fn test_mv_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["mv", "a.txt", "b.txt"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

async fn stage_file(path: &str, content: &str) {
    test::ensure_file(path, Some(content));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![path.to_string()],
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
}

#[tokio::test]
#[serial(cwd)]
/// Moves a tracked file to a new file path.
async fn test_mv_moves_tracked_file_to_new_path() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("a.txt", "hello").await;

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["a.txt".to_string(), "b.txt".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    assert!(!temp_path.path().join("a.txt").exists());
    assert!(temp_path.path().join("b.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("a.txt", 0));
    assert!(index.tracked("b.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Moves a tracked file into an existing destination directory.
async fn test_mv_moves_tracked_file_into_directory() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("move_me.txt", "content").await;
    fs::create_dir_all("dest").unwrap();

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["move_me.txt".to_string(), "dest".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    assert!(!temp_path.path().join("move_me.txt").exists());
    assert!(temp_path.path().join("dest/move_me.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("move_me.txt", 0));
    assert!(index.tracked("dest/move_me.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Resolves mv path arguments relative to current directory when invoked from a subdirectory.
async fn test_mv_resolves_paths_from_current_subdirectory() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("sub/a.txt", "content").await;

    let _sub_guard = ChangeDirGuard::new(temp_path.path().join("sub"));
    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["a.txt".to_string(), "b.txt".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;

    assert!(result.is_ok());
    assert!(!temp_path.path().join("sub/a.txt").exists());
    assert!(temp_path.path().join("sub/b.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("sub/a.txt", 0));
    assert!(index.tracked("sub/b.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Moves a directory with tracked files and updates index entries for moved files.
async fn test_mv_moves_directory_with_tracked_files() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("src_dir/a.txt", "a").await;
    stage_file("src_dir/sub/b.txt", "b").await;
    fs::create_dir_all("dest").unwrap();

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["src_dir".to_string(), "dest".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    assert!(!temp_path.path().join("src_dir/a.txt").exists());
    assert!(!temp_path.path().join("src_dir/sub/b.txt").exists());
    assert!(temp_path.path().join("dest/src_dir/a.txt").exists());
    assert!(temp_path.path().join("dest/src_dir/sub/b.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("src_dir/a.txt", 0));
    assert!(!index.tracked("src_dir/sub/b.txt", 0));
    assert!(index.tracked("dest/src_dir/a.txt", 0));
    assert!(index.tracked("dest/src_dir/sub/b.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// When force-overwriting an already tracked destination, index should keep only the renamed destination entry.
async fn test_mv_force_overwrites_tracked_destination_and_replaces_index_entry() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("src.txt", "new-content").await;
    stage_file("dst.txt", "old-content").await;

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["src.txt".to_string(), "dst.txt".to_string()],
            verbose: false,
            dry_run: false,
            force: true,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    assert!(!temp_path.path().join("src.txt").exists());
    let dst_content = fs::read_to_string(temp_path.path().join("dst.txt")).unwrap();
    assert_eq!(dst_content, "new-content");

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("src.txt", 0));
    assert!(index.tracked("dst.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Refreshes destination index metadata/hash by rebuilding the entry from the moved file.
async fn test_mv_rebuilds_index_entry_from_destination_file() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("src.txt", "actual-src-content").await;
    stage_file("other.txt", "different-content").await;

    let mut index = Index::load(path::index()).unwrap();
    let stale_hash = index.get("other.txt", 0).unwrap().hash;
    let mut src_entry = index.remove("src.txt", 0).unwrap();
    src_entry.hash = stale_hash;
    index.add(src_entry);
    index.save(path::index()).unwrap();

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["src.txt".to_string(), "dst.txt".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    let index = Index::load(path::index()).unwrap();
    let dst_entry_hash = index.get("dst.txt", 0).unwrap().hash;
    let expected_hash = calc_file_blob_hash(temp_path.path().join("dst.txt")).unwrap();

    assert_eq!(dst_entry_hash, expected_hash);
}

#[tokio::test]
#[serial(cwd)]
/// Prints a rename message when `-v` is used and move succeeds.
async fn test_mv_verbose_prints_rename_message() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("verbose.txt", "v").await;

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "-v", "verbose.txt", "verbose_new.txt"])
        .output()
        .expect("failed to execute libra mv -v");

    assert!(
        output.status.success(),
        "mv -v should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Renaming verbose.txt to verbose_new.txt"),
        "expected verbose output, got stdout: {stdout}"
    );

    assert!(!temp_path.path().join("verbose.txt").exists());
    assert!(temp_path.path().join("verbose_new.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Prints dry-run messages exactly as defined in mv implementation.
async fn test_mv_dry_run_output_matches_command_text() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("dry_cli.txt", "d").await;

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "-n", "dry_cli.txt", "dry_cli_new.txt"])
        .output()
        .expect("failed to execute libra mv -n");

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Checking rename of 'dry_cli.txt' to 'dry_cli_new.txt'"));
    assert!(stdout.contains("Renaming dry_cli.txt to dry_cli_new.txt"));
    assert!(temp_path.path().join("dry_cli.txt").exists());
    assert!(!temp_path.path().join("dry_cli_new.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Emits a structured success envelope for dry-run moves and leaves disk/index unchanged.
async fn test_mv_json_dry_run_outputs_plan_without_moving_file() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("dry_json.txt", "d").await;

    let output = run_libra_command(
        &[
            "--json",
            "mv",
            "--dry-run",
            "dry_json.txt",
            "dry_json_new.txt",
        ],
        temp_path.path(),
    );
    assert_cli_success(&output, "mv --json --dry-run");
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "json dry-run success should keep stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let value = parse_json_stdout(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "mv");
    assert_eq!(value["data"]["dry_run"], true);
    assert_eq!(value["data"]["forced"], false);
    assert_eq!(value["data"]["verbose"], false);
    assert_eq!(value["data"]["moves"][0]["source"], "dry_json.txt");
    assert_eq!(value["data"]["moves"][0]["destination"], "dry_json_new.txt");
    assert_eq!(value["data"]["index_updates"][0]["source"], "dry_json.txt");
    assert_eq!(
        value["data"]["index_updates"][0]["destination"],
        "dry_json_new.txt"
    );

    assert!(temp_path.path().join("dry_json.txt").exists());
    assert!(!temp_path.path().join("dry_json_new.txt").exists());
    let index = Index::load(path::index()).unwrap();
    assert!(index.tracked("dry_json.txt", 0));
    assert!(!index.tracked("dry_json_new.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Emits compact single-line structured output for machine-mode successful moves.
async fn test_mv_machine_success_outputs_single_line_json() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("machine.txt", "m").await;

    let output = run_libra_command(
        &["--machine", "mv", "machine.txt", "machine_new.txt"],
        temp_path.path(),
    );
    assert_cli_success(&output, "mv --machine");
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "machine success should keep stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine output should be exactly one JSON line, got: {stdout}"
    );

    let value = parse_json_stdout(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "mv");
    assert_eq!(value["data"]["dry_run"], false);
    assert_eq!(value["data"]["forced"], false);
    assert_eq!(value["data"]["verbose"], false);
    assert_eq!(value["data"]["moves"][0]["source"], "machine.txt");
    assert_eq!(value["data"]["moves"][0]["destination"], "machine_new.txt");
    assert_eq!(value["data"]["index_updates"][0]["source"], "machine.txt");
    assert_eq!(
        value["data"]["index_updates"][0]["destination"],
        "machine_new.txt"
    );

    assert!(!temp_path.path().join("machine.txt").exists());
    assert!(temp_path.path().join("machine_new.txt").exists());
    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("machine.txt", 0));
    assert!(index.tracked("machine_new.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Prints usage text when `mv` is called without enough arguments.
async fn test_mv_usage_output_matches_command_text() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv"])
        .output()
        .expect("failed to execute libra mv");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
    assert!(stderr.contains("usage: libra mv [<options>] <source>... <destination>"));
    assert!(stderr.contains("-v, --verbose         be verbose"));
    assert!(stderr.contains("-n, --dry-run         dry run"));
    assert!(stderr.contains("-f, --force           force move/rename even if target exists"));
    assert!(stderr.contains("-k, --skip-errors     skip invalid sources"));
    assert!(stderr.contains("    --sparse          accept Git sparse-checkout flag as no-op"));
}

#[tokio::test]
#[serial(cwd)]
/// Prints the expected bad source error text for non-existent source paths.
async fn test_mv_bad_source_output_matches_command_text() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "11", "22"])
        .output()
        .expect("failed to execute libra mv bad source case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("fatal: bad source, source=11, destination=22"),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Rejects source paths that escape repository boundary.
async fn test_mv_rejects_source_path_outside_workdir() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let outside_dir = tempfile::tempdir_in(temp_path.path().parent().unwrap()).unwrap();
    let outside_dir_name = outside_dir
        .path()
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap();
    let outside_src = outside_dir.path().join("source.txt");
    fs::write(&outside_src, "x").unwrap();
    let outside_src_arg = format!("../{outside_dir_name}/source.txt");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", &outside_src_arg, "renamed.txt"])
        .output()
        .expect("failed to execute libra mv outside-source case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("is outside of the repository at"),
        "unexpected stderr: {stderr}"
    );
    assert!(outside_src.exists());
    assert!(!temp_path.path().join("renamed.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Rejects destination paths that escape repository boundary.
async fn test_mv_rejects_destination_path_outside_workdir() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("inside.txt", "x").await;
    let outside_dir = tempfile::tempdir_in(temp_path.path().parent().unwrap()).unwrap();
    let outside_dir_name = outside_dir
        .path()
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap();
    let outside_dst = outside_dir.path().join("destination.txt");
    let outside_dst_arg = format!("../{outside_dir_name}/destination.txt");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "inside.txt", &outside_dst_arg])
        .output()
        .expect("failed to execute libra mv outside-destination case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("is outside of the repository at"),
        "unexpected stderr: {stderr}"
    );
    assert!(temp_path.path().join("inside.txt").exists());
    assert!(!outside_dst.exists());
}

#[tokio::test]
#[serial(cwd)]
/// Rejects moving an untracked source file.
async fn test_mv_rejects_untracked_source() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("untracked.txt", Some("u"));

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "untracked.txt", "renamed.txt"])
        .output()
        .expect("failed to execute libra mv untracked case");

    assert_eq!(output.status.code(), Some(128));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains(
            "fatal: not under version control, source=untracked.txt, destination=renamed.txt"
        ),
        "unexpected stderr: {stderr}"
    );

    assert!(temp_path.path().join("untracked.txt").exists());
    assert!(!temp_path.path().join("renamed.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Rejects moving a path that is in conflicted (unmerged) index state.
async fn test_mv_rejects_conflicted_source_file() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("conflict.txt", "base").await;

    let mut index = Index::load(path::index()).unwrap();
    let (stage0_hash, stage0_size) = {
        let stage0 = index
            .get("conflict.txt", 0)
            .expect("conflict.txt should be present at stage 0 before conflict setup");
        (stage0.hash, stage0.size)
    };

    for stage in 1..=3 {
        let mut entry =
            IndexEntry::new_from_blob("conflict.txt".to_string(), stage0_hash, stage0_size);
        entry.flags.stage = stage;
        index.add(entry);
    }
    index
        .save(path::index())
        .expect("failed to save conflict index entries");

    let index = Index::load(path::index()).unwrap();
    assert!(index.tracked("conflict.txt", 0));
    assert!((1..=3).all(|stage| index.tracked("conflict.txt", stage)));

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "conflict.txt", "renamed.txt"])
        .output()
        .expect("failed to execute libra mv conflict case");

    assert_eq!(output.status.code(), Some(128));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        stderr.contains("fatal: conflicted, source=conflict.txt, destination=renamed.txt"),
        "unexpected stderr: {stderr}"
    );
    assert!(temp_path.path().join("conflict.txt").exists());
    assert!(!temp_path.path().join("renamed.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Rejects multi-source moves that would map to the same target path.
async fn test_mv_rejects_multiple_sources_with_same_target_name() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("a/same.txt", "from-a").await;
    stage_file("b/same.txt", "from-b").await;
    fs::create_dir_all("dest").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "a/same.txt", "b/same.txt", "dest"])
        .output()
        .expect("failed to execute libra mv duplicate target case");

    assert_eq!(output.status.code(), Some(128));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains(
            "fatal: multiple sources moving to the same target path, source=b/same.txt, destination=dest"
        ),
        "unexpected stderr: {stderr}"
    );

    assert!(temp_path.path().join("a/same.txt").exists());
    assert!(temp_path.path().join("b/same.txt").exists());
    assert!(!temp_path.path().join("dest/same.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
async fn test_mv_skip_errors_moves_valid_sources_and_skips_invalid_sources() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("valid.txt", "tracked").await;
    test::ensure_file("untracked.txt", Some("untracked"));
    fs::create_dir_all("dest").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args([
            "mv",
            "-k",
            "missing.txt",
            "untracked.txt",
            "valid.txt",
            "dest",
        ])
        .output()
        .expect("failed to execute libra mv -k mixed source case");

    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "skip-errors should not report skipped sources on stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!temp_path.path().join("valid.txt").exists());
    assert!(temp_path.path().join("dest/valid.txt").exists());
    assert!(temp_path.path().join("untracked.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("valid.txt", 0));
    assert!(index.tracked("dest/valid.txt", 0));
    assert!(!index.tracked("untracked.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
async fn test_mv_skip_errors_succeeds_when_all_sources_are_skipped() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    fs::create_dir_all("dest").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "-k", "missing.txt", "dest"])
        .output()
        .expect("failed to execute libra mv -k all skipped case");

    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "skip-errors should keep all-skipped stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!temp_path.path().join("dest/missing.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
async fn test_mv_skip_errors_keeps_first_source_when_targets_duplicate() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("a/same.txt", "from-a").await;
    stage_file("b/same.txt", "from-b").await;
    fs::create_dir_all("dest").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "-k", "a/same.txt", "b/same.txt", "dest"])
        .output()
        .expect("failed to execute libra mv -k duplicate target case");

    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "skip-errors should keep duplicate-target stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!temp_path.path().join("a/same.txt").exists());
    assert!(temp_path.path().join("b/same.txt").exists());
    assert_eq!(
        fs::read_to_string(temp_path.path().join("dest/same.txt")).unwrap(),
        "from-a"
    );

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("a/same.txt", 0));
    assert!(index.tracked("b/same.txt", 0));
    assert!(index.tracked("dest/same.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
async fn test_mv_sparse_flag_is_accepted_as_json_noop() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("sparse.txt", "s").await;

    let output = run_libra_command(
        &["--json", "mv", "--sparse", "sparse.txt", "sparse_new.txt"],
        temp_path.path(),
    );
    assert_cli_success(&output, "mv --json --sparse");

    let value = parse_json_stdout(&output);
    assert_eq!(value["ok"], true);
    assert_eq!(value["command"], "mv");
    assert_eq!(value["data"]["moves"][0]["source"], "sparse.txt");
    assert_eq!(value["data"]["moves"][0]["destination"], "sparse_new.txt");
    assert!(
        !value["data"].as_object().unwrap().contains_key("sparse"),
        "--sparse is a no-op and must not appear in MvOutput JSON"
    );

    assert!(!temp_path.path().join("sparse.txt").exists());
    assert!(temp_path.path().join("sparse_new.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Moves a directory even when it contains only untracked files.
async fn test_mv_moves_directory_without_tracked_files() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    fs::create_dir_all("src_dir").unwrap();
    test::ensure_file("src_dir/untracked.txt", Some("u"));
    fs::create_dir_all("dest").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "src_dir", "dest"])
        .output()
        .expect("failed to execute libra mv untracked-only directory case");

    assert_eq!(output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&output.stderr).is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(!temp_path.path().join("src_dir/untracked.txt").exists());
    assert!(temp_path.path().join("dest/src_dir/untracked.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Moves tracked and untracked files together for directory sources, but updates index only for tracked paths.
async fn test_mv_moves_mixed_directory_and_updates_only_tracked_index_entries() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("src_dir/tracked.txt", "t").await;
    test::ensure_file("src_dir/untracked.txt", Some("u"));
    fs::create_dir_all("dest").unwrap();

    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["src_dir".to_string(), "dest".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok());

    assert!(temp_path.path().join("dest/src_dir/tracked.txt").exists());
    assert!(temp_path.path().join("dest/src_dir/untracked.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("src_dir/tracked.txt", 0));
    assert!(index.tracked("dest/src_dir/tracked.txt", 0));
    assert!(!index.tracked("dest/src_dir/untracked.txt", 0));
}

#[tokio::test]
#[serial(cwd)]
/// Rejects moving a directory to a non-directory destination path.
async fn test_mv_rejects_directory_to_non_directory_destination() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("dir/x.txt", "x").await;
    test::ensure_file("dest_file.txt", Some("d"));

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "dir", "dest_file.txt"])
        .output()
        .expect("failed to execute libra mv directory->file case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("fatal: destination 'dest_file.txt' is not a directory"),
        "unexpected stderr: {stderr}"
    );

    assert!(temp_path.path().join("dir/x.txt").exists());
    assert!(temp_path.path().join("dest_file.txt").exists());
}

#[tokio::test]
#[serial(cwd)]
/// Rejects moves where source and destination are the same path.
async fn test_mv_rejects_same_source_and_destination_path() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("same.txt", Some("x"));

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "same.txt", "same.txt"])
        .output()
        .expect("failed to execute libra mv same-path case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains(
            "fatal: can not move directory into itself, source=same.txt, destination=same.txt"
        ),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Rejects moving a directory into its own subdirectory.
async fn test_mv_rejects_moving_directory_into_subdirectory() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("dir/file.txt", "x").await;
    fs::create_dir_all("dir/sub").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["mv", "dir", "dir/sub"])
        .output()
        .expect("failed to execute libra mv directory-into-subdirectory case");

    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr
            .contains("fatal: can not move directory into itself, source=dir, destination=dir/sub"),
        "unexpected stderr: {stderr}"
    );

    assert!(temp_path.path().join("dir/file.txt").exists());
}

/// `libra mv --help` surfaces the EXAMPLES banner so users see the
/// rename / move-into-dir / multi-source / dry-run / force / JSON forms
/// without having to read the design doc. Cross-cutting `--help` EXAMPLES
/// rollout per `docs/development/commands/_general.md` item B.
#[test]
fn test_mv_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for mv --help");
    let output = run_libra_command(&["mv", "--help"], repo.path());
    assert!(
        output.status.success(),
        "mv --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "mv --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra mv old.txt new.txt",
        "libra mv src/file.rs lib/",
        "libra mv -n",
        "libra mv -f",
        "libra mv -k",
        "libra mv --sparse",
        "libra mv --json",
    ] {
        assert!(
            stdout.contains(invocation),
            "mv --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

/// `mv -k --json` records which sources it skipped in a `skipped` array (each
/// entry pairs the source with the reason), while the valid source still moves.
/// Human mode stays silent on stderr (matching Git's `mv -k`), which other
/// tests pin.
#[test]
fn test_mv_skip_errors_reports_skipped_sources() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::create_dir(p.join("dest")).expect("create dest dir");

    let json_out = run_libra_command(
        &["--json", "mv", "-k", "ghost.txt", "tracked.txt", "dest/"],
        p,
    );
    assert_cli_success(&json_out, "mv -k --json should skip the missing source");
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON");
    let skipped = &json["data"]["skipped"];
    assert_eq!(
        skipped[0]["source"], "ghost.txt",
        "skipped source recorded: {json}"
    );
    assert!(
        skipped[0]["reason"].as_str().is_some_and(|r| !r.is_empty()),
        "skipped reason is non-empty: {json}"
    );

    // The valid source still moved.
    assert!(p.join("dest/tracked.txt").exists(), "valid source moved");
    assert!(!p.join("tracked.txt").exists(), "original removed");
}

/// `mv -k --json` records the duplicate-target skip path too: when two sources
/// would move to the same destination, the later one is reported in `skipped`
/// with a duplicate-target reason while the first still moves.
#[test]
fn test_mv_skip_errors_json_reports_duplicate_target() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::create_dir_all(p.join("a")).unwrap();
    fs::create_dir_all(p.join("b")).unwrap();
    fs::create_dir_all(p.join("dest")).unwrap();
    fs::write(p.join("a/same.txt"), "from-a\n").unwrap();
    fs::write(p.join("b/same.txt"), "from-b\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a/same.txt", "b/same.txt"], p),
        "add duplicate-basename files",
    );

    let json_out = run_libra_command(
        &["--json", "mv", "-k", "a/same.txt", "b/same.txt", "dest"],
        p,
    );
    assert_cli_success(&json_out, "mv -k --json duplicate target");
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON");
    let skipped = &json["data"]["skipped"];
    assert_eq!(
        skipped[0]["source"], "b/same.txt",
        "the later duplicate-target source is skipped: {json}"
    );
    assert!(
        skipped[0]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("already targeted")),
        "duplicate-target reason is reported: {json}"
    );
    // The first source still moved into dest.
    assert!(p.join("dest/same.txt").exists(), "first source moved");
}

/// Without any skips, `mv --json` omits the `skipped` field entirely.
#[test]
fn test_mv_json_omits_skipped_when_none() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let json_out = run_libra_command(&["--json", "mv", "tracked.txt", "renamed.txt"], p);
    assert_cli_success(&json_out, "mv --json rename");
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON");
    assert!(
        json["data"].get("skipped").is_none(),
        "skipped must be omitted when nothing was skipped: {json}"
    );
}

/// WT-01 (M-GUARD G7, issues/476): issue-verified `mv -n` / `-f` / `-k`.
#[test]
fn test_mv_issue476_verified_surface_guard() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("src.txt"), "src\n").expect("src");
    fs::write(root.join("dst.txt"), "dst\n").expect("dst");
    assert_cli_success(
        &run_libra_command(&["add", "src.txt", "dst.txt"], root),
        "G7 add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "mv files", "--no-verify"], root),
        "G7 commit",
    );

    let dry = run_libra_command(&["mv", "-n", "src.txt", "src-new.txt"], root);
    assert_eq!(dry.status.code(), Some(0), "G7 -n exit");
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_out.contains("Checking rename of 'src.txt' to 'src-new.txt'"),
        "G7 -n check: {dry_out}"
    );
    assert!(
        dry_out.contains("Renaming src.txt to src-new.txt"),
        "G7 -n rename: {dry_out}"
    );
    assert!(root.join("src.txt").is_file(), "G7 -n must not move");
    assert!(!root.join("src-new.txt").exists(), "G7 -n must not create");

    let force = run_libra_command(&["mv", "-f", "src.txt", "dst.txt"], root);
    assert_cli_success(&force, "G7 -f");
    assert!(!root.join("src.txt").exists(), "G7 -f removes source");
    assert_eq!(
        fs::read_to_string(root.join("dst.txt")).expect("dst after -f"),
        "src\n",
        "G7 -f overwrites the tracked destination"
    );

    fs::write(root.join("keep.txt"), "keep\n").expect("keep");
    assert_cli_success(
        &run_libra_command(&["add", "keep.txt"], root),
        "G7 keep add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "keep", "--no-verify"], root),
        "G7 keep commit",
    );
    fs::create_dir_all(root.join("dest")).expect("dest");
    let skip = run_libra_command(&["mv", "-k", "missing.txt", "keep.txt", "dest"], root);
    assert_eq!(skip.status.code(), Some(0), "G7 -k exit");
    assert!(
        String::from_utf8_lossy(&skip.stderr).is_empty(),
        "G7 -k stderr: {}",
        String::from_utf8_lossy(&skip.stderr)
    );
    assert!(
        !root.join("keep.txt").exists(),
        "G7 -k moves the valid source"
    );
    assert!(
        root.join("dest/keep.txt").is_file(),
        "G7 -k lands the valid source"
    );
}

/// Issue #483: `mv -n` writes no objects.
#[test]
#[serial_test::serial(cwd)]
fn test_mv_dry_run_writes_no_objects() {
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
    let out = run_libra_command(&["mv", "-n", "f", "g"], p);
    assert_cli_success(&out, "mv -n f g");
    assert_no_objects_written(p, &before, "mv -n");
    assert!(p.join("f").exists(), "dry run keeps the source");
    assert!(!p.join("g").exists(), "dry run creates no destination");
}

#[tokio::test]
#[serial(cwd)]
async fn mv_rename_directory_to_new_path() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    stage_file("dir/a.txt", "a").await;
    stage_file("dir/sub/b.txt", "b").await;
    test::ensure_file("dir/sub/modified.txt", Some("m"));
    let result = mv::execute_safe(
        MvArgs {
            paths: vec!["dir".to_string(), "folder".to_string()],
            verbose: false,
            dry_run: false,
            force: false,
            skip_errors: false,
            sparse: false,
        },
        &OutputConfig::default(),
    )
    .await;
    assert!(result.is_ok(), "directory rename should succeed");
    assert!(!temp_path.path().join("dir").exists());
    assert!(temp_path.path().join("folder/a.txt").exists());
    assert!(temp_path.path().join("folder/sub/b.txt").exists());
    assert!(temp_path.path().join("folder/sub/modified.txt").exists());

    let index = Index::load(path::index()).unwrap();
    assert!(!index.tracked("dir/a.txt", 0));
    assert!(index.tracked("folder/a.txt", 0));
    assert!(index.tracked("folder/sub/b.txt", 0));
}

#[cfg(unix)]
#[test]
fn mv_refuses_destination_beyond_symlink() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);
    std::fs::create_dir(p.join("from")).unwrap();
    std::fs::write(p.join("from/src"), "contents\n").unwrap();
    std::os::unix::fs::symlink(".", p.join("from/link")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "from/src", "from/link"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "setup", "--no-gpg-sign"], p),
        "commit",
    );
    let before = run_libra_command(&["ls-files", "-s"], p);
    let out = run_libra_command(&["mv", "from/src", "from/link/real/dst"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("destination is beyond a symbolic link"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"));
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], p).stdout,
        before.stdout
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "reset");

    let out = run_libra_command(&["mv", "-f", "from/src", "from/link/real/dst"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("destination is beyond a symbolic link"));
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], p).stdout,
        before.stdout
    );
}

/// I1041-07: `src/command/mv.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn mv_routes_index_publish() {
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

    std::fs::write(p.join("old.txt"), "hello\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add");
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

    assert_cli_success(&run_libra_command(&["mv", "old.txt", "new.txt"], p), "mv");
    let after = read_epoch();
    assert!(
        after > before,
        "mv must bump index-tx epoch (before={before}, after={after})"
    );
}

/// GAW-08 AC1 (#755, TC-0733 / t6421-merge-partial-clone.sh#1):
/// `libra mv dir folder`, partial clone (`--filter=blob:none`), and merge with
/// `GIT_TRACE2_PERF` verifying only the relevant blobs are lazily fetched
/// (zero unnecessary fetches of untouched/other-branch blobs) and the merged
/// result matches Git cleanly across directory rename + 3-way content merge.
#[test]
fn tc0733_merge_partial_clone_full() {
    use std::collections::BTreeSet;

    let srv_dir = tempdir().expect("server tempdir");
    let srv = srv_dir.path();
    assert_cli_success(&run_libra_command(&["init"], srv), "init server");
    configure_identity_via_cli(srv);
    assert_cli_success(
        &run_libra_command(&["config", "set", "uploadpack.allowfilter", "true"], srv),
        "allowfilter",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "uploadpack.allowanysha1inwant", "true"],
            srv,
        ),
        "allowanysha1inwant",
    );

    // Base commit O (t6421#1 shape: dir/subdir/Makefile, dir/subdir/newsubdir/e,
    // general/{leap1,leap2}, basename/subdir/basefile, plus unrelated/only_a).
    fs::create_dir_all(srv.join("dir/subdir/newsubdir")).expect("mkdir dir/subdir/newsubdir");
    fs::create_dir_all(srv.join("general")).expect("mkdir general");
    fs::create_dir_all(srv.join("basename/subdir")).expect("mkdir basename/subdir");
    fs::create_dir_all(srv.join("unrelated")).expect("mkdir unrelated");
    let makefile_o = "2\n3\n4\n5\n6\n7\n8\n9\ntoplevel makefile\n";
    fs::write(srv.join("dir/subdir/Makefile"), makefile_o).expect("write Makefile O");
    fs::write(srv.join("dir/subdir/newsubdir/e"), "e_O\n").expect("write e_O");
    fs::write(srv.join("general/leap1"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").expect("write leap1");
    fs::write(srv.join("general/leap2"), "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n").expect("write leap2");
    fs::write(srv.join("basename/subdir/basefile"), "basefile\n").expect("write basefile");
    fs::write(srv.join("unrelated/only_a"), "only_a_base\n").expect("write only_a");
    assert_cli_success(&run_libra_command(&["add", "-A"], srv), "add O");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "O", "--no-verify"], srv),
        "commit O",
    );

    for branch in ["A", "B-single", "other-branch"] {
        assert_cli_success(&run_libra_command(&["branch", branch], srv), branch);
    }

    // Branch A: `libra mv dir folder`, append `more\n` to folder/subdir/Makefile,
    // rename general/leap{1,2} -> jump{1,2}, and modify unrelated/only_a.
    assert_cli_success(&run_libra_command(&["switch", "A"], srv), "switch A");
    assert_cli_success(
        &run_libra_command(&["mv", "dir", "folder"], srv),
        "libra mv dir folder",
    );
    fs::write(
        srv.join("folder/subdir/Makefile"),
        format!("{makefile_o}more\n"),
    )
    .expect("write Makefile A");
    assert_cli_success(
        &run_libra_command(&["mv", "general/leap1", "general/jump1"], srv),
        "mv leap1",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "general/leap2", "general/jump2"], srv),
        "mv leap2",
    );
    fs::write(srv.join("unrelated/only_a"), "only_a_head\n").expect("edit only_a");
    assert_cli_success(&run_libra_command(&["add", "-A"], srv), "stage A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], srv),
        "commit A",
    );

    // Branch B-single: prepend `new first line\n` to dir/subdir/Makefile, add new files.
    assert_cli_success(
        &run_libra_command(&["switch", "B-single"], srv),
        "switch B-single",
    );
    fs::write(
        srv.join("dir/subdir/Makefile"),
        format!("new first line\n{makefile_o}"),
    )
    .expect("write Makefile B-single");
    fs::write(srv.join("general/newfile.pl"), "newfile.pl\n").expect("write newfile.pl");
    fs::write(srv.join("dir/subdir/newsubdir/newfile.rs"), "newfile.rs\n")
        .expect("write newfile.rs");
    assert_cli_success(&run_libra_command(&["add", "-A"], srv), "stage B-single");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B-single", "--no-verify"], srv),
        "commit B-single",
    );

    // Unrelated branch whose blob must never be fetched during the A + B-single merge.
    assert_cli_success(
        &run_libra_command(&["switch", "other-branch"], srv),
        "switch other-branch",
    );
    fs::create_dir_all(srv.join("other")).expect("mkdir other");
    fs::write(srv.join("other/unrelated.txt"), "never-fetch-me\n").expect("write unrelated");
    assert_cli_success(&run_libra_command(&["add", "-A"], srv), "stage other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other", "--no-verify"], srv),
        "commit other",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], srv), "switch main");

    let rev_parse = |repo: &std::path::Path, spec: &str| -> String {
        let out = run_libra_command(&["rev-parse", spec], repo);
        assert_cli_success(&out, &format!("rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let oid_makefile_o = rev_parse(srv, "main:dir/subdir/Makefile");
    let oid_makefile_b = rev_parse(srv, "B-single:dir/subdir/Makefile");
    let oid_newfile_pl = rev_parse(srv, "B-single:general/newfile.pl");
    let oid_newfile_rs = rev_parse(srv, "B-single:dir/subdir/newsubdir/newfile.rs");
    let oid_only_a_base = rev_parse(srv, "main:unrelated/only_a");
    let oid_other_branch = rev_parse(srv, "other-branch:other/unrelated.txt");

    let expected_fetched: BTreeSet<String> = [
        oid_makefile_o.clone(),
        oid_makefile_b.clone(),
        oid_newfile_pl.clone(),
        oid_newfile_rs.clone(),
    ]
    .into_iter()
    .collect();

    // Partial clone with `--filter=blob:none --branch A`.
    let client_root = tempdir().expect("client tempdir");
    let partial = client_root.path().join("partial");
    let source_url = format!("file://{}", srv.display());
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--filter=blob:none",
                "--branch",
                "A",
                &source_url,
                partial.to_str().expect("utf8 dest"),
            ],
            client_root.path(),
        ),
        "partial clone --filter=blob:none --branch A",
    );
    configure_identity_via_cli(&partial);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "merge.directoryRenames", "true"],
            &partial,
        ),
        "enable merge.directoryRenames",
    );
    let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &partial);
    let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &partial);

    let missing_oids = |repo: &std::path::Path| -> BTreeSet<String> {
        let out = run_libra_command(&["rev-list", "--objects", "--all", "--missing=print"], repo);
        assert_cli_success(&out, "rev-list --objects --all --missing=print");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix('?'))
            .map(|rest| rest.split_whitespace().next().unwrap_or(rest).to_string())
            .collect()
    };

    let m0 = missing_oids(&partial);
    for oid in &expected_fetched {
        assert!(
            m0.contains(oid),
            "expected {oid} to start missing in partial clone: m0={m0:?}"
        );
    }
    assert!(
        m0.contains(&oid_only_a_base) && m0.contains(&oid_other_branch),
        "untouched/other-branch blobs must start missing: m0={m0:?}"
    );

    // Run merge under `GIT_TRACE2_PERF`.
    let perf_trace = client_root.path().join("merge.perf");
    let merge = run_libra_command_with_env(
        &["merge", "--no-stat", "--no-progress", "origin/B-single"],
        &partial,
        &[("GIT_TRACE2_PERF", perf_trace.to_str().expect("perf path"))],
    );
    assert_cli_success(&merge, "TC-0733 partial-clone rename merge");

    // Verify exact fetched set: M0 - M1 == expected_fetched, M1 - M0 == empty.
    let m1 = missing_oids(&partial);
    let fetched_during_merge: BTreeSet<String> = m0.difference(&m1).cloned().collect();
    let newly_missing: BTreeSet<String> = m1.difference(&m0).cloned().collect();
    assert_eq!(
        fetched_during_merge, expected_fetched,
        "TC-0733: merge must fetch only the relevant blobs, not untouched base/other-branch blobs"
    );
    assert!(newly_missing.is_empty(), "no objects may become missing");
    assert!(
        m1.contains(&oid_only_a_base),
        "untouched base blob for unrelated/only_a must remain un-fetched"
    );
    assert!(
        m1.contains(&oid_other_branch),
        "other-branch blob must remain un-fetched"
    );

    // Verify `GIT_TRACE2_PERF` telemetry records the exact promisor fetch count and child_start.
    let perf_text = fs::read_to_string(&perf_trace).expect("read GIT_TRACE2_PERF file");
    let promisor_children: Vec<&str> = perf_text
        .lines()
        .filter(|line| {
            line.contains("| d0 |")
                && line.contains("| child_start")
                && line.contains("fetch.negotiationAlgorithm=noop")
        })
        .collect();
    assert_eq!(
        promisor_children.len(),
        1,
        "expected exactly one batched promisor child_start in GIT_TRACE2_PERF:\n{perf_text}"
    );
    assert!(
        perf_text.lines().any(|line| {
            line.contains("| d0 |")
                && line.contains("| data")
                && line.contains("| promisor")
                && line.contains(&format!("..fetch_count:{}", expected_fetched.len()))
        }),
        "expected promisor fetch_count:{} in GIT_TRACE2_PERF:\n{perf_text}",
        expected_fetched.len()
    );

    // Verify merged working tree matches Git's directory-rename + 3-way merge result.
    let merged_makefile =
        fs::read_to_string(partial.join("folder/subdir/Makefile")).expect("read merged Makefile");
    assert_eq!(
        merged_makefile,
        format!("new first line\n{makefile_o}more\n"),
        "folder/subdir/Makefile must combine both sides without conflicts"
    );
    assert!(
        !partial.join("dir").exists(),
        "dir/ must remain renamed to folder/"
    );
    assert_eq!(
        fs::read_to_string(partial.join("folder/subdir/newsubdir/e")).expect("read e"),
        "e_O\n"
    );
    assert_eq!(
        fs::read_to_string(partial.join("folder/subdir/newsubdir/newfile.rs"))
            .expect("read newfile.rs"),
        "newfile.rs\n"
    );
    assert_eq!(
        fs::read_to_string(partial.join("general/newfile.pl")).expect("read newfile.pl"),
        "newfile.pl\n"
    );
    assert!(partial.join("general/jump1").exists());
    assert!(partial.join("general/jump2").exists());
    assert!(partial.join("basename/subdir/basefile").exists());
    assert_eq!(
        fs::read_to_string(partial.join("unrelated/only_a")).expect("read only_a"),
        "only_a_head\n"
    );
}

/// GAW-08 AC3 (#755, TC-3106 / t4120-apply-popt.sh#9):
/// `libra mv sub süb` -> `libra diff >patch.escaped` (with `core.quotePath`
/// octal escaping `"a/s\303\274b/..."`) -> `libra apply --stat -p3 patch.escaped`.
#[test]
fn tc3106_mv_unicode_diff_apply_stat_p3() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("sub/a/b")).expect("mkdir sub/a/b");
    fs::write(p.join("sub/a/b/file"), "hello\n").expect("write sub/a/b/file");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add sub/a/b/file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    assert_cli_success(
        &run_libra_command(&["mv", "sub", "süb"], p),
        "libra mv sub süb",
    );
    fs::write(p.join("süb/a/b/file"), "hello\nworld\n").expect("edit süb/a/b/file");

    let diff_out = run_libra_command(&["diff"], p);
    assert_cli_success(&diff_out, "libra diff");
    let patch_text = String::from_utf8(diff_out.stdout).expect("utf8 diff");
    assert!(
        patch_text.contains("\"a/s\\303\\274b/a/b/file\"")
            && patch_text.contains("\"b/s\\303\\274b/a/b/file\""),
        "TC-3106: expected C-style octal-escaped diff headers:\n{patch_text}"
    );
    let patch_path = p.join("patch.escaped");
    fs::write(&patch_path, &patch_text).expect("write patch.escaped");

    // `libra apply --stat -p3 patch.escaped` strips `a/`, `süb/`, `a/` -> `b/file`.
    let stat_p3 = run_libra_command(&["apply", "--stat", "-p3", "patch.escaped"], p);
    assert_cli_success(&stat_p3, "TC-3106: libra apply --stat -p3 patch.escaped");
    let stat_p3_text = String::from_utf8_lossy(&stat_p3.stdout);
    assert!(
        stat_p3_text.contains("b/file") && stat_p3_text.contains("1 file changed, 1 insertion(+)"),
        "TC-3106: unexpected --stat -p3 output:\n{stat_p3_text}"
    );

    // `libra apply --stat -p1 patch.escaped` reports the unescaped UTF-8 path `süb/a/b/file`.
    let stat_p1 = run_libra_command(&["apply", "--stat", "-p1", "patch.escaped"], p);
    assert_cli_success(&stat_p1, "libra apply --stat -p1 patch.escaped");
    let stat_p1_text = String::from_utf8_lossy(&stat_p1.stdout);
    assert!(
        stat_p1_text.contains("süb/a/b/file")
            && stat_p1_text.contains("1 file changed, 1 insertion(+)"),
        "expected unescaped UTF-8 path in --stat -p1:\n{stat_p1_text}"
    );

    // Reverting the worktree edit and applying `patch.escaped` updates `süb/a/b/file` cleanly.
    fs::write(p.join("süb/a/b/file"), "hello\n").expect("restore süb/a/b/file");
    assert_cli_success(
        &run_libra_command(&["apply", "patch.escaped"], p),
        "libra apply patch.escaped",
    );
    assert_eq!(
        fs::read_to_string(p.join("süb/a/b/file")).expect("read applied süb/a/b/file"),
        "hello\nworld\n"
    );
}
