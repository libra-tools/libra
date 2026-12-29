//! Tests worktree subcommands for core success paths and important error branches.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::{
    fs,
    path::{Path, PathBuf},
};

use clap::Parser;
use libra::{
    command::{
        commit::{self, CommitArgs},
        worktree::{self, WorktreeArgs},
    },
    utils::{output::OutputConfig, test, util},
};
use serde::{Deserialize, Serialize};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

fn canon(path: &Path) -> PathBuf {
    util::normalize_canonical_path(path.canonicalize().expect("canonicalize test path"))
}

/// Include the facade and every worktree implementation module in source guards.
/// Discover files at test time so later splits cannot silently evade the guards.
pub(super) fn worktree_production_sources() -> Vec<(PathBuf, String)> {
    fn collect_rust_sources(dir: &Path, paths: &mut Vec<PathBuf>) {
        let entries = fs::read_dir(dir).unwrap_or_else(|error| {
            panic!("read worktree source directory {}: {error}", dir.display())
        });
        for entry in entries {
            let entry = entry.unwrap_or_else(|error| {
                panic!("read worktree source entry in {}: {error}", dir.display())
            });
            let path = entry.path();
            let file_type = entry.file_type().unwrap_or_else(|error| {
                panic!("inspect worktree source {}: {error}", path.display())
            });
            if file_type.is_dir() {
                collect_rust_sources(&path, paths);
            } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                paths.push(path);
            }
        }
    }

    let command_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/command");
    let mut paths = vec![command_dir.join("worktree.rs")];
    collect_rust_sources(&command_dir.join("worktree"), &mut paths);
    assert!(paths.len() > 1, "worktree source modules must be scanned");
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read worktree source {}: {error}", path.display()));
            (path, source)
        })
        .collect()
}

#[test]
fn test_worktree_move_cross_device_error_is_portable() {
    let sources = worktree_production_sources();
    assert!(
        sources.iter().any(|(_, source)| {
            let compact: String = source.split_whitespace().collect();
            compact.contains("io::ErrorKind::CrossesDevices|io::ErrorKind::Unsupported")
        }),
        "worktree move must refuse cross-device and unsupported atomic renames"
    );
    for (path, source) in &sources {
        assert!(
            !source.contains("libc::EXDEV"),
            "{} uses platform-specific libc::EXDEV",
            path.display()
        );
    }
    #[cfg(unix)]
    let raw_error = libc::EXDEV;
    #[cfg(windows)]
    let raw_error = 17; // Windows ERROR_NOT_SAME_DEVICE.
    #[cfg(any(unix, windows))]
    assert_eq!(
        std::io::Error::from_raw_os_error(raw_error).kind(),
        std::io::ErrorKind::CrossesDevices
    );
    assert_ne!(
        std::io::Error::from(std::io::ErrorKind::PermissionDenied).kind(),
        std::io::ErrorKind::CrossesDevices
    );
}

#[test]
fn test_worktree_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["worktree", "list"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

/// Regression guard for v0.17.888: `libra worktree --help` previously
/// leaked the implementation-detail rustdoc on `WorktreeArgs` ("CLI
/// arguments for the `worktree` subcommand. This type is wired into
/// the top-level CLI and dispatches to …") into the user-facing help
/// header instead of showing a clean one-liner. Pin the cleaned
/// header and make sure the impl-detail phrasing cannot return.
#[test]
fn test_worktree_help_header_is_user_facing() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["worktree", "--help"], temp.path());
    assert_cli_success(&output, "worktree --help");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("CLI arguments for"),
        "worktree --help leaks impl-detail rustdoc 'CLI arguments for …'. \
         Update WorktreeArgs in src/command/worktree.rs so its doc / \
         long_about reads as user-facing prose. Got:\n{stdout}"
    );
    assert!(
        !stdout.contains("type is wired into"),
        "worktree --help leaks impl-detail rustdoc 'type is wired into …'. \
         See src/command/worktree.rs::WorktreeArgs. Got:\n{stdout}"
    );
    assert!(
        stdout.contains("Manage multiple working trees"),
        "worktree --help missing the user-facing header. Got:\n{stdout}"
    );
}

/// Mirror of the on-disk `WorktreeEntry` used only in tests (registry v4).
///
/// This type allows tests to deserialize `worktrees.json` without depending
/// on internal, non-public structs from the main crate.
#[derive(Clone, Deserialize, Serialize)]
struct TestWorktreeEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    path: String,
    is_main: bool,
    locked: bool,
    lock_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worktree_id: Option<String>,
    #[serde(default = "active_worktree_state")]
    state: String,
    #[serde(default)]
    epoch: u64,
}

fn active_worktree_state() -> String {
    "active".to_string()
}

fn no_linked_history() -> String {
    "never".to_string()
}

/// Preserve every lifecycle/identity field when a test edits the registry.
#[derive(Deserialize, Serialize)]
struct TestWorktreeState {
    schema_version: u32,
    entries: Vec<TestWorktreeEntry>,
    #[serde(default = "no_linked_history")]
    linked_history: String,
    #[serde(default)]
    epoch_counter: u64,
}

/// Loads the current `worktrees.json` into a test-friendly `TestWorktreeState`.
fn read_worktree_state() -> TestWorktreeState {
    let state_path = util::storage_path().join("worktrees.json");
    let data = fs::read_to_string(state_path).expect("worktrees.json should exist");
    serde_json::from_str(&data).expect("worktrees.json should be valid JSON")
}

/// Returns all worktree paths from the persisted test state.
fn worktree_paths() -> Vec<String> {
    read_worktree_state()
        .entries
        .into_iter()
        .map(|w| w.path)
        .collect()
}

async fn exec_worktree(args: &[&str]) -> libra::CliResult<()> {
    let argv = std::iter::once("worktree")
        .chain(args.iter().copied())
        .collect::<Vec<_>>();
    let parsed = WorktreeArgs::parse_from(argv);
    worktree::execute_safe(parsed, &OutputConfig::default()).await
}

async fn exec_commit(args: &[&str]) -> libra::CliResult<()> {
    // These commits seed worktree fixtures; signing must not depend on host vault keys.
    let argv = ["commit", "--no-gpg-sign"]
        .into_iter()
        .chain(args.iter().copied())
        .collect::<Vec<_>>();
    let parsed = CommitArgs::parse_from(argv);
    commit::execute_safe(parsed, &OutputConfig::default()).await
}

fn assert_worktree_error(output: &std::process::Output, error_code: &str) -> CliErrorReport {
    assert_ne!(output.status.code(), Some(0), "worktree command must fail");
    assert!(
        output.stdout.is_empty(),
        "failed structured worktree commands must keep stdout clean: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, error_code, "unexpected error report");
    report
}

/// §C.8 (W4 review): the `worktree list` JSON data half carries its OWN
/// `schema_version` (the global `--json` flag never selects a schema), the
/// v2 fields are present, `--schema-version 2` is the explicit spelling of
/// the default, and an unsupported version is refused with LBR-CLI-002 —
/// never answered with a shape lie.
#[tokio::test]
#[serial(cwd)]
async fn test_worktree_list_schema_version_surface() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "wt_sv", "--path", "wt_sv"],
            repo_dir.path(),
        ),
        "worktree add",
    );

    for args in [
        vec!["--json", "worktree", "list"],
        vec!["--json", "worktree", "list", "--schema-version", "2"],
    ] {
        let output = run_libra_command(&args, repo_dir.path());
        assert_cli_success(&output, "json worktree list");
        let parsed = parse_json_stdout(&output);
        assert_eq!(
            parsed["data"]["schema_version"], 2,
            "the data half names its schema: {parsed}"
        );
        let entry = parsed["data"]["worktrees"]
            .as_array()
            .expect("worktrees array")
            .iter()
            .find(|entry| entry["is_main"] == false)
            .expect("linked entry")
            .clone();
        assert!(
            entry["worktree_id"].is_string() && entry["layout"].is_string(),
            "v2 fields present: {entry}"
        );
    }

    let refused = run_libra_command(
        &["--json", "worktree", "list", "--schema-version", "1"],
        repo_dir.path(),
    );
    assert!(
        !refused.status.success(),
        "an unavailable schema version is refused, not faked"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("LBR-CLI-002"),
        "stable code: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_list_json_outputs_structured_entries() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let wt_path = repo_dir.path().join("wt_json");

    let add = run_libra_command(
        &["worktree", "add", "wt_json", "--path", "wt_json"],
        repo_dir.path(),
    );
    assert_cli_success(&add, "worktree add");
    let lock = run_libra_command(
        &[
            "worktree", "lock", "--path", "wt_json", "--reason", "review",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&lock, "worktree lock");

    let output = run_libra_command(&["--json", "worktree", "list"], repo_dir.path());
    assert_cli_success(&output, "json worktree list");
    assert!(
        output.stderr.is_empty(),
        "json worktree list should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "worktree.list");

    let worktrees = parsed["data"]["worktrees"]
        .as_array()
        .expect("worktrees should be an array");
    let main_path = canon(repo_dir.path());
    let main_entry = worktrees
        .iter()
        .find(|entry| entry["path"] == main_path.to_string_lossy().as_ref())
        .expect("json list should include main worktree");
    assert_eq!(main_entry["kind"], "main");
    assert_eq!(main_entry["is_main"], true);
    assert_eq!(main_entry["locked"], false);
    assert_eq!(main_entry["exists"], true);

    let linked_path = canon(&wt_path);
    let linked_entry = worktrees
        .iter()
        .find(|entry| entry["path"] == linked_path.to_string_lossy().as_ref())
        .expect("json list should include linked worktree");
    assert_eq!(linked_entry["kind"], "worktree");
    assert_eq!(linked_entry["is_main"], false);
    assert_eq!(linked_entry["locked"], true);
    assert_eq!(linked_entry["lock_reason"], "review");
    assert_eq!(linked_entry["exists"], true);
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_list_machine_outputs_single_json_line() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;

    let output = run_libra_command(&["--machine", "worktree", "list"], repo_dir.path());
    assert_cli_success(&output, "machine worktree list");
    assert!(
        output.stderr.is_empty(),
        "machine worktree list should keep stderr clean: {}",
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
    assert_eq!(parsed["command"], "worktree.list");
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_add_json_reports_created_path() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;

    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "add",
            "wt_add_json",
            "--path",
            "wt_add_json",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&output, "json worktree add");
    assert!(
        output.stderr.is_empty(),
        "json worktree add should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let parsed = parse_json_stdout(&output);
    let canonical = canon(&repo_dir.path().join("wt_add_json"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "worktree.add");
    assert_eq!(parsed["data"]["path"], canonical.to_string_lossy().as_ref());
    assert_eq!(parsed["data"]["already_exists"], false);
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_lock_unlock_structured_outputs_report_state() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let add = run_libra_command(
        &["worktree", "add", "wt_lock_json", "--path", "wt_lock_json"],
        repo_dir.path(),
    );
    assert_cli_success(&add, "worktree add");

    let lock = run_libra_command(
        &[
            "--json",
            "worktree",
            "lock",
            "--path",
            "wt_lock_json",
            "--reason",
            "review",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&lock, "json worktree lock");
    assert!(
        lock.stderr.is_empty(),
        "json worktree lock should keep stderr clean: {}",
        String::from_utf8_lossy(&lock.stderr)
    );
    let locked = parse_json_stdout(&lock);
    let canonical = canon(&repo_dir.path().join("wt_lock_json"));
    assert_eq!(locked["command"], "worktree.lock");
    assert_eq!(locked["data"]["path"], canonical.to_string_lossy().as_ref());
    assert_eq!(locked["data"]["locked"], true);
    assert_eq!(locked["data"]["lock_reason"], "review");
    assert_eq!(locked["data"]["changed"], true);

    let unlock = run_libra_command(
        &["--machine", "worktree", "unlock", "--path", "wt_lock_json"],
        repo_dir.path(),
    );
    assert_cli_success(&unlock, "machine worktree unlock");
    assert!(
        unlock.stderr.is_empty(),
        "machine worktree unlock should keep stderr clean: {}",
        String::from_utf8_lossy(&unlock.stderr)
    );
    let stdout = String::from_utf8_lossy(&unlock.stdout);
    let lines = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 1, "machine output should be one JSON line");
    let unlocked: serde_json::Value = serde_json::from_str(lines[0])
        .unwrap_or_else(|e| panic!("expected machine JSON line, got: {}\nerror: {e}", lines[0]));
    assert_eq!(unlocked["command"], "worktree.unlock");
    assert_eq!(
        unlocked["data"]["path"],
        canonical.to_string_lossy().as_ref()
    );
    assert_eq!(unlocked["data"]["locked"], false);
    assert_eq!(unlocked["data"]["changed"], true);
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_move_json_reports_source_and_destination() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let add = run_libra_command(
        &["worktree", "add", "wt_move_json", "--path", "wt_move_json"],
        repo_dir.path(),
    );
    assert_cli_success(&add, "worktree add");

    let source = canon(&repo_dir.path().join("wt_move_json"));
    let destination = repo_dir.path().join("wt_move_json_dest");
    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "move",
            "--from-path",
            "wt_move_json",
            "--path",
            "wt_move_json_dest",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&output, "json worktree move");
    assert!(
        output.stderr.is_empty(),
        "json worktree move should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let parsed = parse_json_stdout(&output);
    let canonical_destination = canon(&destination);
    assert_eq!(parsed["command"], "worktree.move");
    assert_eq!(parsed["data"]["source"], source.to_string_lossy().as_ref());
    assert_eq!(
        parsed["data"]["destination"],
        canonical_destination.to_string_lossy().as_ref()
    );
    assert_eq!(parsed["data"]["registry_updated"], true);
    assert_eq!(parsed["data"]["disk_directory_moved"], true);
    assert!(!source.exists(), "source worktree should be moved");
    assert!(destination.is_dir(), "destination worktree should exist");
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_prune_machine_reports_pruned_paths() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let add = run_libra_command(
        &[
            "worktree",
            "add",
            "wt_prune_machine",
            "--path",
            "wt_prune_machine",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&add, "worktree add");
    let wt_path = repo_dir.path().join("wt_prune_machine");
    let canonical = canon(&wt_path);
    fs::remove_dir_all(&wt_path).expect("failed to remove worktree directory before prune");

    let output = run_libra_command(&["--machine", "worktree", "prune"], repo_dir.path());
    assert_cli_success(&output, "machine worktree prune");
    assert!(
        output.stderr.is_empty(),
        "machine worktree prune should keep stderr clean: {}",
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
    assert_eq!(parsed["command"], "worktree.prune");
    assert_eq!(parsed["data"]["pruned_count"], 1);
    assert_eq!(
        parsed["data"]["pruned"][0],
        canonical.to_string_lossy().as_ref()
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_repair_json_reports_changed_state() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_repair_json", "--path", "wt_repair_json"])
        .await
        .expect("worktree add should succeed");

    let mut state = read_worktree_state();
    // Legacy unnamed duplicates can be repaired without discarding a logical
    // name. Named collisions must instead fail closed for operator review.
    state.schema_version = 3;
    for entry in &mut state.entries {
        entry.name = None;
    }
    let duplicate = state
        .entries
        .iter()
        .find(|w| w.path.ends_with("wt_repair_json"))
        .cloned()
        .expect("expected worktree entry for wt_repair_json");
    state.entries.push(duplicate);

    let state_path = util::storage_path().join("worktrees.json");
    let data = serde_json::to_string_pretty(&state)
        .expect("failed to serialize duplicated worktree state");
    fs::write(&state_path, data).expect("failed to overwrite worktrees.json with duplicates");

    let output = run_libra_command(
        &["--json", "worktree", "repair", "--confirm"],
        repo_dir.path(),
    );
    assert_cli_success(&output, "json worktree repair");
    assert!(
        output.stderr.is_empty(),
        "json worktree repair should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["command"], "worktree.repair");
    assert_eq!(parsed["data"]["changed"], true);
}

#[cfg(unix)]
#[test]
fn test_worktree_umount_json_reports_cleanup() {
    let temp = tempdir().expect("create temp dir");
    let cleanup_root = temp
        .path()
        .join("libra-task-worktree-fuse-29353-019ddec6-de60-7383");
    let workspace = cleanup_root.join("workspace");
    fs::create_dir_all(&workspace).expect("create task workspace");
    let canonical_cleanup_root = canon(&cleanup_root);
    let canonical_workspace = canon(&workspace);
    let cleanup_arg = cleanup_root.to_string_lossy().to_string();

    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "umount",
            cleanup_arg.as_str(),
            "--cleanup",
        ],
        temp.path(),
    );

    assert_cli_success(&output, "json worktree umount --cleanup");
    assert!(
        output.stderr.is_empty(),
        "json worktree umount should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["command"], "worktree.umount");
    assert_eq!(
        parsed["data"]["mountpoint"],
        canonical_workspace.to_string_lossy().as_ref()
    );
    assert_eq!(parsed["data"]["unmounted"], true);
    assert_eq!(parsed["data"]["cleanup_requested"], true);
    assert_eq!(
        parsed["data"]["cleanup_root"],
        canonical_cleanup_root.to_string_lossy().as_ref()
    );
    assert_eq!(parsed["data"]["cleanup_root_removed"], true);
    assert!(
        !cleanup_root.exists(),
        "cleanup should remove the task worktree root"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_lock_json_no_such_worktree_reports_invalid_target() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize state");
    let before_paths = worktree_paths();

    let output = run_libra_command(
        &["--json", "worktree", "lock", "--path", "missing-worktree"],
        repo_dir.path(),
    );

    let report = assert_worktree_error(&output, "LBR-CLI-003");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
    assert!(
        report.message.contains("no such worktree"),
        "error should identify missing worktree: {}",
        report.message
    );
    assert_eq!(
        worktree_paths(),
        before_paths,
        "failed lock must not mutate registry"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_remove_machine_rejects_main_with_stable_error() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize state");
    let before_paths = worktree_paths();
    let main_path = canon(repo_dir.path());
    let main_arg = main_path.to_string_lossy().to_string();

    let output = run_libra_command(
        &[
            "--machine",
            "worktree",
            "remove",
            "--path",
            main_arg.as_str(),
        ],
        repo_dir.path(),
    );

    let report = assert_worktree_error(&output, "LBR-CLI-003");
    assert!(
        report.message.contains("cannot remove main worktree"),
        "error should identify protected main worktree: {}",
        report.message
    );
    assert_eq!(
        worktree_paths(),
        before_paths,
        "failed main remove must not mutate registry"
    );
    assert!(main_path.is_dir(), "main worktree must remain on disk");
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_remove_json_rejects_locked_with_stable_error() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["add", "wt_locked_error", "--path", "wt_locked_error"])
        .await
        .expect("worktree add should succeed");
    exec_worktree(&["lock", "--path", "wt_locked_error"])
        .await
        .expect("worktree lock should succeed");
    let wt_path = repo_dir.path().join("wt_locked_error");
    let before_paths = worktree_paths();

    let output = run_libra_command(
        &["--json", "worktree", "remove", "--path", "wt_locked_error"],
        repo_dir.path(),
    );

    let report = assert_worktree_error(&output, "LBR-CLI-003");
    assert!(
        report.message.contains("cannot remove locked worktree"),
        "error should identify locked worktree: {}",
        report.message
    );
    assert_eq!(
        worktree_paths(),
        before_paths,
        "failed locked remove must not mutate registry"
    );
    assert!(wt_path.is_dir(), "locked worktree must remain on disk");
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_move_machine_destination_exists_reports_conflict() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["add", "wt_move_error", "--path", "wt_move_error"])
        .await
        .expect("worktree add should succeed");
    let src_path = repo_dir.path().join("wt_move_error");
    let dest_path = repo_dir.path().join("wt_move_dest_exists");
    fs::create_dir(&dest_path).expect("create destination collision");
    let before_paths = worktree_paths();

    let output = run_libra_command(
        &[
            "--machine",
            "worktree",
            "move",
            "--from-path",
            "wt_move_error",
            "--path",
            "wt_move_dest_exists",
        ],
        repo_dir.path(),
    );

    let report = assert_worktree_error(&output, "LBR-CONFLICT-002");
    assert_eq!(report.category, "conflict");
    assert!(
        report.message.contains("destination already exists"),
        "error should identify destination collision: {}",
        report.message
    );
    assert_eq!(
        worktree_paths(),
        before_paths,
        "failed move must not mutate registry"
    );
    assert!(src_path.is_dir(), "source worktree must remain on disk");
    assert!(
        dest_path.is_dir(),
        "destination collision directory must remain on disk"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_add_json_rejects_storage_path_as_invalid_target() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize state");
    let before_paths = worktree_paths();
    let inside_storage = util::storage_path().join("wt_inside_storage");
    let inside_arg = inside_storage.to_string_lossy().to_string();

    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "add",
            "inside-storage",
            "--path",
            inside_arg.as_str(),
        ],
        repo_dir.path(),
    );

    let report = assert_worktree_error(&output, "LBR-CLI-003");
    assert!(
        report.message.contains("reserved repository metadata")
            && report.message.contains("--path outside .libra"),
        "error should identify storage path refusal: {}",
        report.message
    );
    assert_eq!(
        worktree_paths(),
        before_paths,
        "failed add must not mutate registry"
    );
    assert!(
        !inside_storage.exists(),
        "failed add must not create the rejected worktree path"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_worktree_list_json_corrupt_state_reports_repo_corrupt() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize state");
    let state_path = util::storage_path().join("worktrees.json");
    fs::write(&state_path, b"{ invalid json").expect("failed to corrupt state file");
    let before = fs::read_to_string(&state_path).unwrap();

    let output = run_libra_command(&["--json", "worktree", "list"], repo_dir.path());

    let report = assert_worktree_error(&output, "LBR-REPO-002");
    assert_eq!(report.category, "repo");
    assert!(
        report.message.contains("worktree state") && report.message.contains("is corrupt"),
        "error should identify corrupt worktree state: {}",
        report.message
    );
    let after = fs::read_to_string(&state_path).unwrap();
    assert_eq!(
        after, before,
        "failed state load must not rewrite corrupted worktree state"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree add` creates a linked directory with a `.libra` storage link.
async fn test_worktree_add_creates_linked_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    let result = exec_worktree(&["add", "wt1", "--path", "wt1"]).await;
    assert!(result.is_ok(), "worktree add failed: {:?}", result.err());

    let wt_path = repo_dir.path().join("wt1");
    assert!(wt_path.is_dir(), "worktree directory should exist");

    let link = wt_path.join(".libra");
    assert!(
        link.exists(),
        ".libra storage link should exist in worktree"
    );
    let metadata = fs::symlink_metadata(&link).unwrap();
    assert!(
        metadata.file_type().is_symlink() || link.is_dir(),
        ".libra should be a directory symlink or a shared storage directory"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree add` stores a stable canonical path even if input uses a missing parent plus `..`.
async fn test_worktree_add_normalizes_missing_parent_with_dotdot() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_norm", "--path", "missing_parent/../wt_norm"])
        .await
        .expect("worktree add should succeed");

    let expected = canon(&repo_dir.path().join("wt_norm"));
    let state = read_worktree_state();
    let entry = state
        .entries
        .iter()
        .find(|w| w.path.ends_with("wt_norm"))
        .expect("state should contain the added worktree");
    assert_eq!(
        entry.path,
        expected.to_string_lossy().as_ref(),
        "stored worktree path should be canonical and normalized"
    );

    exec_worktree(&["lock", "--path", "wt_norm"])
        .await
        .expect("worktree lock should succeed");
    exec_worktree(&["unlock", "--path", "wt_norm"])
        .await
        .expect("worktree unlock should succeed");
    exec_worktree(&["remove", "--path", "wt_norm"])
        .await
        .expect("worktree remove should succeed");
}

/// `..` after a SYMLINK must be resolved the way the kernel resolves it:
/// with `a/link -> b/sub`, `worktree add a/link/../wt` belongs at `b/wt`.
/// A lexical `..` pass would pop `link` and silently create the worktree at
/// `a/wt` — a directory the user never named (plan-20260714 §C.7/§C.8: the
/// registry and the workspace store must agree on what "the same directory"
/// is, and both key on this resolution).
#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_worktree_add_resolves_dotdot_through_symlinked_parent() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    fs::create_dir_all(repo_dir.path().join("a")).unwrap();
    fs::create_dir_all(repo_dir.path().join("b/sub")).unwrap();
    std::os::unix::fs::symlink(
        repo_dir.path().join("b/sub"),
        repo_dir.path().join("a/link"),
    )
    .unwrap();

    exec_worktree(&["add", "wt_symlink", "--path", "a/link/../wt_symlink"])
        .await
        .expect("worktree add should succeed");

    let expected = canon(&repo_dir.path().join("b/wt_symlink"));
    let state = read_worktree_state();
    let entry = state
        .entries
        .iter()
        .find(|w| w.path.ends_with("wt_symlink"))
        .expect("state should contain the added worktree");
    assert_eq!(
        entry.path,
        expected.to_string_lossy().as_ref(),
        "the registry must record the kernel-resolved path, not a lexical one"
    );
    assert!(
        !repo_dir.path().join("a/wt_symlink").exists(),
        "a lexically collapsed path must never be created"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Adding with `../` must still allow later `lock/unlock/remove .` from inside that worktree.
async fn test_worktree_add_parent_relative_then_operate_with_dot_from_linked_worktree() {
    let root_dir = tempdir().unwrap();
    let repo_path = root_dir.path().join("repo");
    fs::create_dir_all(&repo_path).unwrap();
    test::setup_with_new_libra_in(&repo_path).await;

    let _guard_repo = test::ChangeDirGuard::new(&repo_path);
    exec_worktree(&["add", "wt_lock_dot", "--path", "../wt_lock_dot"])
        .await
        .expect("worktree add with parent-relative path should succeed");

    let linked = root_dir.path().join("wt_lock_dot");
    let _guard_linked = test::ChangeDirGuard::new(&linked);
    exec_worktree(&["lock", "--path", "."])
        .await
        .expect("worktree lock with '.' should resolve the registered entry");
    exec_worktree(&["unlock", "--path", "."])
        .await
        .expect("worktree unlock with '.' should resolve the registered entry");
    exec_worktree(&["remove", "--path", "."])
        .await
        .expect("worktree remove with '.' should resolve the registered entry");
}

#[tokio::test]
#[serial(cwd)]
/// Adding the same path via `../...` and absolute form should deduplicate to one canonical entry.
async fn test_worktree_add_parent_relative_and_absolute_path_are_equivalent() {
    let root_dir = tempdir().unwrap();
    let repo_path = root_dir.path().join("repo");
    fs::create_dir_all(&repo_path).unwrap();
    test::setup_with_new_libra_in(&repo_path).await;
    let _guard = test::ChangeDirGuard::new(&repo_path);

    exec_worktree(&["add", "wt_rel_abs", "--path", "../wt_rel_abs"])
        .await
        .expect("first worktree add should succeed");

    let abs_target = canon(&root_dir.path().join("wt_rel_abs"));
    let abs_target_str = abs_target.to_string_lossy().to_string();

    exec_worktree(&["add", "wt_rel_abs", "--path", abs_target_str.as_str()])
        .await
        .expect("second worktree add with absolute path should succeed");

    let paths = worktree_paths();
    let matches = paths
        .iter()
        .filter(|p| p.as_str() == abs_target.to_string_lossy().as_ref())
        .count();
    assert_eq!(
        matches, 1,
        "same worktree path should only be registered once"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Symlink inputs should be canonicalized to the real target path.
async fn test_worktree_add_symlink_path_is_canonicalized_to_real_path() {
    let root_dir = tempdir().unwrap();
    let repo_path = root_dir.path().join("repo");
    fs::create_dir_all(&repo_path).unwrap();
    test::setup_with_new_libra_in(&repo_path).await;
    let _guard = test::ChangeDirGuard::new(&repo_path);

    let real_target = root_dir.path().join("wt_real");
    fs::create_dir_all(&real_target).unwrap();
    let symlink_path = repo_path.join("wt_link");
    symlink(&real_target, &symlink_path).expect("failed to create symlink for test");

    exec_worktree(&["add", "wt_link", "--path", "wt_link"])
        .await
        .expect("worktree add through symlink should succeed");

    let real_canonical = canon(&real_target);
    let symlink_abs = canon(&symlink_path);
    assert_eq!(
        real_canonical, symlink_abs,
        "sanity check: symlink should resolve to real target"
    );

    let paths = worktree_paths();
    assert!(
        paths
            .iter()
            .any(|p| p.as_str() == real_canonical.to_string_lossy().as_ref()),
        "state should store canonical real path instead of symlink path"
    );

    exec_worktree(&["lock", "--path", "wt_link"])
        .await
        .expect("lock by symlink path should resolve the registered entry");
    exec_worktree(&["unlock", "--path", "wt_link"])
        .await
        .expect("unlock by symlink path should resolve the registered entry");
    exec_worktree(&["remove", "--path", "wt_link"])
        .await
        .expect("remove by symlink path should resolve the registered entry");
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Adding once through a symlinked parent and once through the real path should not create duplicates.
async fn test_worktree_add_symlink_and_real_path_are_deduplicated() {
    let root_dir = tempdir().unwrap();
    let repo_path = root_dir.path().join("repo");
    fs::create_dir_all(&repo_path).unwrap();
    test::setup_with_new_libra_in(&repo_path).await;
    let _guard = test::ChangeDirGuard::new(&repo_path);

    let real_parent = root_dir.path().join("real_parent");
    fs::create_dir_all(&real_parent).unwrap();
    let alias_parent = root_dir.path().join("alias_parent");
    symlink(&real_parent, &alias_parent).expect("failed to create symlink parent");

    let via_symlink = alias_parent.join("wt_dup_sym");
    let via_real = real_parent.join("wt_dup_sym");
    let via_symlink_str = via_symlink.to_string_lossy().to_string();
    let via_real_str = via_real.to_string_lossy().to_string();

    exec_worktree(&["add", "symlink-parent", "--path", via_symlink_str.as_str()])
        .await
        .expect("add via symlinked parent should succeed");
    exec_worktree(&["add", "symlink-parent", "--path", via_real_str.as_str()])
        .await
        .expect("add via real parent should not fail");

    let canonical = canon(&via_real);
    let paths = worktree_paths();
    let matches = paths
        .iter()
        .filter(|p| p.as_str() == canonical.to_string_lossy().as_ref())
        .count();
    assert_eq!(
        matches, 1,
        "symlink and real paths should deduplicate to one canonical worktree entry"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Adding into an existing non-empty directory is rejected and preserves local files.
async fn test_worktree_add_rejects_existing_non_empty_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    test::ensure_file("a.txt", Some("repo-version"));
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
    exec_commit(&["-m", "initial"])
        .await
        .expect("initial commit should succeed");

    let wt_path = repo_dir.path().join("wt_non_empty");
    fs::create_dir_all(&wt_path).expect("failed to create pre-existing worktree target");
    fs::write(wt_path.join("a.txt"), b"local-data")
        .expect("failed to seed pre-existing target content");

    assert!(
        exec_worktree(&["add", "wt_non_empty", "--path", "wt_non_empty"])
            .await
            .is_err(),
        "adding worktree to non-empty directory should fail"
    );

    assert!(
        !wt_path.join(".libra").exists(),
        "rejected add should not create .libra link in non-empty target"
    );
    let preserved =
        fs::read_to_string(wt_path.join("a.txt")).expect("target file should still exist");
    assert_eq!(
        preserved, "local-data",
        "rejected add should preserve existing directory contents"
    );

    let canonical_target = canon(&wt_path);
    let paths = worktree_paths();
    assert!(
        !paths
            .iter()
            .any(|p| p == canonical_target.to_string_lossy().as_ref()),
        "rejected add should not register the non-empty target as a worktree"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Duplicate `worktree add` should not recreate a missing directory when the path is already registered.
async fn test_worktree_add_duplicate_registered_path_does_not_create_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_dup", "--path", "wt_dup"])
        .await
        .expect("initial worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_dup");
    assert!(wt_path.is_dir());

    fs::remove_dir_all(&wt_path).expect("failed to remove existing worktree directory");
    assert!(!wt_path.exists(), "worktree directory should be missing");

    let before_paths = worktree_paths();
    exec_worktree(&["add", "wt_dup", "--path", "wt_dup"])
        .await
        .expect("duplicate worktree add command itself should not fail");
    let after_paths = worktree_paths();

    assert_eq!(
        before_paths, after_paths,
        "duplicate add should not mutate registered worktree state"
    );
    assert!(
        !wt_path.exists(),
        "duplicate add should not create a new directory for an already registered path"
    );
}

#[tokio::test]
#[serial(cwd)]
/// If population fails after writing the link file, `worktree add` rolls back partial artifacts.
async fn test_worktree_add_rolls_back_link_on_restore_failure() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    test::ensure_file("conflict/file.txt", Some("v1"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict/file.txt".to_string()],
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
    exec_commit(&["-m", "initial"])
        .await
        .expect("initial commit should succeed");

    let wt_path = repo_dir.path().join("wt_restore_fail");
    fs::create_dir_all(&wt_path).expect("failed to create existing target directory");
    fs::write(wt_path.join("conflict"), b"blocking file")
        .expect("failed to create conflicting path in target");

    assert!(
        exec_worktree(&["add", "wt_restore_fail", "--path", "wt_restore_fail"])
            .await
            .is_err(),
        "adding worktree with conflicting file should fail"
    );

    assert!(
        !wt_path.join(".libra").exists(),
        "failed restore should remove the partial .libra link"
    );

    let canonical_target = canon(&wt_path);
    let paths = worktree_paths();
    assert!(
        !paths
            .iter()
            .any(|p| p == canonical_target.to_string_lossy().as_ref()),
        "failed restore should not register the worktree in state"
    );
    assert!(
        wt_path.join("conflict").is_file(),
        "pre-existing target content should be preserved on rollback"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// If state persistence fails after restore, rollback removes partially restored files in an existing target.
async fn test_worktree_add_rolls_back_populated_files_when_state_save_fails() {
    if skip_permission_denied_test_if_root(
        "test_worktree_add_rolls_back_populated_files_when_state_save_fails",
    ) {
        return;
    }

    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    test::ensure_file("tracked.txt", Some("v1"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
    exec_commit(&["-m", "initial"])
        .await
        .expect("initial commit should succeed");

    let wt_path = repo_dir.path().join("wt_state_save_fail");
    fs::create_dir_all(&wt_path).expect("failed to create existing empty target");

    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize worktree state");
    assert!(
        util::storage_path().join("worktrees.json").exists(),
        "worktrees.json should exist before forcing save_state failure"
    );

    let storage_dir = util::storage_path();
    let original_mode = fs::metadata(&storage_dir)
        .expect("failed to stat storage directory")
        .permissions()
        .mode();
    let mut read_only = fs::metadata(&storage_dir)
        .expect("failed to stat storage directory")
        .permissions();
    read_only.set_mode(original_mode & !0o222);
    fs::set_permissions(&storage_dir, read_only)
        .expect("failed to set storage directory read-only");

    assert!(
        exec_worktree(&["add", "wt_state_save_fail", "--path", "wt_state_save_fail"])
            .await
            .is_err(),
        "adding worktree with unwritable state should fail"
    );

    let mut restore_mode = fs::metadata(&storage_dir)
        .expect("failed to stat storage directory")
        .permissions();
    restore_mode.set_mode(original_mode);
    fs::set_permissions(&storage_dir, restore_mode)
        .expect("failed to restore storage directory permissions");

    assert!(
        !wt_path.join(".libra").exists(),
        "failed save_state should remove the partial .libra link"
    );
    assert!(
        fs::read_dir(&wt_path)
            .expect("target directory should still exist")
            .next()
            .is_none(),
        "rollback should clear partially restored files from existing target directory"
    );

    let canonical_target = canon(&wt_path);
    let paths = worktree_paths();
    assert!(
        !paths
            .iter()
            .any(|p| p == canonical_target.to_string_lossy().as_ref()),
        "failed save_state should not register the worktree in state"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
/// Cross-filesystem moves refuse without copying or unregistering the source.
async fn test_worktree_move_across_filesystems_is_refused() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_cross_src", "--path", "wt_cross_src"])
        .await
        .expect("worktree add should succeed");
    let src_path = repo_dir.path().join("wt_cross_src");
    assert!(src_path.is_dir());

    let other_fs_dir = match tempfile::tempdir_in("/tmp") {
        Ok(d) => d,
        Err(_) => return, // Environment does not allow creating this probe directory.
    };

    let repo_dev = fs::metadata(repo_dir.path()).unwrap().dev();
    let other_dev = fs::metadata(other_fs_dir.path()).unwrap().dev();
    if repo_dev == other_dev {
        return; // Not a cross-filesystem setup on this machine; skip.
    }

    let dest_path = other_fs_dir.path().join("wt_cross_dest");
    let dest_str = dest_path.to_string_lossy().to_string();
    let result = exec_worktree(&[
        "move",
        "--from-path",
        "wt_cross_src",
        "--path",
        dest_str.as_str(),
    ])
    .await;
    assert!(result.is_err(), "cross-filesystem move must be refused");

    let canonical_repo = canon(repo_dir.path());
    let canonical_source = canon(&src_path);
    let after_paths = worktree_paths();
    assert_eq!(
        vec![
            canonical_repo.to_string_lossy().to_string(),
            canonical_source.to_string_lossy().to_string(),
        ],
        after_paths,
        "cross-filesystem refusal must keep the source registration"
    );
    assert!(src_path.exists());
    assert!(!dest_path.exists());
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn wd_umount_cleanup_rejects_managed_prefix_before_unmount() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let managed = repo_dir
        .path()
        .join(".libra/worktree/fuse/libra-task-worktree-fuse-collision");
    let workspace = managed.join("workspace");
    let upper = managed.join("upper");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&upper).unwrap();
    fs::write(upper.join("sentinel"), b"keep").unwrap();

    let result = exec_worktree(&["umount", workspace.to_str().unwrap(), "--cleanup"]).await;
    assert!(result.is_err(), "named FUSE storage must fail preflight");
    assert_eq!(fs::read(upper.join("sentinel")).unwrap(), b"keep");
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial(cwd)]
async fn wd_move_cross_device_refuses_without_copy() {
    use std::os::unix::fs::symlink;

    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["add", "wt_partial_src", "--path", "wt_partial_src"])
        .await
        .unwrap();
    let source = repo_dir.path().join("wt_partial_src");
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if fs::metadata(repo_dir.path()).unwrap().dev() == fs::metadata(other.path()).unwrap().dev() {
        return;
    }
    let destination = other.path().join("wt_destination");
    let sibling = other.path().join("wt_partial_src");
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("sentinel"), b"unrelated").unwrap();
    let outside = repo_dir.path().join("outside.txt");
    fs::write(&outside, b"outside").unwrap();
    symlink(&outside, source.join("tracked-link")).unwrap();

    let result = exec_worktree(&[
        "move",
        "--from-path",
        "wt_partial_src",
        "--path",
        destination.to_str().unwrap(),
    ])
    .await;
    assert!(result.is_err(), "cross-device rename must refuse safely");
    assert!(!destination.exists(), "refusal must not publish a copy");
    assert_eq!(fs::read(sibling.join("sentinel")).unwrap(), b"unrelated");
    assert_eq!(fs::read_dir(&sibling).unwrap().count(), 1);
    assert_eq!(
        worktree_paths()[1],
        canon(&source).to_string_lossy().to_string()
    );
    assert_eq!(fs::read_link(source.join("tracked-link")).unwrap(), outside);
}

#[tokio::test]
#[serial(cwd)]
/// Corrupted `worktrees.json` should fail commands gracefully without mutating state or creating directories.
async fn test_worktree_corrupted_state_file_is_handled_without_side_effects() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize state first");

    let state_path = util::storage_path().join("worktrees.json");
    fs::write(&state_path, b"{ invalid json").expect("failed to corrupt state file");
    let before = fs::read_to_string(&state_path).unwrap();

    assert!(
        exec_worktree(&["list"]).await.is_err(),
        "listing worktrees with corrupt state should fail"
    );

    let after = fs::read_to_string(&state_path).unwrap();
    assert_eq!(
        before, after,
        "failed state load should not rewrite corrupted worktree state"
    );

    let new_path = repo_dir.path().join("wt_from_corrupt");
    assert!(!new_path.exists());
    assert!(
        exec_worktree(&["add", "wt_from_corrupt", "--path", "wt_from_corrupt"])
            .await
            .is_err(),
        "adding worktree with corrupt state should fail"
    );
    assert!(
        !new_path.exists(),
        "add should not create target directory when worktree state cannot be loaded"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Basic lock/unlock/remove happy path for a non-main worktree.
async fn test_worktree_lock_unlock_and_remove() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt2", "--path", "wt2"])
        .await
        .expect("worktree add should succeed");

    exec_worktree(&["lock", "--path", "wt2"])
        .await
        .expect("worktree lock should succeed");

    exec_worktree(&["unlock", "--path", "wt2"])
        .await
        .expect("worktree unlock should succeed");

    exec_worktree(&["remove", "--path", "wt2"])
        .await
        .expect("worktree remove should succeed");
}

#[tokio::test]
#[serial(cwd)]
/// Creating a worktree must not disturb existing staged changes in the index.
async fn test_worktree_add_does_not_reset_index() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    test::ensure_file("tracked.txt", Some("v1"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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

    exec_commit(&["-m", "initial"])
        .await
        .expect("initial commit should succeed");

    test::ensure_file("tracked.txt", Some("v2"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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

    let staged_before = changes_to_be_committed().await;
    assert!(
        staged_before
            .modified
            .iter()
            .any(|p| p.to_str().unwrap() == "tracked.txt"),
        "tracked.txt should be staged before worktree add"
    );

    exec_worktree(&["add", "wt_index", "--path", "wt_index"])
        .await
        .expect("worktree add should succeed even when index has staged changes");

    let staged_after = changes_to_be_committed().await;
    assert!(
        staged_after
            .modified
            .iter()
            .any(|p| p.to_str().unwrap() == "tracked.txt"),
        "tracked.txt should remain staged after worktree add"
    );
}

#[tokio::test]
#[serial(cwd)]
/// New worktree population should use `HEAD` content instead of staged index-only updates.
async fn test_worktree_add_populates_from_head_not_staged_index() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    test::ensure_file("tracked.txt", Some("v1"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
    exec_commit(&["-m", "initial"])
        .await
        .expect("initial commit should succeed");

    test::ensure_file("tracked.txt", Some("v2"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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

    exec_worktree(&["add", "wt_head_content", "--path", "wt_head_content"])
        .await
        .expect("worktree add should succeed");

    let linked_content =
        fs::read_to_string(repo_dir.path().join("wt_head_content").join("tracked.txt")).unwrap();
    assert_eq!(
        linked_content, "v1",
        "new worktree should be populated from HEAD, not staged index updates"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree list` should include both main and added worktrees and be read-only.
async fn test_worktree_list_includes_main_and_added_worktrees() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_list", "--path", "wt_list"])
        .await
        .expect("worktree add should succeed");

    let before_paths = worktree_paths();
    assert!(
        before_paths.iter().any(|p| p.ends_with("wt_list")),
        "state should contain the added worktree"
    );

    exec_worktree(&["list"])
        .await
        .expect("worktree list should succeed");

    let after_paths = worktree_paths();
    assert_eq!(
        before_paths.len(),
        after_paths.len(),
        "worktree list should not mutate state"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Moving an unlocked, non-main worktree updates both the filesystem and state.
async fn test_worktree_move_moves_unlocked_non_main_worktree() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    let src = repo_dir.path().join("wt_move_src");
    let dest = repo_dir.path().join("wt_move_dest");
    exec_worktree(&["add", "wt_move_src", "--path", "wt_move_src"])
        .await
        .expect("worktree add should succeed");

    assert!(
        src.is_dir(),
        "source directory should exist after worktree add"
    );
    assert!(!dest.exists());

    let src_canonical = canon(&src);

    exec_worktree(&[
        "move",
        "--from-path",
        "wt_move_src",
        "--path",
        "wt_move_dest",
    ])
    .await
    .expect("worktree move should succeed");

    assert!(!src.exists(), "source directory should be moved away");
    assert!(dest.is_dir(), "destination directory should be created");

    let dest_canonical = canon(&dest);
    let paths = worktree_paths();
    assert!(
        paths
            .iter()
            .any(|p| p == dest_canonical.to_string_lossy().as_ref()),
        "state should contain moved worktree path"
    );
    assert!(
        !paths
            .iter()
            .any(|p| p == src_canonical.to_string_lossy().as_ref()),
        "state should not contain old worktree path"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Moving the main worktree is rejected without creating or registering a destination.
async fn test_worktree_move_main_is_rejected_without_side_effects() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should initialize worktree state");

    let before_paths = worktree_paths();
    let main_path = canon(repo_dir.path());
    assert!(
        before_paths
            .iter()
            .any(|p| p == main_path.to_string_lossy().as_ref()),
        "state should contain main worktree entry"
    );

    let dest = repo_dir.path().join("moved_main");
    assert!(!dest.exists());

    assert!(
        exec_worktree(&["move", "--from-path", ".", "--path", "moved_main"])
            .await
            .is_err(),
        "moving main worktree should fail"
    );

    assert!(
        !dest.exists(),
        "moving main worktree should not create destination directory"
    );

    let after_paths = worktree_paths();
    assert!(
        after_paths
            .iter()
            .any(|p| p == main_path.to_string_lossy().as_ref()),
        "main worktree should still be present after failed move"
    );
    assert!(
        !after_paths
            .iter()
            .any(|p| p == dest.to_string_lossy().as_ref()),
        "failed move should not register destination as worktree"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Moving a locked worktree is rejected without changing its path or lock state.
async fn test_worktree_move_locked_is_rejected_without_side_effects() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    let src = repo_dir.path().join("wt_locked");
    let dest = repo_dir.path().join("wt_locked_moved");
    exec_worktree(&["add", "wt_locked", "--path", "wt_locked"])
        .await
        .expect("worktree add should succeed");

    exec_worktree(&["lock", "--path", "wt_locked"])
        .await
        .expect("worktree lock should succeed");

    assert!(src.is_dir());
    assert!(!dest.exists());

    let src_canonical = canon(&src);

    assert!(
        exec_worktree(&[
            "move",
            "--from-path",
            "wt_locked",
            "--path",
            "wt_locked_moved"
        ])
        .await
        .is_err(),
        "moving locked worktree should fail"
    );

    assert!(
        src.is_dir(),
        "locked worktree directory should remain at original location"
    );
    assert!(
        !dest.exists(),
        "locked worktree move should not create destination directory"
    );

    let state = read_worktree_state();
    let locked_entry = state
        .entries
        .into_iter()
        .find(|w| w.path == src_canonical.to_string_lossy())
        .expect("locked worktree entry should still exist");
    assert!(locked_entry.locked, "worktree should remain locked");
}

#[tokio::test]
#[serial(cwd)]
/// Moving a worktree onto an existing worktree path is rejected without mutation.
async fn test_worktree_move_rejects_duplicate_destination() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_a", "--path", "wt_a"])
        .await
        .expect("first worktree add should succeed");
    exec_worktree(&["add", "wt_b", "--path", "wt_b"])
        .await
        .expect("second worktree add should succeed");

    let src = repo_dir.path().join("wt_a");
    let dest = repo_dir.path().join("wt_b");
    assert!(src.is_dir());
    assert!(dest.is_dir());

    let before_paths = worktree_paths();

    assert!(
        exec_worktree(&["move", "--from-path", "wt_a", "--path", "wt_b"])
            .await
            .is_err(),
        "moving worktree to occupied path should fail"
    );

    assert!(
        src.is_dir(),
        "move to existing worktree should keep source directory"
    );
    assert!(dest.is_dir(), "destination directory should remain");

    let after_paths = worktree_paths();
    assert_eq!(
        before_paths.len(),
        after_paths.len(),
        "duplicate-destination move should not change number of registered worktrees"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Moving a worktree into `.libra` storage is rejected without mutating filesystem or state.
async fn test_worktree_move_rejects_destination_inside_storage() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_storage_src", "--path", "wt_storage_src"])
        .await
        .expect("worktree add should succeed");

    let src = repo_dir.path().join("wt_storage_src");
    let blocked_dest = repo_dir.path().join(".libra").join("moved_inside_storage");
    assert!(src.is_dir());
    assert!(!blocked_dest.exists());

    let before_paths = worktree_paths();

    assert!(
        exec_worktree(&[
            "move",
            "--from-path",
            "wt_storage_src",
            "--path",
            ".libra/moved_inside_storage"
        ])
        .await
        .is_err(),
        "moving worktree into storage should fail"
    );

    assert!(
        src.is_dir(),
        "source directory should remain after rejected move into storage"
    );
    assert!(
        !blocked_dest.exists(),
        "destination inside storage should not be created"
    );

    let after_paths = worktree_paths();
    assert_eq!(
        before_paths, after_paths,
        "rejected move into storage should not mutate worktree registry"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree prune` removes missing non-main worktrees from the registry.
async fn test_worktree_prune_removes_missing_non_main_worktrees() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_prune", "--path", "wt_prune"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_prune");
    assert!(wt_path.is_dir());

    fs::remove_dir_all(&wt_path).expect("failed to remove worktree directory");
    assert!(
        !wt_path.exists(),
        "worktree directory should be removed before prune"
    );

    let before_paths = worktree_paths();

    exec_worktree(&["prune"])
        .await
        .expect("worktree prune should succeed");

    let after_paths = worktree_paths();
    assert!(
        after_paths.len() < before_paths.len(),
        "prune should remove missing non-main worktrees"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree prune` removes a worktree whose directory outlives its metadata.
async fn test_worktree_prune_removes_worktree_with_missing_metadata() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_prune_metadata", "--path", "wt_prune_metadata"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_prune_metadata");
    let canonical = canon(&wt_path).to_string_lossy().to_string();
    let metadata_path = wt_path.join(".libra");
    assert!(metadata_path.is_dir());
    fs::remove_dir_all(&metadata_path).expect("failed to remove worktree metadata");
    assert!(wt_path.is_dir());
    assert!(!metadata_path.exists());

    exec_worktree(&["prune"])
        .await
        .expect("worktree prune should succeed");

    let state = read_worktree_state();
    assert!(
        !state.entries.iter().any(|entry| entry.path == canonical),
        "worktree with missing .libra metadata should be removed from the registry"
    );
    assert!(
        wt_path.is_dir(),
        "prune should leave the remaining worktree directory in place"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree prune` keeps locked worktrees even when their directories are missing.
async fn test_worktree_prune_keeps_locked_worktrees() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_locked_prune", "--path", "wt_locked_prune"])
        .await
        .expect("worktree add should succeed");
    exec_worktree(&["lock", "--path", "wt_locked_prune"])
        .await
        .expect("worktree lock should succeed");

    let wt_path = repo_dir.path().join("wt_locked_prune");
    let canonical = canon(&wt_path).to_string_lossy().to_string();
    fs::remove_dir_all(&wt_path).expect("failed to remove locked worktree directory");

    exec_worktree(&["prune"])
        .await
        .expect("worktree prune should succeed");

    let state = read_worktree_state();
    let locked_entry = state
        .entries
        .into_iter()
        .find(|w| w.path == canonical)
        .expect("locked worktree should remain registered");
    assert!(locked_entry.locked, "locked worktree should remain locked");
}

#[tokio::test]
#[serial(cwd)]
/// Removing a locked worktree is rejected without changing state or directory.
async fn test_worktree_remove_locked_is_rejected_without_side_effects() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_for_remove", "--path", "wt_for_remove"])
        .await
        .expect("worktree add should succeed");
    exec_worktree(&["lock", "--path", "wt_for_remove"])
        .await
        .expect("worktree lock should succeed");

    let wt_path = repo_dir.path().join("wt_for_remove");
    assert!(wt_path.is_dir());

    let before_paths = worktree_paths();

    assert!(
        exec_worktree(&["remove", "--path", "wt_for_remove"])
            .await
            .is_err(),
        "removing locked worktree should fail"
    );

    assert!(
        wt_path.is_dir(),
        "locked worktree directory should still exist after failed remove"
    );

    let after_paths = worktree_paths();
    assert_eq!(
        before_paths.len(),
        after_paths.len(),
        "removing locked worktree should not change number of registered worktrees"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree repair` removes legacy unnamed duplicates of the same path.
async fn test_worktree_repair_deduplicates_entries() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_repair", "--path", "wt_repair"])
        .await
        .expect("worktree add should succeed");

    let mut state = read_worktree_state();
    state.schema_version = 3;
    for entry in &mut state.entries {
        entry.name = None;
    }
    let duplicate = state
        .entries
        .iter()
        .find(|w| w.path.ends_with("wt_repair"))
        .cloned()
        .expect("expected worktree entry for wt_repair");
    state.entries.push(duplicate);

    let state_path = util::storage_path().join("worktrees.json");
    let data = serde_json::to_string_pretty(&state)
        .expect("failed to serialize duplicated worktree state");
    fs::write(&state_path, data).expect("failed to overwrite worktrees.json with duplicates");

    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should succeed");

    let repaired = read_worktree_state();
    let paths: Vec<String> = repaired.entries.iter().map(|w| w.path.clone()).collect();
    let unique_paths = paths
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        unique_paths.len(),
        paths.len(),
        "repair should remove duplicate worktree entries"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree repair` persists main-flag fixes even when there are no duplicate paths.
async fn test_worktree_repair_persists_main_flag_fix_without_duplicates() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_main_fix", "--path", "wt_main_fix"])
        .await
        .expect("worktree add should succeed");

    let mut state = read_worktree_state();
    for w in &mut state.entries {
        w.is_main = false;
    }

    let state_path = util::storage_path().join("worktrees.json");
    let data = serde_json::to_string_pretty(&state)
        .expect("failed to serialize worktree state with broken main flags");
    fs::write(&state_path, data).expect("failed to overwrite worktrees.json");

    exec_worktree(&["repair", "--confirm"])
        .await
        .expect("worktree repair should succeed");

    let repaired = read_worktree_state();
    let main_entries: Vec<_> = repaired.entries.iter().filter(|w| w.is_main).collect();
    assert_eq!(
        main_entries.len(),
        1,
        "repair should persist exactly one main worktree flag"
    );
    assert_eq!(
        main_entries[0].path,
        canon(repo_dir.path()).to_string_lossy(),
        "repair should persist the original repository root as main"
    );
}

#[tokio::test]
#[serial(cwd)]
/// The main worktree flag remains unique and anchored to the original repo root.
async fn test_worktree_main_flag_remains_single_and_stable() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;

    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    exec_worktree(&["add", "wt_main", "--path", "wt_main"])
        .await
        .expect("worktree add should succeed");

    let repo_main = canon(repo_dir.path());

    let wt_path = repo_dir.path().join("wt_main");
    let _guard_wt = test::ChangeDirGuard::new(&wt_path);
    exec_worktree(&["list"])
        .await
        .expect("worktree list from linked worktree should succeed");

    let state = read_worktree_state();
    let main_entries: Vec<_> = state.entries.iter().filter(|w| w.is_main).collect();
    assert_eq!(
        main_entries.len(),
        1,
        "there should be exactly one main worktree entry"
    );
    assert_eq!(
        main_entries[0].path,
        repo_main.to_string_lossy(),
        "main worktree entry should remain the original repo directory"
    );
}

// ── C5 surface tests: `worktree remove --delete-dir` ──────────────────────────────────────

#[cfg(windows)]
#[test]
fn worktree_repair_index_paths_rewrites_legacy_windows_keys() {
    use git_internal::{hash::HashKind, internal::index::Index};

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let nested = root.join("alpha/beta");
    fs::create_dir_all(&nested).expect("nested directories");
    fs::write(nested.join("file.txt"), "contents").expect("nested file");
    assert_cli_success(
        &run_libra_command(&["add", "alpha/beta/file.txt"], root),
        "stage nested file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested", "--no-verify"], root),
        "commit nested file",
    );

    let index_path = root.join(".libra/index");
    let mut index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index");
    let mut entry = index
        .remove("alpha/beta/file.txt", 0)
        .expect("canonical entry");
    entry.name = r"alpha\beta\file.txt".to_string();
    entry.flags.name_length = entry.name.len() as u16;
    index.add(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save legacy index");

    let dry_run = run_libra_command(&["worktree", "repair", "--index-paths", "--dry-run"], root);
    assert_cli_success(&dry_run, "preview index path repair");
    assert!(
        String::from_utf8_lossy(&dry_run.stdout).contains("Would rewrite 1"),
        "{}",
        String::from_utf8_lossy(&dry_run.stdout)
    );
    let still_legacy =
        Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("reload legacy index");
    assert!(still_legacy.get(r"alpha\beta\file.txt", 0).is_some());

    let repaired = run_libra_command(&["worktree", "repair", "--index-paths", "--confirm"], root);
    assert_cli_success(&repaired, "repair index paths");
    let repaired_index =
        Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("reload repaired index");
    assert!(repaired_index.get("alpha/beta/file.txt", 0).is_some());
    assert!(repaired_index.get(r"alpha\beta\file.txt", 0).is_none());
    assert_cli_success(&run_libra_command(&["status"], root), "status after repair");
}

#[cfg(not(windows))]
#[test]
fn worktree_repair_index_paths_is_refused_on_unix() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(
        &["worktree", "repair", "--index-paths", "--dry-run"],
        repo.path(),
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("applies only on Windows"), "{stderr}");
}

/// Default `worktree remove` (no flag) preserves the directory on disk.
#[tokio::test]
#[serial(cwd)]
async fn test_worktree_remove_default_keeps_disk_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_keep", "--path", "wt_keep"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_keep");
    assert!(wt_path.is_dir());

    exec_worktree(&["remove", "--path", "wt_keep"])
        .await
        .expect("worktree remove (default) should succeed");

    assert!(
        wt_path.is_dir(),
        "default remove must preserve the directory on disk"
    );
    // W3-s1b: the entry is RETAINED in `detached_from_registry` state (its
    // scoped rows and directory are preserved) rather than dropped.
    let state = read_worktree_state();
    let detached = state
        .entries
        .iter()
        .find(|w| w.path.ends_with("wt_keep"))
        .expect("detached entry retained");
    assert!(!detached.is_main);
    assert!(
        wt_path
            .join(".libra")
            .join("detached_from_registry")
            .exists(),
        "detach writes the fail-closed marker"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree remove --json` reports that the registry entry was removed while the directory remained.
async fn test_worktree_remove_json_reports_kept_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_keep_json", "--path", "wt_keep_json"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_keep_json");
    let canonical = canon(&wt_path);
    let output = run_libra_command(
        &["--json", "worktree", "remove", "--path", "wt_keep_json"],
        repo_dir.path(),
    );
    assert_cli_success(&output, "json worktree remove");
    assert!(
        output.stderr.is_empty(),
        "json worktree remove should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "worktree.remove");
    assert_eq!(parsed["data"]["path"], canonical.to_string_lossy().as_ref());
    assert_eq!(parsed["data"]["registry_removed"], false);
    assert_eq!(parsed["data"]["disk_directory_deleted"], false);
    assert_eq!(parsed["data"]["detached"], true, "keep-dir remove detaches");
    assert!(
        wt_path.is_dir(),
        "json remove without --delete-dir must keep directory"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree remove --delete-dir` removes both the registry entry and the
/// on-disk directory when the worktree is clean.
async fn test_worktree_remove_with_delete_dir_clean_path() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_delete", "--path", "wt_delete"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_delete");
    assert!(wt_path.is_dir());

    exec_worktree(&["remove", "--delete-dir", "--path", "wt_delete"])
        .await
        .expect("worktree remove --delete-dir on a clean worktree should succeed");

    assert!(
        !wt_path.exists(),
        "--delete-dir must remove the directory on disk"
    );
    let paths = worktree_paths();
    assert!(
        !paths.iter().any(|p| p.ends_with("wt_delete")),
        "registry should no longer track wt_delete, paths: {paths:?}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree remove --delete-dir --machine` reports single-line JSON and deletes the directory.
async fn test_worktree_remove_machine_reports_deleted_directory() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_delete_machine", "--path", "wt_delete_machine"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_delete_machine");
    let canonical = canon(&wt_path);
    let output = run_libra_command(
        &[
            "--machine",
            "worktree",
            "remove",
            "--delete-dir",
            "--path",
            "wt_delete_machine",
        ],
        repo_dir.path(),
    );
    assert_cli_success(&output, "machine worktree remove --delete-dir");
    assert!(
        output.stderr.is_empty(),
        "machine worktree remove should keep stderr clean: {}",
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
    assert_eq!(parsed["command"], "worktree.remove");
    assert_eq!(parsed["data"]["path"], canonical.to_string_lossy().as_ref());
    assert_eq!(parsed["data"]["registry_removed"], true);
    assert_eq!(parsed["data"]["disk_directory_deleted"], true);
    assert!(
        !wt_path.exists(),
        "machine remove --delete-dir must delete directory"
    );
}

#[tokio::test]
#[serial(cwd)]
/// `worktree remove --delete-dir` refuses dirty worktrees and leaves both disk and registry intact.
async fn test_worktree_remove_with_delete_dir_dirty_path_is_rejected() {
    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());

    exec_worktree(&["add", "wt_dirty_delete", "--path", "wt_dirty_delete"])
        .await
        .expect("worktree add should succeed");

    let wt_path = repo_dir.path().join("wt_dirty_delete");
    fs::write(wt_path.join("dirty.txt"), "dirty\n").expect("failed to dirty worktree");

    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "remove",
            "--delete-dir",
            "--path",
            "wt_dirty_delete",
        ],
        repo_dir.path(),
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "dirty --delete-dir must fail"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let report: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(report["ok"], false);
    assert_eq!(report["error_code"], "LBR-CONFLICT-002");
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot delete dirty worktree")),
        "error should explain dirty worktree refusal: {report}",
    );

    assert!(
        wt_path.is_dir(),
        "dirty rejected --delete-dir must keep the directory on disk"
    );
    let paths = worktree_paths();
    assert!(
        paths.iter().any(|p| p.ends_with("wt_dirty_delete")),
        "dirty rejected --delete-dir must keep registry entry, paths: {paths:?}"
    );
}

#[test]
fn worktree_list_porcelain_emits_attribute_lines() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let out = run_libra_command(&["worktree", "list", "--porcelain"], p);
    assert_cli_success(&out, "worktree list --porcelain");
    let text = String::from_utf8_lossy(&out.stdout);

    // Git-style porcelain: a `worktree <path>` line, this worktree's own
    // `HEAD <sha>` line, and — since the main worktree is on a branch — a
    // `branch refs/heads/<name>` line, terminated by a blank line (Part C
    // §C.3.3: each worktree reports its own HEAD, not a shared one).
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    assert!(
        first.starts_with("worktree "),
        "first line is `worktree <path>`: {text:?}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("HEAD ")),
        "the worktree's HEAD line is present: {text:?}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("branch refs/heads/")),
        "the main worktree's branch line is present: {text:?}"
    );
    assert!(
        text.ends_with("\n\n"),
        "entry is terminated by a blank line: {text:?}"
    );
}

/// FM-01 (M-MAT T8): `worktree add` checks out the linked worktree with the
/// entry's execute bit.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_worktree_add_preserves_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let repo_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let script = repo_dir.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], repo_dir.path()),
        "stage script",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "executable", "--no-verify"],
            repo_dir.path(),
        ),
        "commit script",
    );
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "wt_mode", "--path", "wt_mode"],
            repo_dir.path(),
        ),
        "worktree add",
    );

    let output = run_libra_command(&["--json", "worktree", "list"], repo_dir.path());
    assert_cli_success(&output, "worktree list");
    let parsed = parse_json_stdout(&output);
    let linked_path = parsed["data"]["worktrees"]
        .as_array()
        .expect("worktrees array")
        .iter()
        .find(|entry| entry["is_main"] == false)
        .and_then(|entry| entry["path"].as_str())
        .expect("linked worktree path")
        .to_string();
    let linked_script = std::path::Path::new(&linked_path).join("run.sh");
    assert_eq!(
        std::fs::symlink_metadata(&linked_script)
            .expect("linked script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "worktree add must materialize the execute bit"
    );
}

/// Default destinations are anchored to common storage even when creation
/// starts in a source subdirectory or another linked worktree.
#[test]
fn named_worktree_defaults_use_common_storage_from_every_scope() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let nested = main.join("source/subdirectory");
    fs::create_dir_all(&nested).expect("source subdirectory");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "from-main"], main),
        "default add from main",
    );
    let first = main.join(".libra/worktree/linked/from-main");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "from-subdirectory"], &nested),
        "default add from a source subdirectory",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "from-linked"], &first),
        "default add from another linked worktree",
    );
    for name in ["from-main", "from-subdirectory", "from-linked"] {
        let expected = main.join(".libra/worktree/linked").join(name);
        assert!(expected.join(".libra/commondir").is_file());
        assert_eq!(
            fs::read_to_string(expected.join("tracked.txt")).unwrap(),
            "tracked\n"
        );
        assert!(
            !main.join(name).exists(),
            "no cwd-relative destination for {name}"
        );
        assert!(!nested.join(name).exists());
        assert!(!first.join(".libra/worktree/linked").join(name).exists());
    }
    let listed = run_libra_command(&["--json", "worktree", "list"], main);
    assert_cli_success(&listed, "named worktree list");
    let data = parse_json_stdout(&listed);
    assert_eq!(data["data"]["schema_version"], 2);
    for name in ["from-main", "from-subdirectory", "from-linked"] {
        let entry = data["data"]["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .expect("named list entry");
        let expected = canon(&main.join(".libra/worktree/linked").join(name));
        assert_eq!(entry["path"], expected.to_string_lossy().as_ref());
        assert_eq!(entry["is_main"], false);
    }
    let branch = run_libra_command(&["branch", "--list"], main);
    assert_cli_success(&branch, "branch list");
    assert!(
        !String::from_utf8_lossy(&branch.stdout).contains("from-main"),
        "a worktree name does not create a branch"
    );
}

#[test]
fn named_worktree_explicit_path_and_move_keep_logical_identity() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let external = tempdir().unwrap();
    let destination = external.path().join("工作 目录");
    let destination_arg = destination.to_str().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "review", "--path", destination_arg],
            main,
        ),
        "explicit Unicode destination",
    );
    let identity = fs::read(destination.join(".libra/worktree_id")).unwrap();
    let registry = main.join(".libra/worktrees.json");
    let before = fs::read(&registry).unwrap();
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "review"], main),
        "the existing name resolves its registered external path",
    );
    assert_eq!(fs::read(&registry).unwrap(), before);
    assert!(!main.join(".libra/worktree/linked/review").exists());
    let alias = run_libra_command(
        &["worktree", "add", "alias", "--path", destination_arg],
        main,
    );
    assert!(
        !alias.status.success(),
        "a registered path cannot acquire a second name"
    );
    assert_eq!(fs::read(&registry).unwrap(), before);
    let wrong = external.path().join("wrong");
    let refused = run_libra_command(
        &[
            "worktree",
            "add",
            "review",
            "--path",
            wrong.to_str().unwrap(),
        ],
        main,
    );
    assert!(!refused.status.success(), "a name cannot be rebound by add");
    assert_eq!(fs::read(&registry).unwrap(), before);
    assert!(!wrong.exists());

    let moved = external.path().join("moved workspace");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "move",
                "review",
                "--path",
                moved.to_str().unwrap(),
            ],
            main,
        ),
        "move by stable name",
    );
    assert!(!destination.exists());
    assert_eq!(
        fs::read(moved.join(".libra/worktree_id")).unwrap(),
        identity
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "lock", "review"], main),
        "lock moved name",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "unlock", "review"], main),
        "unlock moved name",
    );
    let listed = run_libra_command(&["--json", "worktree", "list"], main);
    assert_cli_success(&listed, "list moved name");
    let value = parse_json_stdout(&listed);
    let entry = value["data"]["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "review")
        .expect("stable name survives move");
    assert_eq!(entry["path"], canon(&moved).to_string_lossy().as_ref());
}

#[test]
fn named_worktree_detach_reattach_preserves_head_index_and_files() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "retained"], main),
        "add retained worktree",
    );
    let linked = main.join(".libra/worktree/linked/retained");
    fs::write(linked.join("tracked.txt"), "staged contents\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &linked),
        "stage linked edit",
    );
    fs::write(linked.join("tracked.txt"), "unstaged contents\n").unwrap();
    fs::write(linked.join("untracked.txt"), "untracked contents\n").unwrap();
    let index = fs::read(linked.join(".libra/index")).unwrap();
    let identity = fs::read(linked.join(".libra/worktree_id")).unwrap();
    let head = run_libra_command(&["rev-parse", "HEAD"], &linked);
    assert_cli_success(&head, "linked HEAD before detach");
    let status = run_libra_command(&["status", "--porcelain"], &linked);
    assert_cli_success(&status, "linked status before detach");
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "retained"], main),
        "keep-directory removal",
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(main.join(".libra/worktrees.json")).unwrap()).unwrap();
    let entry = state["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "retained")
        .unwrap();
    assert_eq!(entry["state"], "detached_from_registry");
    let elsewhere = main.join("elsewhere");
    let conflict = run_libra_command(
        &[
            "worktree",
            "add",
            "retained",
            "--path",
            elsewhere.to_str().unwrap(),
        ],
        main,
    );
    assert!(!conflict.status.success(), "detached names remain reserved");
    assert!(!elsewhere.exists());
    for options in [vec!["HEAD"], vec!["--detach"], vec!["-b", "replacement"]] {
        let mut args = vec!["worktree", "add", "retained"];
        args.extend(options);
        let refused = run_libra_command(&args, main);
        assert!(
            !refused.status.success(),
            "reattach cannot repopulate user files: {args:?}"
        );
        assert_eq!(fs::read(linked.join(".libra/index")).unwrap(), index);
    }
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "retained"], main),
        "reattach preserved worktree",
    );
    assert_eq!(fs::read(linked.join(".libra/index")).unwrap(), index);
    assert_eq!(
        fs::read(linked.join(".libra/worktree_id")).unwrap(),
        identity
    );
    assert_eq!(
        fs::read_to_string(linked.join("tracked.txt")).unwrap(),
        "unstaged contents\n"
    );
    assert_eq!(
        fs::read_to_string(linked.join("untracked.txt")).unwrap(),
        "untracked contents\n"
    );
    let head_after = run_libra_command(&["rev-parse", "HEAD"], &linked);
    assert_cli_success(&head_after, "HEAD after reattach");
    assert_eq!(head_after.stdout, head.stdout);
    let status_after = run_libra_command(&["status", "--porcelain"], &linked);
    assert_cli_success(&status_after, "status after reattach");
    assert_eq!(status_after.stdout, status.stdout);
}

#[test]
fn named_worktree_rejects_invalid_names_without_creating_destinations() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let external = tempdir().unwrap();
    let destination = external.path().join("must-not-exist");
    let too_long = "a".repeat(65);
    for name in [
        "UPPER",
        "with space",
        "中文",
        ".hidden",
        "../escape",
        "a/b",
        "a\\b",
        "trailing.",
        "con",
        "con.txt",
        "prn",
        "aux",
        "nul",
        "com1",
        "lpt9",
        too_long.as_str(),
    ] {
        let refused = run_libra_command(
            &[
                "worktree",
                "add",
                name,
                "--path",
                destination.to_str().unwrap(),
            ],
            main,
        );
        assert!(!refused.status.success(), "invalid name accepted: {name:?}");
        assert!(
            !destination.exists(),
            "invalid name created its destination: {name:?}"
        );
    }
    let longest = "a".repeat(64);
    assert_cli_success(
        &run_libra_command(&["worktree", "add", &longest], main),
        "64-byte portable name",
    );
    assert!(main.join(".libra/worktree/linked").join(longest).is_dir());
}

#[test]
fn named_worktree_v3_read_is_unchanged_and_mutation_preserves_identity_history() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let external = tempdir().unwrap();
    let linked = external.path().join("legacy");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "legacy",
                "--path",
                linked.to_str().unwrap(),
            ],
            main,
        ),
        "seed legacy state",
    );
    let registry = main.join(".libra/worktrees.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    state["schema_version"] = serde_json::json!(3);
    state["linked_history"] = serde_json::json!("existed");
    state["epoch_counter"] = serde_json::json!(37);
    for entry in state["entries"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("name");
        if entry["is_main"] == false {
            entry["epoch"] = serde_json::json!(23);
        }
    }
    let legacy = serde_json::to_vec_pretty(&state).unwrap();
    fs::write(&registry, &legacy).unwrap();
    assert_cli_success(
        &run_libra_command(&["worktree", "list"], main),
        "read existing v3 registry",
    );
    assert_eq!(
        fs::read(&registry).unwrap(),
        legacy,
        "reads do not rewrite old registry data"
    );
    assert_cli_success(
        &run_libra_command(
            &["worktree", "lock", "--path", linked.to_str().unwrap()],
            main,
        ),
        "normal mutation of unnamed entry",
    );
    let updated: serde_json::Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    assert_eq!(updated["schema_version"], 4);
    assert_eq!(updated["linked_history"], "existed");
    assert_eq!(updated["epoch_counter"], 37);
    let entry = updated["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["is_main"] == false)
        .unwrap();
    let original = state["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["is_main"] == false)
        .unwrap();
    assert_eq!(entry["worktree_id"], original["worktree_id"]);
    assert_eq!(entry["path"], original["path"]);
    assert_eq!(entry["epoch"], 23);
    assert!(
        entry.get("name").is_none_or(serde_json::Value::is_null),
        "legacy entries are not assigned names"
    );
}

#[test]
fn named_worktree_nested_files_stage_and_survive_gc_while_metadata_stays_hidden() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "nested-index"], main),
        "managed linked worktree",
    );
    let linked = main.join(".libra/worktree/linked/nested-index");
    fs::write(
        linked.join("staged-only.txt"),
        "precious managed worktree contents\n",
    )
    .unwrap();
    fs::write(linked.join(".libra/private-sentinel"), "private metadata\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "."], &linked),
        "stage ordinary files below common storage",
    );
    let index = run_libra_command(&["ls-files"], &linked);
    assert_cli_success(&index, "linked index listing");
    let index_text = String::from_utf8_lossy(&index.stdout);
    assert!(
        index_text.lines().any(|line| line == "staged-only.txt"),
        "nested worktree files must be stageable: {index_text}"
    );
    assert!(
        !index_text.contains("private-sentinel"),
        "local metadata must stay excluded"
    );
    let hash = run_libra_command(&["hash-object", "staged-only.txt"], &linked);
    assert_cli_success(&hash, "staged blob hash");
    let oid = String::from_utf8(hash.stdout).unwrap().trim().to_string();
    super::worktree_isolation_test::backdate_loose_objects(main);
    assert_cli_success(
        &run_libra_command(&["maintenance", "run", "--task", "gc"], main),
        "GC with nested private index",
    );
    let ledger_path = main.join(".libra/gc-prune-candidates.json");
    if ledger_path.exists() {
        let ledger: serde_json::Value =
            serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
        assert!(
            ledger.get(&oid).is_none(),
            "staged blob must never be quarantined: {ledger}"
        );
    }
    let cat = run_libra_command(&["cat-file", "-p", &oid], main);
    assert_cli_success(&cat, "nested staged blob remains readable");
    assert_eq!(
        String::from_utf8(cat.stdout).unwrap(),
        "precious managed worktree contents\n"
    );
    assert_cli_success(
        &run_libra_command(&["add", "."], main),
        "main add excludes managed container",
    );
    let main_status = run_libra_command(&["status", "--porcelain"], main);
    assert_cli_success(&main_status, "main status excludes managed container");
    assert!(
        main_status.stdout.is_empty(),
        "managed worktree files must not enter main status: {}",
        String::from_utf8_lossy(&main_status.stdout)
    );
    assert_cli_success(
        &run_libra_command(&["clean", "-fd"], main),
        "main clean excludes managed container",
    );
    assert!(linked.join("staged-only.txt").is_file());
    assert!(linked.join(".libra/private-sentinel").is_file());
}

#[test]
fn named_worktree_delete_dir_releases_a_detached_name_only_after_cleanup() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let linked = main.join(".libra/worktree/linked/reusable");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "reusable"], main),
        "create worktree",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "reusable"], main),
        "detach clean worktree",
    );
    assert!(linked.is_dir());
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "reusable", "--delete-dir"], main),
        "delete retained directory",
    );
    assert!(!linked.exists());
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(main.join(".libra/worktrees.json")).unwrap()).unwrap();
    assert!(
        state["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["name"] != "reusable")
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "reusable"], main),
        "reuse released name",
    );
    assert!(linked.join("tracked.txt").is_file());
}

#[test]
fn named_worktree_delete_dir_refuses_replaced_directory_without_identity() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let linked = main.join(".libra/worktree/linked/guarded");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "guarded"], main),
        "create guarded worktree",
    );
    let registry = main.join(".libra/worktrees.json");
    let before = fs::read(&registry).unwrap();
    let original = main.join(".libra/worktree/linked/saved-original");
    fs::rename(&linked, &original).unwrap();
    fs::create_dir(&linked).unwrap();
    fs::write(
        linked.join("user-data.txt"),
        "replacement directory must survive\n",
    )
    .unwrap();
    let refused = run_libra_command(&["worktree", "remove", "guarded", "--delete-dir"], main);
    assert!(
        !refused.status.success(),
        "name alone is not proof of directory ownership"
    );
    assert_eq!(
        fs::read(&registry).unwrap(),
        before,
        "failed identity verification keeps the name reserved"
    );
    assert_eq!(
        fs::read_to_string(linked.join("user-data.txt")).unwrap(),
        "replacement directory must survive\n"
    );
    assert!(original.join(".libra/worktree_id").is_file());
}

/// The ordinary command must honor FUSE name reservations even in builds
/// where the mount backend is unavailable.
#[test]
fn named_worktree_namespace_includes_fuse_entries_without_mounting() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let common = main.join(".libra");
    let fuse_path = common.join("worktrees-fuse.json");
    let fixture = serde_json::json!({
        "schema_version": 1,
        "entries": [{
            "name": "reserved-overlay",
            "path": common.join("worktree/fuse/reserved-overlay/workspace"),
            "branch": "main",
            "upper_dir": common.join("worktree/fuse/reserved-overlay/upper"),
            "lower_dirs": [main],
            "locked": false,
            "lock_reason": null,
            "privileged": false,
            "allow_other": false
        }]
    });
    let original = serde_json::to_vec_pretty(&fixture).unwrap();
    fs::write(&fuse_path, &original).unwrap();
    let refused = run_libra_command(
        &[
            "worktree",
            "add",
            "reserved-overlay",
            "-b",
            "must-not-be-created",
        ],
        main,
    );
    assert!(
        !refused.status.success(),
        "ordinary and FUSE names share one namespace"
    );
    assert!(!common.join("worktree/linked/reserved-overlay").exists());
    assert_eq!(fs::read(&fuse_path).unwrap(), original);
    let branch = run_libra_command(&["branch", "--list"], main);
    assert_cli_success(&branch, "branch listing after namespace conflict");
    assert!(
        !String::from_utf8_lossy(&branch.stdout).contains("must-not-be-created"),
        "name conflicts must fail before branch creation"
    );

    let mut future = fixture;
    future["schema_version"] = serde_json::json!(99);
    let future_bytes = serde_json::to_vec_pretty(&future).unwrap();
    fs::write(&fuse_path, &future_bytes).unwrap();
    let refused = run_libra_command(&["worktree", "add", "otherwise-free"], main);
    assert!(
        !refused.status.success(),
        "unknown FUSE schemas cannot be ignored by ordinary add"
    );
    assert!(!common.join("worktree/linked/otherwise-free").exists());
    assert_eq!(fs::read(&fuse_path).unwrap(), future_bytes);
}

#[test]
fn named_worktree_adopts_unnamed_v3_detached_entry_only_at_explicit_path() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let external = tempdir().unwrap();
    let linked = external.path().join("existing legacy directory");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "historical",
                "--path",
                linked.to_str().unwrap(),
                "-b",
                "legacy-private-head",
            ],
            main,
        ),
        "seed legacy worktree with its own branch",
    );
    fs::write(linked.join("tracked.txt"), "legacy staged edit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &linked),
        "stage legacy edit",
    );
    fs::write(linked.join("tracked.txt"), "legacy unstaged edit\n").unwrap();
    fs::write(linked.join("untracked.txt"), "legacy untracked contents\n").unwrap();
    let index = fs::read(linked.join(".libra/index")).unwrap();
    let identity = fs::read(linked.join(".libra/worktree_id")).unwrap();
    let head = run_libra_command(&["rev-parse", "HEAD"], &linked);
    assert_cli_success(&head, "legacy HEAD");
    let branch = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], &linked);
    assert_cli_success(&branch, "legacy branch");
    let status = run_libra_command(&["status", "--porcelain"], &linked);
    assert_cli_success(&status, "legacy status");
    assert_cli_success(
        &run_libra_command(
            &["worktree", "remove", "--path", linked.to_str().unwrap()],
            main,
        ),
        "detach legacy worktree while preserving its directory",
    );

    let registry = main.join(".libra/worktrees.json");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    legacy["schema_version"] = serde_json::json!(3);
    for entry in legacy["entries"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("name");
    }
    fs::write(&registry, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "adopted",
                "--path",
                linked.to_str().unwrap(),
            ],
            main,
        ),
        "explicitly name and reattach one existing v3 entry",
    );
    assert!(
        !main.join(".libra/worktree/linked/adopted").exists(),
        "adoption preserves the existing external location"
    );
    assert_eq!(fs::read(linked.join(".libra/index")).unwrap(), index);
    assert_eq!(
        fs::read(linked.join(".libra/worktree_id")).unwrap(),
        identity
    );
    assert_eq!(
        fs::read_to_string(linked.join("tracked.txt")).unwrap(),
        "legacy unstaged edit\n"
    );
    assert_eq!(
        fs::read_to_string(linked.join("untracked.txt")).unwrap(),
        "legacy untracked contents\n"
    );
    assert!(!linked.join(".libra/detached_from_registry").exists());
    let after_head = run_libra_command(&["rev-parse", "HEAD"], &linked);
    assert_cli_success(&after_head, "adopted HEAD");
    assert_eq!(after_head.stdout, head.stdout);
    let after_branch = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], &linked);
    assert_cli_success(&after_branch, "adopted branch");
    assert_eq!(after_branch.stdout, branch.stdout);
    let after_status = run_libra_command(&["status", "--porcelain"], &linked);
    assert_cli_success(&after_status, "adopted status");
    assert_eq!(after_status.stdout, status.stdout);
    let updated: serde_json::Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    assert_eq!(updated["schema_version"], 4);
    assert_eq!(updated["linked_history"], legacy["linked_history"]);
    let entries = updated["entries"].as_array().unwrap();
    let adopted = entries
        .iter()
        .find(|entry| entry["name"] == "adopted")
        .unwrap();
    assert_eq!(adopted["path"], canon(&linked).to_string_lossy().as_ref());
    assert!(adopted.get("state").is_none_or(|state| state == "active"));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry["is_main"] == false)
            .count(),
        1
    );
}

/// MX-16 (issues/481, ADR-MX-12): `worktree add -f` reuses a non-empty target
/// directory and `worktree remove -f` deletes a dirty worktree's directory.
#[test]
fn worktree_add_and_remove_force() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    let worktrees = tempfile::tempdir().expect("worktree parent");

    // A pre-existing, non-empty destination: refused without -f, accepted with.
    let occupied = worktrees.path().join("occupied");
    fs::create_dir_all(&occupied).expect("create occupied dir");
    fs::write(occupied.join("stray.txt"), "stray\n").expect("write stray file");

    let refused = run_libra_command(
        &[
            "worktree",
            "add",
            "occupied",
            "--path",
            &occupied.to_string_lossy(),
            "--detach",
        ],
        root,
    );
    assert!(
        !refused.status.success(),
        "a non-empty destination must be refused without --force"
    );

    let forced = run_libra_command(
        &[
            "worktree",
            "add",
            "occupied",
            "--path",
            &occupied.to_string_lossy(),
            "--detach",
            "--force",
        ],
        root,
    );
    assert!(
        forced.status.success(),
        "worktree add --force failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );

    // Make the worktree dirty, then remove it with --delete-dir --force.
    fs::write(occupied.join("stray.txt"), "dirty later\n").expect("dirty the worktree");
    let strict = run_libra_command(&["worktree", "remove", "occupied", "--delete-dir"], root);
    assert!(
        !strict.status.success(),
        "a dirty worktree must refuse --delete-dir without --force: {}",
        String::from_utf8_lossy(&strict.stdout)
    );

    let forced_remove = run_libra_command(
        &["worktree", "remove", "occupied", "--delete-dir", "--force"],
        root,
    );
    assert!(
        forced_remove.status.success(),
        "worktree remove --delete-dir --force failed: {}\n{}",
        String::from_utf8_lossy(&forced_remove.stdout),
        String::from_utf8_lossy(&forced_remove.stderr)
    );
    assert!(
        !occupied.exists(),
        "the forced removal must delete the directory"
    );
}

#[test]
#[serial(cwd)]
fn worktree_remove_locked_requires_double_force() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    let parent = tempfile::tempdir().expect("worktree parent");
    let path = parent.path().join("locked");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "locked",
                "--path",
                &path.to_string_lossy(),
                "--detach",
            ],
            root,
        ),
        "add locked worktree",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "lock", "locked", "--reason", "test"], root),
        "lock",
    );
    let single = run_libra_command(
        &["worktree", "remove", "locked", "--delete-dir", "-f"],
        root,
    );
    assert!(
        !single.status.success(),
        "one -f must not remove a locked worktree"
    );
    assert!(path.exists(), "locked worktree survives a single -f");
    let double = run_libra_command(
        &["worktree", "remove", "locked", "--delete-dir", "-f", "-f"],
        root,
    );
    assert_cli_success(&double, "remove locked worktree with -f -f");
    assert!(!path.exists(), "double force deletes the locked directory");
}

#[test]
#[serial(cwd)]
fn worktree_remove_interrupt_after_dir_recovers_via_prune() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    let parent = tempfile::tempdir().expect("worktree parent");
    let path = parent.path().join("interrupt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "interrupt",
                "--path",
                &path.to_string_lossy(),
                "--detach",
            ],
            root,
        ),
        "add interrupt worktree",
    );
    let output = run_libra_command_with_env(
        &["worktree", "remove", "interrupt", "--delete-dir"],
        root,
        &[("LIBRA_TEST_WORKTREE_REMOVE_AFTER_DIR", "1")],
    );
    assert!(!output.status.success(), "injected removal must fail");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("test-injected worktree removal interruption"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !path.exists(),
        "directory is gone at the interruption point"
    );
    assert_cli_success(&run_libra_command(&["status"], root), "main repo intact");
    assert_cli_success(
        &run_libra_command(&["worktree", "prune"], root),
        "prune recovers the stale entry",
    );
    let listed = run_libra_command(&["worktree", "list", "--porcelain"], root);
    assert_cli_success(&listed, "list after prune");
    assert!(
        !String::from_utf8_lossy(&listed.stdout).contains("interrupt"),
        "prune removes the deleted worktree entry"
    );
}

// ===========================================================================
// WC-11b (ADR-WC-02 AC8): Incomplete reset recovery blocks writes,
// cross-worktree remove/move, and FUSE worktree remove.
// ===========================================================================

fn run_isolated_libra(
    home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[&str],
    extra_envs: &[(&str, &str)],
) -> std::process::Output {
    let global_db = home.join("global-config.db");
    let system_db = home.join("system-config.db");
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("XDG_CONFIG_HOME", home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1")
        .args(args);
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    // Re-assert the private home after the dynamic keys so no caller can leak
    // the ambient HOME into the isolated launcher.
    cmd.env("HOME", home);
    cmd.env("USERPROFILE", home);
    cmd.output().expect("spawn isolated libra binary")
}

#[test]
fn incomplete_reset_recovery_blocks_writes() {
    // Part 1: Main worktree with unfinished recovery blocks status and all representative writes.
    let repo1 = tempdir().expect("part1 repo");
    let home1 = tempdir().expect("part1 home");
    let root1 = repo1.path();
    assert_cli_success(
        &run_isolated_libra(home1.path(), root1, &["init"], &[]),
        "init",
    );
    assert_cli_success(
        &run_isolated_libra(
            home1.path(),
            root1,
            &["config", "user.name", "Test User"],
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_isolated_libra(
            home1.path(),
            root1,
            &["config", "user.email", "test@example.com"],
            &[],
        ),
        "user.email",
    );
    std::fs::write(root1.join("a.txt"), "v1\n").expect("write a.txt");
    assert_cli_success(
        &run_isolated_libra(home1.path(), root1, &["add", "a.txt"], &[]),
        "add v1",
    );
    assert_cli_success(
        &run_isolated_libra(
            home1.path(),
            root1,
            &["commit", "--no-verify", "-m", "c1"],
            &[],
        ),
        "commit c1",
    );
    assert_cli_success(
        &run_isolated_libra(home1.path(), root1, &["branch", "side"], &[]),
        "branch side",
    );
    std::fs::write(root1.join("a.txt"), "v2\n").expect("write a.txt v2");
    assert_cli_success(
        &run_isolated_libra(home1.path(), root1, &["add", "a.txt"], &[]),
        "add v2",
    );
    assert_cli_success(
        &run_isolated_libra(
            home1.path(),
            root1,
            &["commit", "--no-verify", "-m", "c2"],
            &[],
        ),
        "commit c2",
    );

    let crash = run_isolated_libra(
        home1.path(),
        root1,
        &["reset", "--hard", "HEAD~1"],
        &[("LIBRA_TEST_RESET_FAILPOINT", "installed")],
    );
    assert_eq!(crash.status.code(), Some(137), "crash at installed");
    let manifests = libra::internal::worktree_io::recovery::list_manifests(&root1.join(".libra"))
        .expect("list manifests");
    assert_eq!(manifests.len(), 1);
    let (manifest_path, manifest) = &manifests[0];
    let op_uuid = manifest.op_uuid.clone();
    let manifest_str = manifest_path.display().to_string();

    std::fs::write(root1.join("x"), "x\n").expect("write x");
    let wt_guard_dir = tempdir().expect("wt-guard parent");
    let wt_guard_path = wt_guard_dir.path().join("wt-guard");
    let wt_guard_str = wt_guard_path.to_string_lossy().to_string();

    let blocked_invocations: Vec<Vec<&str>> = vec![
        vec!["status"],
        vec!["add", "x"],
        vec!["rm", "x"],
        vec!["clean", "-f"],
        vec!["restore", "a.txt"],
        vec!["commit", "-m", "x"],
        vec!["checkout", "side"],
        vec!["reset", "--hard"],
        vec!["read-tree", "HEAD"],
        vec!["branch", "b2"],
        vec!["worktree", "add", "wt-guard", "--path", &wt_guard_str],
    ];
    for argv in blocked_invocations {
        let out = run_isolated_libra(home1.path(), root1, &argv, &[]);
        assert_eq!(
            out.status.code(),
            Some(128),
            "command {argv:?} must exit 128 during incomplete recovery; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CONFLICT-002"),
            "{argv:?} must return LBR-CONFLICT-002: {stderr}"
        );
        assert!(
            stderr.contains(&op_uuid),
            "{argv:?} stderr must name operation UUID {op_uuid}: {stderr}"
        );
        assert!(
            stderr.contains(&manifest_str),
            "{argv:?} stderr must name manifest path {manifest_str}: {stderr}"
        );
    }

    // Part 2: Independent clean main worktree + linked worktree `wt-linked` with incomplete recovery
    // blocks cross-worktree `remove --delete-dir`, keep-dir `remove`, and `move`.
    let repo2 = tempdir().expect("part2 repo");
    let home2 = tempdir().expect("part2 home");
    let wt_parent = tempdir().expect("part2 wt parent");
    let root2 = repo2.path();
    assert_cli_success(
        &run_isolated_libra(home2.path(), root2, &["init"], &[]),
        "init2",
    );
    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &["config", "user.name", "Test User"],
            &[],
        ),
        "user.name2",
    );
    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &["config", "user.email", "test@example.com"],
            &[],
        ),
        "user.email2",
    );
    std::fs::write(root2.join("f.txt"), "v1\n").expect("write f.txt");
    assert_cli_success(
        &run_isolated_libra(home2.path(), root2, &["add", "f.txt"], &[]),
        "add f",
    );
    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &["commit", "--no-verify", "-m", "c1"],
            &[],
        ),
        "commit c1",
    );
    std::fs::write(root2.join("f.txt"), "v2\n").expect("write f.txt v2");
    assert_cli_success(
        &run_isolated_libra(home2.path(), root2, &["add", "f.txt"], &[]),
        "add f2",
    );
    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &["commit", "--no-verify", "-m", "c2"],
            &[],
        ),
        "commit c2",
    );

    let wt_linked = wt_parent.path().join("wt-linked");
    let wt_clean = wt_parent.path().join("wt-clean");
    let wt_moved = wt_parent.path().join("wt-moved");
    let wt_blocked_dest = wt_parent.path().join("wt-blocked-dest");

    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &[
                "worktree",
                "add",
                "wt-linked",
                "--path",
                &wt_linked.to_string_lossy(),
                "--detach",
            ],
            &[],
        ),
        "add wt-linked",
    );
    assert_cli_success(
        &run_isolated_libra(
            home2.path(),
            root2,
            &[
                "worktree",
                "add",
                "wt-clean",
                "--path",
                &wt_clean.to_string_lossy(),
                "--detach",
            ],
            &[],
        ),
        "add wt-clean",
    );

    // Crash a `reset --hard HEAD~1` ONLY inside `wt-linked` (main worktree stays clean!).
    let wt_crash = run_isolated_libra(
        home2.path(),
        &wt_linked,
        &["reset", "--hard", "HEAD~1"],
        &[("LIBRA_TEST_RESET_FAILPOINT", "installed")],
    );
    assert_eq!(wt_crash.status.code(), Some(137), "wt-linked crash");
    let wt_manifests =
        libra::internal::worktree_io::recovery::list_manifests(&wt_linked.join(".libra"))
            .expect("list wt-linked manifests");
    assert_eq!(wt_manifests.len(), 1);
    let (wt_mpath, wt_manifest) = &wt_manifests[0];
    let u_wt = wt_manifest.op_uuid.clone();
    let wt_mpath_str = wt_mpath.display().to_string();

    let wt_linked_str = wt_linked.to_string_lossy().to_string();
    let wt_blocked_dest_str = wt_blocked_dest.to_string_lossy().to_string();

    for argv in [
        vec![
            "worktree",
            "remove",
            "--delete-dir",
            "--path",
            &wt_linked_str,
        ],
        vec!["worktree", "remove", "--path", &wt_linked_str],
        vec![
            "worktree",
            "move",
            "--from-path",
            &wt_linked_str,
            "--path",
            &wt_blocked_dest_str,
        ],
    ] {
        let out = run_isolated_libra(home2.path(), root2, &argv, &[]);
        assert_eq!(
            out.status.code(),
            Some(128),
            "cross-worktree {argv:?} must exit 128; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CONFLICT-002"),
            "cross-worktree {argv:?} must return LBR-CONFLICT-002: {stderr}"
        );
        assert!(
            stderr.contains(&u_wt),
            "cross-worktree {argv:?} must name target UUID {u_wt}: {stderr}"
        );
        assert!(
            stderr.contains(&wt_mpath_str),
            "cross-worktree {argv:?} must name target manifest {wt_mpath_str}: {stderr}"
        );
        assert!(wt_linked.is_dir(), "wt-linked must be preserved");
        assert!(wt_mpath.is_file(), "wt-linked manifest must be preserved");
    }

    // Part 3: Clean `wt-clean` self-move from inside `wt-clean` and subsequent keep-dir self-remove
    // from inside `wt-moved` must both exit 0 (identity-aware lease handoff, no self LeaseBusy).
    let wt_clean_str = wt_clean.to_string_lossy().to_string();
    let wt_moved_str = wt_moved.to_string_lossy().to_string();
    let self_move = run_isolated_libra(
        home2.path(),
        &wt_clean,
        &[
            "worktree",
            "move",
            "--from-path",
            &wt_clean_str,
            "--path",
            &wt_moved_str,
        ],
        &[],
    );
    assert_cli_success(&self_move, "self-move wt-clean -> wt-moved");
    assert!(wt_moved.is_dir(), "wt-moved must exist");

    let self_remove = run_isolated_libra(
        home2.path(),
        &wt_moved,
        &["worktree", "remove", "--path", &wt_moved_str],
        &[],
    );
    assert_cli_success(&self_remove, "keep-dir self-remove from inside wt-moved");
}

#[cfg(all(unix, feature = "worktree-fuse"))]
#[test]
fn incomplete_reset_recovery_blocks_fuse_worktree_remove() {
    use libra::internal::worktree_io::recovery::{
        IndexBackupRecord, ResetRecoveryManifest, ResetRecoveryPhase, write_manifest_atomic_fsync,
    };

    let repo = tempdir().expect("fuse repo");
    let home = tempdir().expect("fuse home");
    let root = repo.path();
    assert_cli_success(
        &run_isolated_libra(home.path(), root, &["init"], &[]),
        "init",
    );
    assert_cli_success(
        &run_isolated_libra(
            home.path(),
            root,
            &["config", "user.name", "Test User"],
            &[],
        ),
        "user.name",
    );
    assert_cli_success(
        &run_isolated_libra(
            home.path(),
            root,
            &["config", "user.email", "test@example.com"],
            &[],
        ),
        "user.email",
    );
    std::fs::write(root.join("a.txt"), "base\n").expect("write a.txt");
    assert_cli_success(
        &run_isolated_libra(home.path(), root, &["add", "a.txt"], &[]),
        "add",
    );
    assert_cli_success(
        &run_isolated_libra(
            home.path(),
            root,
            &["commit", "--no-verify", "-m", "base"],
            &[],
        ),
        "commit",
    );

    let common = canon(&root.join(".libra"));
    let fuse_root = common.join("worktree/fuse/fuse-wt");
    let workspace = fuse_root.join("workspace");
    let upper = fuse_root.join("upper");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    std::fs::create_dir_all(&upper).expect("mkdir upper");
    let retained = upper.join("retained.txt");
    std::fs::write(&retained, b"precious-upper-data\n").expect("write retained");

    let canon_root = canon(root);
    let fuse_registry = common.join("worktrees-fuse.json");
    let registry_json = serde_json::json!({
        "schema_version": 1,
        "entries": [{
            "name": "fuse-wt",
            "path": workspace.to_string_lossy(),
            "branch": "main",
            "upper_dir": upper.to_string_lossy(),
            "lower_dirs": [canon_root.to_string_lossy()],
            "locked": false,
            "lock_reason": null,
            "privileged": false,
            "allow_other": false
        }]
    });
    let registry_bytes =
        serde_json::to_vec_pretty(&registry_json).expect("serialize fuse registry");
    std::fs::write(&fuse_registry, &registry_bytes).expect("write worktrees-fuse.json");

    let make_manifest = |uuid: &str| ResetRecoveryManifest {
        version: 1,
        op_uuid: uuid.to_string(),
        outer_op_id: None,
        workspace_id: "fuse-wt".to_string(),
        phase: ResetRecoveryPhase::Installed,
        external_ref_conflict: false,
        ref_kind: "detached".to_string(),
        branch_name: None,
        old_oid: "a".repeat(40),
        target_oid: "b".repeat(40),
        target_ref_str: "HEAD".to_string(),
        index_backup: IndexBackupRecord {
            existed: false,
            backup_rel_path: None,
            pre_identity: None,
            post_identity: None,
        },
        resources: Vec::new(),
        removed_empty_dirs: Vec::new(),
        created_at_ms: 0,
        updated_at_ms: 0,
    };

    // (i) Unmounted `<upper>/.libra` unfinished recovery blocks both `remove fuse-wt` and `remove --delete-dir --path <workspace>`.
    let u_fuse = "aaaaaaaa-1111-4111-8111-111111111111";
    let upper_mpath = write_manifest_atomic_fsync(&upper.join(".libra"), &make_manifest(u_fuse))
        .expect("write upper manifest");
    let ws_str = workspace.to_string_lossy().to_string();
    for argv in [
        vec!["worktree", "remove", "fuse-wt"],
        vec!["worktree", "remove", "--delete-dir", "--path", &ws_str],
    ] {
        let out = run_isolated_libra(home.path(), root, &argv, &[]);
        assert_eq!(out.status.code(), Some(128));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");
        assert!(stderr.contains(u_fuse), "{stderr}");
        assert!(
            stderr.contains(&upper_mpath.display().to_string()),
            "{stderr}"
        );
        assert_eq!(
            std::fs::read(&retained).expect("retained"),
            b"precious-upper-data\n"
        );
        assert_eq!(
            std::fs::read(&fuse_registry).expect("registry"),
            registry_bytes
        );
    }

    // (ii) Active mountpoint `<workspace>/.libra` LeaseBusy blocks removal under LIBRA_TEST_FUSE_TREAT_MOUNT_ACTIVE=1.
    std::fs::remove_dir_all(upper.join(".libra/info/reset-recovery"))
        .expect("clear upper recovery");
    let mount_info = workspace.join(".libra/info");
    std::fs::create_dir_all(&mount_info).expect("mkdir mount info");
    let lock_path = mount_info.join("operation-v2.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open mount lock");
    lock_file.try_lock().expect("hold mount lock");
    let busy_out = run_isolated_libra(
        home.path(),
        root,
        &["worktree", "remove", "fuse-wt"],
        &[("LIBRA_TEST_FUSE_TREAT_MOUNT_ACTIVE", "1")],
    );
    assert_eq!(busy_out.status.code(), Some(128));
    let busy_stderr = String::from_utf8_lossy(&busy_out.stderr);
    assert!(busy_stderr.contains("LBR-CONFLICT-002"), "{busy_stderr}");
    assert!(
        busy_stderr.contains(&lock_path.display().to_string()),
        "{busy_stderr}"
    );
    assert_eq!(
        std::fs::read(&retained).expect("retained"),
        b"precious-upper-data\n"
    );
    assert_eq!(
        std::fs::read(&fuse_registry).expect("registry"),
        registry_bytes
    );
    drop(lock_file);

    // (iii) Active mountpoint `<workspace>/.libra` unfinished recovery blocks removal.
    let u_mount = "bbbbbbbb-2222-4222-8222-222222222222";
    let mount_mpath =
        write_manifest_atomic_fsync(&workspace.join(".libra"), &make_manifest(u_mount))
            .expect("write mount manifest");
    let mount_out = run_isolated_libra(
        home.path(),
        root,
        &["worktree", "remove", "fuse-wt"],
        &[("LIBRA_TEST_FUSE_TREAT_MOUNT_ACTIVE", "1")],
    );
    assert_eq!(mount_out.status.code(), Some(128));
    let mount_stderr = String::from_utf8_lossy(&mount_out.stderr);
    assert!(mount_stderr.contains("LBR-CONFLICT-002"), "{mount_stderr}");
    assert!(mount_stderr.contains(u_mount), "{mount_stderr}");
    assert!(
        mount_stderr.contains(&mount_mpath.display().to_string()),
        "{mount_stderr}"
    );
    assert_eq!(
        std::fs::read(&retained).expect("retained"),
        b"precious-upper-data\n"
    );
    assert_eq!(
        std::fs::read(&fuse_registry).expect("registry"),
        registry_bytes
    );
}

#[tokio::test]
async fn tc2291_worktree_add_invalid_inputs_rejected_before_db_open() {
    // GAW-15 AC3 & AC4: un-derivable path-shaped inputs (`../`, `..`, `.`, `/`),
    // invalid derived/bare names (`../.invalid-wt`, `bad name!`), and path-shaped + `--path`
    // all fail closed pre-open with exit 129 and zero DB/migration/lock/dir writes.
    for (argv, absent, expected_code) in [
        (
            &["worktree", "add", "../", "other"][..],
            &[][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", "..", "other"][..],
            &[][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", ".", "other"][..],
            &[][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", "/", "other"][..],
            &[][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", "../.invalid-wt", "other"][..],
            &[".invalid-wt"][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", "bad name!", "other"][..],
            &[][..],
            "LBR-CLI-003",
        ),
        (
            &["worktree", "add", "../other-wt", "--path", "../elsewhere"][..],
            &["other-wt", "elsewhere"][..],
            "LBR-CLI-002",
        ),
    ] {
        let (_parent, _repo_dir, out) = assert_tc2291_rejected_before_db_open(argv, absent).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("Error-Code: {expected_code}")),
            "expected {expected_code} for {argv:?}, got stderr:\n{stderr}"
        );
    }
}

/// GAW-15 AC1/AC2/AC3 (#1049 / TC-2291 / t3400-rebase.sh#39):
/// unflagged `libra worktree add ../other-wt other` succeeds by default (without
/// `--git-compat` or `--path`), derives registered name `other-wt`, checks out
/// branch `other`, and runs `libra rebase --onto HEAD^^ HEAD^` inside
/// `../other-wt/random/dir`. Also covers `./wt`, `/abs/path/wt`, `sub/wt` with
/// optional `[TARGET]`, `-b`, `--detach`, `-f`, bare-name `.libra/worktree/linked/<name>`
/// preservation, and `--git-compat` single-component bare path (`./mywt`).
#[test]
fn tc2291_worktree_add_unflagged_path_first_default() {
    let parent = tempdir().expect("parent tempdir");
    let repo_dir = parent.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");

    init_repo_via_cli(&repo_dir);
    configure_identity_via_cli(&repo_dir);
    std::fs::create_dir_all(repo_dir.join("random/dir")).expect("create random/dir");
    std::fs::write(repo_dir.join("random/dir/f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo_dir),
        "commit c1",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], &repo_dir),
        "switch -c other",
    );
    std::fs::write(repo_dir.join("random/dir/f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo_dir),
        "commit c2",
    );
    std::fs::write(repo_dir.join("random/dir/g.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo_dir),
        "commit c3",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &repo_dir),
        "switch main",
    );

    // AC1: unflagged `libra worktree add ../other-wt other` (exact t3400#39 command).
    let add_out = run_libra_command(&["worktree", "add", "../other-wt", "other"], &repo_dir);
    assert_cli_success(&add_out, "unflagged worktree add ../other-wt other");

    let wt_dir = parent.path().join("other-wt");
    assert!(wt_dir.is_dir(), "linked worktree directory must exist");

    let list_out = run_libra_command(&["--json", "worktree", "list"], &repo_dir);
    assert_cli_success(&list_out, "worktree list --json");
    let list_json = parse_json_stdout(&list_out);
    let entries = list_json["data"]["worktrees"]
        .as_array()
        .expect("worktrees array");
    let wt_entry = entries
        .iter()
        .find(|e| e["name"] == "other-wt")
        .expect("worktree entry named other-wt");
    assert_eq!(wt_entry["is_main"], false);

    let head_branch = run_libra_command(&["branch", "--show-current"], &wt_dir);
    assert_cli_success(&head_branch, "branch --show-current in other-wt");
    assert_eq!(String::from_utf8_lossy(&head_branch.stdout).trim(), "other");

    // Run `rebase --onto HEAD^^ HEAD^` from subdirectory `random/dir`.
    let sub_dir = wt_dir.join("random/dir");
    assert!(sub_dir.is_dir(), "random/dir must exist in other-wt");
    let rebase_out = run_libra_command(&["rebase", "--onto", "HEAD^^", "HEAD^"], &sub_dir);
    assert_cli_success(&rebase_out, "rebase --onto HEAD^^ HEAD^ in random/dir");

    let log_out = run_libra_command(&["log", "--format=%s"], &wt_dir);
    assert_cli_success(&log_out, "log after rebase");
    let subjects: Vec<&str> = std::str::from_utf8(&log_out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        subjects,
        vec!["c3", "c1"],
        "rebase should drop c2 and replay c3 onto c1"
    );

    // AC2: `./wt` with `-b`, `/abs/path/abs-wt` with `--detach`, `sub/sub-wt` with `-f`
    // on non-empty dir, and bare single-component Libra name retaining managed layout.
    let dot_wt_out = run_libra_command(
        &["worktree", "add", "-b", "topic-dot", "./dot-wt"],
        &repo_dir,
    );
    assert_cli_success(&dot_wt_out, "unflagged worktree add -b topic-dot ./dot-wt");
    assert!(repo_dir.join("dot-wt").is_dir());
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["branch", "--show-current"], &repo_dir.join("dot-wt")).stdout
        )
        .trim(),
        "topic-dot"
    );

    let abs_wt = parent.path().join("abs-wt");
    let abs_wt_out = run_libra_command(
        &[
            "worktree",
            "add",
            "--detach",
            abs_wt.to_str().unwrap(),
            "main",
        ],
        &repo_dir,
    );
    assert_cli_success(&abs_wt_out, "unflagged worktree add --detach /abs/wt main");
    assert!(abs_wt.is_dir());
    let abs_branch = parse_json_stdout(&run_libra_command(
        &["--json", "branch", "--show-current"],
        &abs_wt,
    ));
    assert_eq!(abs_branch["data"]["detached"], true);

    let sub_wt = repo_dir.join("sub/sub-wt");
    std::fs::create_dir_all(&sub_wt).unwrap();
    std::fs::write(sub_wt.join("preexisting.txt"), "keep\n").unwrap();
    let force_wt_out = run_libra_command(&["worktree", "add", "-f", "sub/sub-wt"], &repo_dir);
    assert_cli_success(&force_wt_out, "unflagged worktree add -f sub/sub-wt");
    assert!(sub_wt.join("random/dir/f.txt").is_file());

    // Bare single-component name retains `.libra/worktree/linked/<name>` layout.
    let managed_out = run_libra_command(&["worktree", "add", "feature-x"], &repo_dir);
    assert_cli_success(&managed_out, "bare worktree add feature-x");
    assert!(
        repo_dir.join(".libra/worktree/linked/feature-x").is_dir(),
        "bare name must keep managed .libra/worktree/linked/<name> layout"
    );
    assert!(
        !repo_dir.join("feature-x").exists(),
        "bare name without --git-compat must not create ./feature-x"
    );

    // AC3: explicit `--git-compat` forces bare single-component path `./mywt`.
    let compat_bare = run_libra_command(
        &[
            "worktree",
            "add",
            "--git-compat",
            "mywt",
            "--detach",
            "main",
        ],
        &repo_dir,
    );
    assert_cli_success(&compat_bare, "worktree add --git-compat mywt --detach main");
    assert!(
        repo_dir.join("mywt").is_dir(),
        "--git-compat bare name must create ./mywt"
    );
}

#[test]
fn tc2291_worktree_add_path_first_with_git_compat() {
    let parent = tempdir().expect("parent tempdir");
    let repo_dir = parent.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");

    init_repo_via_cli(&repo_dir);
    configure_identity_via_cli(&repo_dir);
    std::fs::create_dir_all(repo_dir.join("random/dir")).expect("create random/dir");
    std::fs::write(repo_dir.join("random/dir/f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo_dir),
        "commit c1",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], &repo_dir),
        "switch -c other",
    );
    std::fs::write(repo_dir.join("random/dir/f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo_dir),
        "commit c2",
    );
    std::fs::write(repo_dir.join("random/dir/g.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo_dir),
        "commit c3",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &repo_dir),
        "switch main",
    );

    let add_out = run_libra_command(
        &["worktree", "add", "--git-compat", "../other-wt", "other"],
        &repo_dir,
    );
    assert_cli_success(&add_out, "worktree add --git-compat ../other-wt other");

    let wt_dir = parent.path().join("other-wt");
    assert!(wt_dir.is_dir(), "linked worktree directory must exist");

    // Verify worktree is registered with NAME `other-wt` and attached to branch `other`.
    let list_out = run_libra_command(&["--json", "worktree", "list"], &repo_dir);
    assert_cli_success(&list_out, "worktree list --json");
    let list_json = parse_json_stdout(&list_out);
    let entries = list_json["data"]["worktrees"]
        .as_array()
        .expect("worktrees array");
    let wt_entry = entries
        .iter()
        .find(|e| e["name"] == "other-wt")
        .expect("worktree entry named other-wt");
    assert_eq!(wt_entry["is_main"], false);

    let head_branch = run_libra_command(&["branch", "--show-current"], &wt_dir);
    assert_cli_success(&head_branch, "branch --show-current in other-wt");
    assert_eq!(String::from_utf8_lossy(&head_branch.stdout).trim(), "other");

    // Run `rebase --onto HEAD^^ HEAD^` from subdirectory `random/dir`.
    let sub_dir = wt_dir.join("random/dir");
    assert!(sub_dir.is_dir(), "random/dir must exist in other-wt");
    let rebase_out = run_libra_command(&["rebase", "--onto", "HEAD^^", "HEAD^"], &sub_dir);
    assert_cli_success(&rebase_out, "rebase --onto HEAD^^ HEAD^ in random/dir");

    let log_out = run_libra_command(&["log", "--format=%s"], &wt_dir);
    assert_cli_success(&log_out, "log after rebase");
    let subjects: Vec<&str> = std::str::from_utf8(&log_out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        subjects,
        vec!["c3", "c1"],
        "rebase should drop c2 and replay c3 onto c1"
    );
}

#[test]
fn tc2291_worktree_add_git_compat_no_target() {
    let parent = tempdir().expect("parent tempdir");
    let repo_dir = parent.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");

    init_repo_via_cli(&repo_dir);
    configure_identity_via_cli(&repo_dir);
    std::fs::write(repo_dir.join("f.txt"), "hello\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo_dir), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo_dir),
        "commit",
    );
    let source_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();

    let add_out = run_libra_command(
        &["worktree", "add", "--git-compat", "../other-wt"],
        &repo_dir,
    );
    assert_cli_success(&add_out, "worktree add --git-compat ../other-wt");

    let wt_dir = parent.path().join("other-wt");
    assert!(wt_dir.is_dir(), "linked worktree directory must exist");

    // Verify worktree NAME is `other-wt` and HEAD is detached at source commit.
    let list_out = run_libra_command(&["--json", "worktree", "list"], &repo_dir);
    assert_cli_success(&list_out, "worktree list --json");
    let list_json = parse_json_stdout(&list_out);
    let entries = list_json["data"]["worktrees"]
        .as_array()
        .expect("worktrees array");
    let wt_entry = entries
        .iter()
        .find(|e| e["name"] == "other-wt")
        .expect("worktree entry named other-wt");
    assert_eq!(wt_entry["is_main"], false);

    let wt_branch_json = run_libra_command(&["--json", "branch", "--show-current"], &wt_dir);
    assert_cli_success(
        &wt_branch_json,
        "--json branch --show-current in detached wt",
    );
    let wt_branch_val = parse_json_stdout(&wt_branch_json);
    assert_eq!(
        wt_branch_val["data"]["detached"], true,
        "detached worktree must have detached=true: {wt_branch_val}"
    );
    assert!(
        wt_branch_val["data"]["name"].is_null(),
        "detached worktree must have no branch name: {wt_branch_val}"
    );
    assert_eq!(
        wt_branch_val["data"]["commit"].as_str(),
        Some(source_head.as_str()),
        "detached worktree HEAD must match source commit"
    );

    let wt_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &wt_dir).stdout)
            .trim()
            .to_string();
    assert_eq!(
        wt_head, source_head,
        "detached worktree HEAD must match source commit"
    );
}

/// Shared helper for I1049-03 / I1049-04 / I1049-05 pre-open rejection gates:
/// deletes the maximum `schema_versions` row on SQLite, records the database
/// SHA-256 before invocation, runs `argv`, and asserts exit 129, removed
/// version still absent, unchanged DB SHA-256, no `worktrees.lock`, and none
/// of `absent_paths` created.
async fn assert_tc2291_rejected_before_db_open(
    argv: &[&str],
    absent_parent_rel_paths: &[&str],
) -> (tempfile::TempDir, std::path::PathBuf, std::process::Output) {
    use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
    use sha2::{Digest, Sha256};

    let parent = tempdir().expect("parent tempdir");
    let repo_dir = parent.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");

    init_repo_via_cli(&repo_dir);
    configure_identity_via_cli(&repo_dir);
    std::fs::write(repo_dir.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], &repo_dir), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo_dir),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], &repo_dir),
        "create branch other",
    );

    let sqlite_db = repo_dir.join(".libra").join("libra.db");
    let removed_version: Option<i64> = if sqlite_db.exists() {
        let url = format!("sqlite://{}?mode=rw", sqlite_db.display());
        let conn = Database::connect(&url).await.expect("open sqlite directly");
        let max_ver: i64 = conn
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT MAX(version) FROM schema_versions",
            ))
            .await
            .expect("query max version")
            .expect("max version row")
            .try_get_by_index(0)
            .expect("max version i64");
        conn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "DELETE FROM schema_versions WHERE version = ?",
            [max_ver.into()],
        ))
        .await
        .expect("delete max version");
        conn.close().await.expect("close sqlite");
        Some(max_ver)
    } else {
        None
    };

    let db_path = if sqlite_db.exists() {
        sqlite_db.clone()
    } else {
        std::fs::read_dir(repo_dir.join(".libra").join("redb"))
            .expect("read .libra/redb")
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("git.") && n.ends_with(".redb"))
            })
            .expect("find git.*.redb")
    };
    let hash_before = Sha256::digest(std::fs::read(&db_path).expect("read db before"));

    let lock_path = repo_dir.join(".libra").join("worktrees.lock");
    let worktrees_dir = repo_dir.join(".libra").join("worktrees");
    assert!(!lock_path.exists(), "lock must not exist before command");
    assert!(
        !worktrees_dir.exists(),
        ".libra/worktrees must not exist before command"
    );
    for rel in absent_parent_rel_paths {
        let target = parent.path().join(rel);
        assert!(
            !target.exists(),
            "target path {} must not exist before command",
            target.display()
        );
    }

    let out = run_libra_command(argv, &repo_dir);
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129 for {argv:?}, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    if let Some(max_ver) = removed_version {
        let url = format!("sqlite://{}?mode=ro", sqlite_db.display());
        let conn = Database::connect(&url)
            .await
            .expect("reopen sqlite read-only");
        let count: i64 = conn
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT COUNT(*) FROM schema_versions WHERE version = ?",
                [max_ver.into()],
            ))
            .await
            .expect("re-query removed version")
            .expect("count row")
            .try_get_by_index(0)
            .expect("count i64");
        conn.close().await.expect("close sqlite");
        assert_eq!(
            count, 0,
            "removed schema_versions row {max_ver} must still be absent"
        );
    }

    let hash_after = Sha256::digest(std::fs::read(&db_path).expect("read db after"));
    assert_eq!(
        hash_before, hash_after,
        "database SHA-256 must not change on rejected {argv:?}"
    );
    assert!(
        !lock_path.exists(),
        "worktrees.lock must not be created on rejected {argv:?}"
    );
    assert!(
        !worktrees_dir.exists(),
        ".libra/worktrees must not be created on rejected {argv:?}"
    );
    for rel in absent_parent_rel_paths {
        let target = parent.path().join(rel);
        assert!(
            !target.exists(),
            "target path {} must not exist after rejected {argv:?}",
            target.display()
        );
    }

    (parent, repo_dir, out)
}

#[tokio::test]
async fn tc2291_worktree_add_git_compat_invalid_name_does_not_migrate() {
    let (_parent, _repo_dir, _out) =
        assert_tc2291_rejected_before_db_open(&["worktree", "add", "--git-compat", ".."], &[])
            .await;
    // Also verify a path whose basename is rejected by `validate_name` leaves
    // the non-existent target path uncreated without touching the database.
    let (_parent2, _repo_dir2, _out2) = assert_tc2291_rejected_before_db_open(
        &["worktree", "add", "--git-compat", "../.invalid-wt"],
        &[".invalid-wt"],
    )
    .await;
}

#[tokio::test]
async fn tc2291_worktree_add_git_compat_path_conflict_does_not_migrate() {
    let (_parent, _repo_dir, _out) = assert_tc2291_rejected_before_db_open(
        &[
            "worktree",
            "add",
            "--git-compat",
            "../other-wt",
            "--path",
            "../elsewhere",
        ],
        &["other-wt", "elsewhere"],
    )
    .await;
}

#[tokio::test]
async fn tc2291_worktree_add_git_compat_fuse_does_not_mount() {
    let (parent, _repo_dir, _out) = assert_tc2291_rejected_before_db_open(
        &["worktree", "add", "--git-compat", "../other-wt", "--fuse"],
        &["other-wt"],
    )
    .await;

    let target_dir = parent.path().join("other-wt");
    assert!(
        !target_dir.exists(),
        "target path must not exist for --git-compat --fuse"
    );
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        let target_str = target_dir.to_string_lossy();
        assert!(
            !mounts.contains(target_str.as_ref()),
            "no FUSE mount may exist at {target_str} in /proc/mounts"
        );
    }
}

// ── SY-13: worktree strict GC cleans up scoped `symbolic_reference` rows ──

#[cfg(feature = "storage-sqlite")]
async fn sy13_open_sqlite(repo: &std::path::Path) -> sea_orm::DatabaseConnection {
    use sea_orm::Database;
    let db = repo.join(".libra").join("libra.db");
    assert!(db.is_file(), "expected sqlite db at {}", db.display());
    Database::connect(format!("sqlite://{}?mode=rw", db.display()))
        .await
        .expect("connect sqlite libra.db")
}

#[cfg(feature = "storage-sqlite")]
async fn sy13_insert_symref(
    conn: &sea_orm::DatabaseConnection,
    name: &str,
    target: &str,
    worktree_id: Option<&str>,
) {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    conn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO symbolic_reference (name, target, worktree_id) VALUES (?, ?, ?)",
        [
            name.into(),
            target.into(),
            worktree_id.map(str::to_string).into(),
        ],
    ))
    .await
    .expect("insert symbolic_reference row");
}

#[cfg(feature = "storage-sqlite")]
async fn sy13_list_symrefs(
    conn: &sea_orm::DatabaseConnection,
) -> Vec<(String, String, Option<String>)> {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let rows = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name, target, worktree_id FROM symbolic_reference ORDER BY name, COALESCE(worktree_id, '')",
        ))
        .await
        .expect("select symbolic_reference rows");
    rows.into_iter()
        .map(|row| {
            let name: String = row.try_get_by_index(0).expect("name");
            let target: String = row.try_get_by_index(1).expect("target");
            let worktree_id: Option<String> = row.try_get_by_index(2).expect("worktree_id");
            (name, target, worktree_id)
        })
        .collect()
}

#[cfg(feature = "storage-sqlite")]
fn sy13_read_worktree_id(wt_dir: &std::path::Path) -> String {
    std::fs::read_to_string(wt_dir.join(".libra").join("worktree_id"))
        .expect("read worktree_id")
        .trim()
        .to_string()
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_remove_purges_scoped_symrefs() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt1 = main.join(".libra/worktree/linked/wt1");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt1"], main),
        "add wt1",
    );
    let wt1_id = sy13_read_worktree_id(&wt1);
    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/missing", Some(&wt1_id)).await;
    assert_eq!(sy13_list_symrefs(&conn).await.len(), 1);
    conn.close().await.expect("close conn");

    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "wt1", "--delete-dir"], main),
        "remove wt1 --delete-dir",
    );

    let conn = sy13_open_sqlite(main).await;
    assert!(
        sy13_list_symrefs(&conn).await.is_empty(),
        "worktree remove --delete-dir must purge scoped symbolic_reference rows"
    );
    conn.close().await.expect("close conn");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_prune_purges_scoped_symrefs() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt1 = main.join(".libra/worktree/linked/wt-prune");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-prune"], main),
        "add wt-prune",
    );
    let wt1_id = sy13_read_worktree_id(&wt1);
    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/missing", Some(&wt1_id)).await;
    conn.close().await.expect("close conn");

    fs::remove_dir_all(&wt1).expect("delete wt-prune directory");
    assert_cli_success(
        &run_libra_command(&["worktree", "prune"], main),
        "worktree prune",
    );

    let conn = sy13_open_sqlite(main).await;
    assert!(
        sy13_list_symrefs(&conn).await.is_empty(),
        "worktree prune must purge scoped symbolic_reference rows"
    );
    conn.close().await.expect("close conn");

    // Re-adding at the same path must not resurrect the pruned symref.
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-prune"], main),
        "re-add wt-prune after prune",
    );
    let conn = sy13_open_sqlite(main).await;
    assert!(
        sy13_list_symrefs(&conn).await.is_empty(),
        "re-adding pruned worktree at same path must not resurrect symbolic_reference"
    );
    conn.close().await.expect("close conn");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_readd_same_path_does_not_resurrect_symref() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt1 = main.join(".libra/worktree/linked/wt-readd");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-readd"], main),
        "initial add wt-readd",
    );
    let wt1_id = sy13_read_worktree_id(&wt1);
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "wt-readd", "--delete-dir"], main),
        "remove wt-readd",
    );

    // Plant a residual scoped symbolic_reference row for the deterministic id.
    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/stale", Some(&wt1_id)).await;
    assert_eq!(sy13_list_symrefs(&conn).await.len(), 1);
    conn.close().await.expect("close conn");

    // Re-adding at the same path runs strict GC before registration.
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-readd"], main),
        "re-add wt-readd",
    );
    assert_eq!(sy13_read_worktree_id(&wt1), wt1_id);

    let conn = sy13_open_sqlite(main).await;
    assert!(
        sy13_list_symrefs(&conn).await.is_empty(),
        "worktree add must sweep stale symbolic_reference rows for deterministic worktree_id"
    );
    conn.close().await.expect("close conn");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_gc_preserves_shared_and_other_worktree_symrefs() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt1 = main.join(".libra/worktree/linked/wt-one");
    let wt2 = main.join(".libra/worktree/linked/wt-two");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-one"], main),
        "add wt-one",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-two"], main),
        "add wt-two",
    );
    let wt1_id = sy13_read_worktree_id(&wt1);
    let wt2_id = sy13_read_worktree_id(&wt2);

    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "refs/heads/shared-sym", "refs/heads/main", None).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/one", Some(&wt1_id)).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/two", Some(&wt2_id)).await;
    conn.close().await.expect("close conn");

    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "wt-one", "--delete-dir"], main),
        "remove wt-one",
    );

    let conn = sy13_open_sqlite(main).await;
    assert_eq!(
        sy13_list_symrefs(&conn).await,
        vec![
            (
                "DANGLING_HEAD".to_string(),
                "refs/heads/two".to_string(),
                Some(wt2_id.clone()),
            ),
            (
                "refs/heads/shared-sym".to_string(),
                "refs/heads/main".to_string(),
                None,
            ),
        ],
        "GC of wt-one must preserve shared (NULL worktree_id) and wt-two symrefs"
    );
    conn.close().await.expect("close conn");

    // Simulate a legacy identity collision where another registered entry shares
    // wt2's worktree_id: GC must refuse cleanup and leave wt2's symref intact.
    let registry_path = main.join(".libra/worktrees.json");
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry_path).expect("read worktrees.json"))
            .expect("parse worktrees.json");
    let entries = state["entries"].as_array_mut().expect("entries array");
    let wt2_clone = entries
        .iter()
        .find(|e| e["name"] == "wt-two")
        .expect("wt-two entry")
        .clone();
    let mut colliding = wt2_clone;
    colliding["name"] = serde_json::json!("wt-two-alias");
    colliding["path"] = serde_json::json!(main.join(".libra/worktree/linked/wt-two-alias"));
    entries.push(colliding);
    fs::write(
        &registry_path,
        serde_json::to_vec_pretty(&state).expect("serialize worktrees.json"),
    )
    .expect("write colliding worktrees.json");

    fs::remove_dir_all(&wt2).expect("remove wt-two dir");
    let prune = run_libra_command(&["worktree", "prune", "--json"], main);
    assert!(
        !prune.status.success(),
        "prune must refuse ambiguous colliding worktree_id: stdout={} stderr={}",
        String::from_utf8_lossy(&prune.stdout),
        String::from_utf8_lossy(&prune.stderr)
    );
    let stderr = String::from_utf8_lossy(&prune.stderr);
    assert!(
        stderr.contains("share the id") || stderr.contains("LBR-CONFLICT-002"),
        "expected shared-identity refusal diagnostic, got stderr: {stderr}"
    );

    let conn = sy13_open_sqlite(main).await;
    assert_eq!(
        sy13_list_symrefs(&conn).await,
        vec![
            (
                "DANGLING_HEAD".to_string(),
                "refs/heads/two".to_string(),
                Some(wt2_id),
            ),
            (
                "refs/heads/shared-sym".to_string(),
                "refs/heads/main".to_string(),
                None,
            ),
        ],
        "shared worktree_id collision must preserve symbolic_reference rows"
    );
    conn.close().await.expect("close conn");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_gc_tolerates_pre_sy01_schema() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-legacy"], main),
        "add wt-legacy",
    );

    // Drop `symbolic_reference` while keeping schema_versions intact to simulate
    // a pre-SY-01 test database lacking the table during GC.
    let conn = sy13_open_sqlite(main).await;
    conn.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "DROP TABLE symbolic_reference",
    ))
    .await
    .expect("drop symbolic_reference");
    conn.close().await.expect("close conn");

    let remove = run_libra_command(&["worktree", "remove", "wt-legacy", "--delete-dir"], main);
    assert_cli_success(&remove, "remove wt-legacy on pre-SY-01 schema");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_worktree_gc_fault_fails_closed() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt_remove = main.join(".libra/worktree/linked/wt-fault-rm");
    let wt_prune = main.join(".libra/worktree/linked/wt-fault-prune");
    let wt_add = main.join(".libra/worktree/linked/wt-fault-add");

    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-fault-rm"], main),
        "add wt-fault-rm",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-fault-prune"], main),
        "add wt-fault-prune",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-fault-add"], main),
        "add wt-fault-add",
    );
    let id_rm = sy13_read_worktree_id(&wt_remove);
    let id_prune = sy13_read_worktree_id(&wt_prune);
    let id_add = sy13_read_worktree_id(&wt_add);
    assert_cli_success(
        &run_libra_command(
            &["worktree", "remove", "wt-fault-add", "--delete-dir"],
            main,
        ),
        "cleanly remove wt-fault-add before fault injection",
    );

    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/rm", Some(&id_rm)).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/prune", Some(&id_prune)).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/add", Some(&id_add)).await;
    conn.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE TRIGGER sy13_fail_delete BEFORE DELETE ON symbolic_reference \
         BEGIN SELECT RAISE(ABORT, 'sy13 injected gc fault'); END;",
    ))
    .await
    .expect("create fault trigger");
    conn.close().await.expect("close conn");

    // 1. `worktree remove --delete-dir` fails closed into tombstone without deleting the row.
    let rm_out = run_libra_command(
        &[
            "worktree",
            "remove",
            "wt-fault-rm",
            "--delete-dir",
            "--json",
        ],
        main,
    );
    assert_cli_success(&rm_out, "remove with gc fault produces tombstone");
    let rm_json: serde_json::Value =
        serde_json::from_slice(&rm_out.stdout).expect("parse remove json");
    assert_eq!(rm_json["data"]["tombstone"], true);
    assert_eq!(rm_json["data"]["registry_removed"], false);

    // 2. `worktree prune` fails closed into tombstone without pruning the entry.
    fs::remove_dir_all(&wt_prune).expect("delete wt-fault-prune dir");
    let prune_out = run_libra_command(&["worktree", "prune", "--json"], main);
    assert_cli_success(&prune_out, "prune with gc fault produces tombstone");
    let prune_json: serde_json::Value =
        serde_json::from_slice(&prune_out.stdout).expect("parse prune json");
    assert_eq!(prune_json["data"]["pruned_count"], 0);
    assert_eq!(
        prune_json["data"]["tombstoned"]
            .as_array()
            .expect("tombstoned")
            .len(),
        1
    );

    // 3. `worktree add` fails closed with non-zero exit and does not seed or register wt-fault-add.
    let add_out = run_libra_command(&["worktree", "add", "wt-fault-add"], main);
    assert!(
        !add_out.status.success(),
        "worktree add must abort fail-closed on symbolic_reference GC DB fault"
    );
    assert!(
        !wt_add.join(".libra").exists(),
        "failed worktree add must not seed target gitdir"
    );
    let reg_state: serde_json::Value = serde_json::from_slice(
        &fs::read(main.join(".libra/worktrees.json")).expect("read worktrees.json"),
    )
    .expect("parse worktrees.json");
    assert!(
        reg_state["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .all(|entry| entry["name"] != "wt-fault-add"),
        "failed worktree add must not register wt-fault-add: {reg_state}"
    );

    // All three rows must still be present because the trigger aborted every delete.
    let conn = sy13_open_sqlite(main).await;
    assert_eq!(sy13_list_symrefs(&conn).await.len(), 3);
    conn.close().await.expect("close conn");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sy13_dangling_head_worktree_lifecycle_fixture() {
    let repo = create_committed_repo_with_format("sha1");
    let main = repo.path();
    let wt = main.join(".libra/worktree/linked/wt-life");

    // Cycle 1: add -> plant DANGLING_HEAD -> remove --delete-dir -> verify purged -> re-add -> verify absent.
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-life"], main),
        "cycle 1 add",
    );
    let wt_id = sy13_read_worktree_id(&wt);
    let conn = sy13_open_sqlite(main).await;
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/missing-1", Some(&wt_id)).await;
    assert_eq!(sy13_list_symrefs(&conn).await.len(), 1);
    conn.close().await.expect("close conn");

    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "wt-life", "--delete-dir"], main),
        "cycle 1 remove",
    );
    let conn = sy13_open_sqlite(main).await;
    assert!(sy13_list_symrefs(&conn).await.is_empty());
    conn.close().await.expect("close conn");

    // Cycle 2: re-add same path -> verify no resurrection -> plant DANGLING_HEAD -> delete dir & prune -> re-add -> verify absent.
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-life"], main),
        "cycle 2 re-add",
    );
    assert_eq!(sy13_read_worktree_id(&wt), wt_id);
    let conn = sy13_open_sqlite(main).await;
    assert!(sy13_list_symrefs(&conn).await.is_empty());
    sy13_insert_symref(&conn, "DANGLING_HEAD", "refs/heads/missing-2", Some(&wt_id)).await;
    assert_eq!(sy13_list_symrefs(&conn).await.len(), 1);
    conn.close().await.expect("close conn");

    fs::remove_dir_all(&wt).expect("remove wt-life dir");
    assert_cli_success(
        &run_libra_command(&["worktree", "prune"], main),
        "cycle 2 prune",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-life"], main),
        "cycle 3 re-add",
    );
    let conn = sy13_open_sqlite(main).await;
    assert!(
        sy13_list_symrefs(&conn).await.is_empty(),
        "DANGLING_HEAD must stay purged across remove, prune, and same-path re-add"
    );
    conn.close().await.expect("close conn");
}

/// GIC-07 (`#686`, AC2, `DEFER-BR-02` / `t/t3200-branch.sh#39`, TC-0248):
/// `worktree add --detach` + `-C <wt> checkout --orphan` + `branch -m` on both
/// SQLite and pure-Redb.
#[test]
fn worktree_t3200_defer_br02_detach_orphan_branch_rename_tc0248() {
    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    let wt = p.join("orphan-wt");
    let wt_str = wt.to_str().expect("utf8 wt");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "--detach", wt_str], p),
        "worktree add --detach orphan-wt",
    );
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "checkout", "--orphan", "unborn-branch"], p),
        "-C orphan-wt checkout --orphan unborn-branch",
    );
    let sym = run_libra_command(&["-C", wt_str, "symbolic-ref", "HEAD"], p);
    assert_cli_success(&sym, "symbolic-ref HEAD in orphan wt");
    assert_eq!(
        String::from_utf8_lossy(&sym.stdout).trim(),
        "refs/heads/unborn-branch"
    );

    fs::write(wt.join("orphan.txt"), "orphan\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "add", "orphan.txt"], p),
        "add orphan",
    );
    assert_cli_success(
        &run_libra_command(
            &["-C", wt_str, "commit", "-m", "orphan root", "--no-verify"],
            p,
        ),
        "commit orphan",
    );
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "branch", "-m", "renamed-orphan"], p),
        "-C orphan-wt branch -m renamed-orphan",
    );
    let cur = run_libra_command(&["-C", wt_str, "branch", "--show-current"], p);
    assert_cli_success(&cur, "branch --show-current after rename");
    assert_eq!(
        String::from_utf8_lossy(&cur.stdout).trim(),
        "renamed-orphan"
    );
}
