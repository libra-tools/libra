//! Integration tests for `libra op` log/show/restore flows.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::path::Path;

use libra::{
    internal::{branch::Branch, head::Head},
    utils::test::ChangeDirGuard,
};
use serde_json::Value;

use super::*;

/// Run `libra op` in JSON mode and parse the command output.
fn run_json_op(repo: &Path, args: &[&str]) -> Value {
    let mut full_args = vec!["--json", "op"];
    full_args.extend_from_slice(args);

    let output = run_libra_command(&full_args, repo);
    assert_cli_success(&output, "op json command should succeed");
    parse_json_stdout(&output)
}

/// Return the newest operation id recorded in the repository.
fn latest_operation_id(repo: &Path) -> String {
    run_json_op(repo, &["log", "-n", "1"])["data"]["operations"][0]["op_id"]
        .as_str()
        .expect("expected latest operation id")
        .to_string()
}

/// Return the total number of operations visible in the repository log.
fn listed_operation_count(repo: &Path) -> u64 {
    run_json_op(repo, &["log", "-n", "20"])["data"]["total"]
        .as_u64()
        .expect("expected operation count")
}

/// Assert the stable invalid-target CLI error contract for `op show`/`op restore`.
fn assert_invalid_target_error(output: &std::process::Output, expected_message: &str) {
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(129));
    assert!(
        human.contains(expected_message),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
}

#[test]
/// Verifies that JSON `op log` output is ordered newest-first and reports totals.
fn test_op_log_json_lists_latest_operations_newest_first() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let topic = run_libra_command(&["branch", "topic"], repo.path());
    assert_cli_success(&topic, "branch topic");

    let json = run_json_op(repo.path(), &["log", "-n", "10", "--command", "branch"]);
    assert_eq!(json["command"], Value::String("op".to_string()));

    let data = &json["data"];
    assert_eq!(data["action"], Value::String("log".to_string()));
    assert_eq!(data["page"], Value::from(1));
    assert_eq!(data["per_page"], Value::from(10));
    assert_eq!(data["total"], Value::from(2));

    let operations = data["operations"]
        .as_array()
        .expect("expected operations array");
    assert_eq!(operations.len(), 2);
    assert_eq!(operations[0]["command_name"], "branch");
    assert_eq!(operations[0]["status"], "succeeded");
    assert!(
        operations[0]["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch topic")
    );
    assert!(
        operations[1]["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch feature")
    );
}

#[test]
/// Verifies that verbose log rendering includes the core metadata fields.
fn test_op_log_verbose_includes_core_fields() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let output = run_libra_command(&["op", "log", "-n", "1", "--verbose"], repo.path());
    assert_cli_success(&output, "op log --verbose");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("command: branch"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("description: create branch feature"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("actor: Test User"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("status: succeeded"),
        "unexpected stdout: {stdout}"
    );
}

#[test]
/// Verifies that page-two JSON log output returns the next older operation.
fn test_op_log_json_page_two_returns_older_operation() {
    let repo = create_committed_repo_via_cli();

    for branch_name in ["feature", "topic", "release"] {
        let output = run_libra_command(&["branch", branch_name], repo.path());
        assert_cli_success(&output, branch_name);
    }

    let page_one = run_json_op(
        repo.path(),
        &["log", "-n", "1", "--page", "1", "--command", "branch"],
    );
    let page_two = run_json_op(
        repo.path(),
        &["log", "-n", "1", "--page", "2", "--command", "branch"],
    );

    assert_eq!(page_one["data"]["page"], Value::from(1));
    assert_eq!(page_one["data"]["per_page"], Value::from(1));
    assert_eq!(page_one["data"]["total"], Value::from(3));
    assert_eq!(page_two["data"]["page"], Value::from(2));
    assert_eq!(page_two["data"]["per_page"], Value::from(1));
    assert_eq!(page_two["data"]["total"], Value::from(3));

    let first = &page_one["data"]["operations"][0];
    let second = &page_two["data"]["operations"][0];
    assert_ne!(first["op_id"], second["op_id"]);
    assert!(
        first["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch release")
    );
    assert!(
        second["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch topic")
    );
}

#[test]
/// `op restore` reproduces the target operation's exact branch set: a branch
/// created after the target operation is pruned on restore, while the branch
/// present in the target view (the default branch) survives.
fn test_op_restore_prunes_branches_absent_from_target_view() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // The default branch present at the snapshot point must survive the restore.
    let current = run_libra_command(&["branch", "--show-current"], p);
    let default_branch = String::from_utf8_lossy(&current.stdout).trim().to_string();
    assert!(!default_branch.is_empty(), "expected a current branch");

    // Establish a base operation whose view contains `keep` (and the default
    // branch) but not the yet-to-be-created `ephemeral`. Operations are only
    // recorded for ref-mutating commands, so a branch creation is the snapshot.
    assert_cli_success(&run_libra_command(&["branch", "keep"], p), "branch keep");
    let base_op = latest_operation_id(p);

    // Create a branch that is absent from the base operation's view.
    assert_cli_success(
        &run_libra_command(&["branch", "ephemeral"], p),
        "branch ephemeral",
    );
    let before = run_libra_command(&["branch"], p);
    assert!(
        String::from_utf8_lossy(&before.stdout).contains("ephemeral"),
        "the extra branch should exist before restore"
    );

    // Restore to the base operation — `ephemeral` must be pruned, while both the
    // default branch and `keep` (present in the target view) survive.
    let restore = run_json_op(p, &["restore", &base_op]);
    assert_eq!(restore["data"]["action"], "restore");

    let after = run_libra_command(&["branch"], p);
    let after_out = String::from_utf8_lossy(&after.stdout);
    assert!(
        !after_out.contains("ephemeral"),
        "the branch absent from the target view should be pruned: {after_out}"
    );
    assert!(
        after_out.contains(&default_branch),
        "the default branch present in the target view should survive: {after_out}"
    );
    assert!(
        after_out.contains("keep"),
        "the non-HEAD branch present in the target view should survive: {after_out}"
    );
}

#[test]
/// Part C W0 (§C.11): `op restore` refuses to prune/rewrite a branch that is
/// checked out in ANOTHER worktree — it would leave that worktree's HEAD
/// dangling. The guard fires before any write.
fn test_op_restore_refuses_branch_checked_out_in_another_worktree() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Base operation whose view contains the default branch but not `ephemeral`.
    assert_cli_success(&run_libra_command(&["branch", "keep"], p), "branch keep");
    let base_op = latest_operation_id(p);
    assert_cli_success(
        &run_libra_command(&["branch", "ephemeral"], p),
        "branch ephemeral",
    );

    // A linked worktree checks out `ephemeral` (the branch restore would prune).
    let parent = tempdir().unwrap();
    let wt = parent.path().join("wt");
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "wt", "--path", wt.to_str().unwrap()],
            p,
        ),
        "worktree add",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "ephemeral"], &wt),
        "wt switch ephemeral",
    );

    // Restoring to base_op would prune `ephemeral`, but it is checked out in the
    // linked worktree — the restore must be refused before any write.
    let restore = run_libra_command(&["op", "restore", &base_op], p);
    assert_ne!(
        restore.status.code(),
        Some(0),
        "op restore must refuse to prune a branch checked out elsewhere"
    );
    assert!(
        String::from_utf8_lossy(&restore.stderr).contains("checked out"),
        "names the collision: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    // `ephemeral` must still exist (no write happened).
    let after = run_libra_command(&["branch"], p);
    assert!(
        String::from_utf8_lossy(&after.stdout).contains("ephemeral"),
        "no branch was pruned"
    );
}

#[test]
/// `op restore --dry-run` previews the branches it would prune but performs no
/// writes — the branch absent from the target view must still exist afterward.
fn test_op_restore_dry_run_previews_prune_without_deleting() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(&run_libra_command(&["branch", "keep"], p), "branch keep");
    let base_op = latest_operation_id(p);
    assert_cli_success(
        &run_libra_command(&["branch", "ephemeral"], p),
        "branch ephemeral",
    );

    // Dry-run should NAME the branch it would prune...
    let preview = run_libra_command(&["op", "restore", &base_op, "--dry-run"], p);
    assert_cli_success(&preview, "op restore --dry-run");
    let preview_out = String::from_utf8_lossy(&preview.stdout);
    assert!(
        preview_out.contains("would be pruned") && preview_out.contains("ephemeral"),
        "dry-run should preview the prune of `ephemeral`: {preview_out}"
    );

    // ...but must NOT actually delete it.
    let after = run_libra_command(&["branch"], p);
    assert!(
        String::from_utf8_lossy(&after.stdout).contains("ephemeral"),
        "dry-run must not prune the branch"
    );
}

#[test]
/// Verifies that command filtering happens before pagination and preserves totals.
fn test_op_log_json_command_filter_preserves_filtered_total_across_pages() {
    let repo = create_committed_repo_via_cli();

    for branch_name in ["feature", "topic", "release"] {
        let output = run_libra_command(&["branch", branch_name], repo.path());
        assert_cli_success(&output, branch_name);
    }

    let target_op_id = latest_operation_id(repo.path());
    let restore = run_json_op(repo.path(), &["restore", &target_op_id]);
    assert_eq!(restore["data"]["action"], "restore");

    let page_one = run_json_op(
        repo.path(),
        &["log", "-n", "2", "--page", "1", "--command", "branch"],
    );
    let page_two = run_json_op(
        repo.path(),
        &["log", "-n", "2", "--page", "2", "--command", "branch"],
    );
    let restore_only = run_json_op(
        repo.path(),
        &["log", "-n", "10", "--page", "1", "--command", "op restore"],
    );

    assert_eq!(page_one["data"]["total"], Value::from(3));
    assert_eq!(page_one["data"]["page"], Value::from(1));
    assert_eq!(page_one["data"]["per_page"], Value::from(2));
    assert_eq!(
        page_one["data"]["operations"]
            .as_array()
            .expect("operations")
            .len(),
        2
    );
    assert_eq!(page_one["data"]["operations"][0]["command_name"], "branch");
    assert_eq!(page_one["data"]["operations"][1]["command_name"], "branch");
    assert!(
        page_one["data"]["operations"][0]["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch release")
    );
    assert!(
        page_one["data"]["operations"][1]["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch topic")
    );

    assert_eq!(page_two["data"]["total"], Value::from(3));
    assert_eq!(page_two["data"]["page"], Value::from(2));
    assert_eq!(page_two["data"]["per_page"], Value::from(2));
    assert_eq!(
        page_two["data"]["operations"]
            .as_array()
            .expect("operations")
            .len(),
        1
    );
    assert_eq!(page_two["data"]["operations"][0]["command_name"], "branch");
    assert!(
        page_two["data"]["operations"][0]["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch feature")
    );

    assert_eq!(restore_only["data"]["total"], Value::from(1));
    assert_eq!(
        restore_only["data"]["operations"][0]["command_name"],
        "op restore"
    );
}

#[test]
/// Verifies that human log output keeps the global `@{n}` index across filtered pages.
fn test_op_log_human_page_two_uses_filtered_global_index() {
    let repo = create_committed_repo_via_cli();

    for branch_name in ["feature", "topic", "release"] {
        let output = run_libra_command(&["branch", branch_name], repo.path());
        assert_cli_success(&output, branch_name);
    }

    let output = run_libra_command(
        &["op", "log", "-n", "1", "--page", "2", "--command", "branch"],
        repo.path(),
    );
    assert_cli_success(&output, "op log page 2 branch filter");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("shown 1"), "unexpected stdout: {stdout}");
    assert!(
        stdout.contains("@{1} branch"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("create branch topic"),
        "unexpected stdout: {stdout}"
    );
}

#[tokio::test]
/// Verifies mixed legacy/v2 log indices resolve identically through show,
/// restore, undo, and redo, including the v2 external snapshot entry.
async fn test_op_indices_share_mixed_legacy_v2_history_through_transitions() {
    let repo = create_committed_repo_via_cli();

    let branch = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch, "branch feature");

    std::fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nexternal workspace edit\n",
    )
    .expect("edit tracked file outside libra");
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add after external workspace edit");

    let log = run_json_op(repo.path(), &["log", "-n", "100"]);
    let operations = log["data"]["operations"]
        .as_array()
        .expect("operation array");
    let external = operations
        .iter()
        .find(|entry| entry["command_name"] == "external.snapshot")
        .expect("external snapshot in unified log");
    assert!(
        operations
            .iter()
            .any(|entry| entry["command_name"] == "branch")
    );
    assert!(
        operations
            .iter()
            .any(|entry| entry["command_name"] == "add")
    );

    for entry in operations.iter() {
        let index = entry["index"].as_u64().expect("global log index");
        let reference = format!("@{{{index}}}");
        let shown = run_json_op(repo.path(), &["show", &reference]);
        assert_eq!(
            shown["data"]["op_id"], entry["op_id"],
            "show {reference} must resolve to its log row"
        );
    }

    let external_index = external["index"].as_u64().expect("external index");
    let external_ref = format!("@{{{external_index}}}");
    let restored = run_json_op(
        repo.path(),
        &["restore", &external_ref, "--dry-run", "--force"],
    );
    assert_eq!(
        restored["data"]["receipt"]["target_op_id"], external["op_id"],
        "restore must retain the external snapshot's canonical index"
    );

    let legacy_branch = operations
        .iter()
        .find(|entry| entry["command_name"] == "branch")
        .expect("legacy branch operation in unified log");
    let legacy_index = legacy_branch["index"].as_u64().expect("legacy index");
    let legacy_ref = format!("@{{{legacy_index}}}");
    let legacy_restore = run_libra_command(
        &["op", "restore", &legacy_ref, "--dry-run", "--force"],
        repo.path(),
    );
    assert_cli_success(&legacy_restore, "restore legacy history index");
    let legacy_restore_stdout = String::from_utf8_lossy(&legacy_restore.stdout);
    let legacy_short_id = &legacy_branch["op_id"]
        .as_str()
        .expect("legacy operation id")[..8];
    assert!(
        legacy_restore_stdout.contains(&format!("Would restore to operation {legacy_short_id}")),
        "legacy restore must retain the unified log index: {legacy_restore_stdout}"
    );

    let add_entry = operations
        .iter()
        .find(|entry| entry["command_name"] == "add")
        .expect("v2 add operation in unified log");
    let add_index = add_entry["index"].as_u64().expect("add index");
    let add_ref = format!("@{{{add_index}}}");
    let undone = run_json_op(repo.path(), &["undo", "--force", &add_ref]);
    assert_eq!(
        undone["data"]["receipt"]["target_op_id"], add_entry["op_id"],
        "undo must use the operation selected from the unified log"
    );
    let undo_id = undone["data"]["receipt"]["new_op_id"]
        .as_str()
        .expect("undo operation id");
    assert_eq!(
        run_json_op(repo.path(), &["show", "@{0}"])["data"]["op_id"],
        undo_id
    );

    let redone = run_json_op(repo.path(), &["redo", "--force", "@{0}"]);
    let redo_id = redone["data"]["receipt"]["new_op_id"]
        .as_str()
        .expect("redo operation id");
    assert_eq!(
        run_json_op(repo.path(), &["show", "@{0}"])["data"]["op_id"],
        redo_id
    );

    let after_redo = run_json_op(repo.path(), &["log", "-n", "100"]);
    let rows = after_redo["data"]["operations"]
        .as_array()
        .expect("operation array after redo");
    let undo_entry = rows
        .iter()
        .find(|entry| entry["op_id"] == undo_id)
        .expect("undo operation after redo");
    let redo_entry = rows
        .iter()
        .find(|entry| entry["op_id"] == redo_id)
        .expect("redo operation after redo");
    let redo_ref = format!(
        "@{{{}}}",
        redo_entry["index"].as_u64().expect("redo index after redo")
    );
    let undo_ref = format!(
        "@{{{}}}",
        undo_entry["index"].as_u64().expect("undo index after redo")
    );
    let reverted = run_json_op(
        repo.path(),
        &[
            "revert",
            &redo_ref,
            "--parent",
            &undo_ref,
            "--force",
            "--dry-run",
        ],
    );
    assert_eq!(
        reverted["data"]["receipt"]["target_op_id"], redo_id,
        "revert target must resolve through the unified history"
    );
}

#[test]
/// V2 transitions resolve canonical indices after the v1 runtime is retired.
fn test_op_transitions_resolve_v2_indices_after_v1_retirement() {
    let repo = create_committed_repo_via_cli();
    let branch = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch, "branch feature");

    std::fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nexternal workspace edit\n",
    )
    .expect("edit tracked file outside libra");
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add after external workspace edit");

    let history = run_json_op(repo.path(), &["log", "-n", "100"]);
    let operations = history["data"]["operations"]
        .as_array()
        .expect("operation array");
    let external = operations
        .iter()
        .find(|entry| entry["command_name"] == "external.snapshot")
        .expect("external snapshot operation");
    let external_ref = format!(
        "@{{{}}}",
        external["index"]
            .as_u64()
            .expect("external operation index")
    );
    let v2 = operations
        .iter()
        .find(|entry| entry["command_name"] == "add")
        .expect("v2 add operation");
    let v2_ref = format!("@{{{}}}", v2["index"].as_u64().expect("v2 index"));

    let undo = run_json_op(repo.path(), &["undo", "--force", "--dry-run", &v2_ref]);
    assert_eq!(
        undo["data"]["receipt"]["target_op_id"], v2["op_id"],
        "v2 undo must resolve the canonical operation index"
    );

    let reverted = run_json_op(
        repo.path(),
        &[
            "revert",
            &v2_ref,
            "--parent",
            &external_ref,
            "--force",
            "--dry-run",
        ],
    );
    assert_eq!(
        reverted["data"]["receipt"]["target_op_id"], v2["op_id"],
        "v2 revert must resolve the canonical parent index"
    );
}

#[test]
/// Filtered pages keep the row's rank in the complete mixed-version history.
fn test_op_log_filtered_page_index_resolves_after_v2_entries() {
    let repo = create_committed_repo_via_cli();
    for branch_name in ["feature", "topic", "release"] {
        let branch = run_libra_command(&["branch", branch_name], repo.path());
        assert_cli_success(&branch, branch_name);
    }

    std::fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nexternal workspace edit\n",
    )
    .expect("edit tracked file outside libra");
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add after external workspace edit");

    let filtered = run_json_op(
        repo.path(),
        &["log", "-n", "1", "--page", "2", "--command", "branch"],
    );
    let entry = filtered["data"]["operations"][0].clone();
    let index = entry["index"].as_u64().expect("global history index");
    assert!(
        index >= 2,
        "filtered index must include newer non-branch rows"
    );
    let reference = format!("@{{{index}}}");
    let shown = run_json_op(repo.path(), &["show", &reference]);
    assert_eq!(shown["data"]["op_id"], entry["op_id"]);
}

#[test]
/// Verifies `switch -c` does not record a branch-only intermediate snapshot.
fn test_switch_create_branch_does_not_record_branch_operation() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["switch", "-c", "feature"], repo.path());
    assert_cli_success(&output, "switch -c feature");

    let json = run_json_op(repo.path(), &["log", "-n", "10", "--command", "branch"]);
    assert_eq!(json["data"]["total"], Value::from(0));
    assert_eq!(
        json["data"]["operations"]
            .as_array()
            .expect("operations array")
            .len(),
        0
    );
}

#[test]
/// Verifies that a command filter with no matches returns an empty JSON page.
fn test_op_log_json_no_match_filter_returns_empty_page() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let json = run_json_op(repo.path(), &["log", "-n", "5", "--command", "merge"]);
    assert_eq!(json["data"]["page"], Value::from(1));
    assert_eq!(json["data"]["per_page"], Value::from(5));
    assert_eq!(json["data"]["total"], Value::from(0));
    assert_eq!(
        json["data"]["operations"]
            .as_array()
            .expect("operations array")
            .len(),
        0
    );
}

#[test]
/// Verifies that page `0` and page-size `0` are normalized to safe defaults.
fn test_op_log_normalizes_zero_page_and_page_size() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let json = run_json_op(
        repo.path(),
        &["log", "-n", "0", "--page", "0", "--command", "branch"],
    );
    assert_eq!(json["data"]["page"], Value::from(1));
    assert_eq!(json["data"]["per_page"], Value::from(50));
    assert_eq!(json["data"]["total"], Value::from(1));
    assert_eq!(
        json["data"]["operations"]
            .as_array()
            .expect("operations array")
            .len(),
        1
    );
}

#[test]
/// Verifies that `op show @{0}` resolves to the newest recorded operation.
fn test_op_show_json_latest_index_resolves_to_branch_operation() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let json = run_json_op(repo.path(), &["show", "@{0}"]);
    assert_eq!(json["command"], Value::String("op".to_string()));

    let data = &json["data"];
    assert_eq!(data["action"], Value::String("show".to_string()));
    assert_eq!(data["command_name"], "branch");
    assert_eq!(data["actor"], "Test User");
    assert_eq!(data["status"], "succeeded");
    assert!(
        data["description"]
            .as_str()
            .expect("expected description")
            .contains("create branch feature")
    );
    assert!(data["op_id"].as_str().expect("expected op id").len() > 8);
    assert!(data["view_id"].as_str().expect("expected view id").len() > 8);
}

#[test]
/// Verifies that `op show --view` prints the captured snapshot refs and HEAD.
fn test_op_show_view_human_includes_snapshot_refs() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let output = run_libra_command(&["op", "show", "@{0}", "--view"], repo.path());
    assert_cli_success(&output, "op show --view");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("View Snapshot:"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("HEAD: main (branch)"),
        "unexpected stdout: {stdout}"
    );
    assert!(stdout.contains("feature:"), "unexpected stdout: {stdout}");
    assert!(stdout.contains("main:"), "unexpected stdout: {stdout}");
}

#[test]
/// Verifies that out-of-range indexed references map to the invalid-target error contract.
fn test_op_show_out_of_range_index_reports_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let output = run_libra_command(&["op", "show", "@{99}"], repo.path());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);

    assert_invalid_target_error(&output, "fatal: operation index 99 out of range");
    assert_eq!(
        report.hints,
        vec!["use 'libra op log' to see available operations"]
    );
}

#[test]
/// Verifies that malformed indexed references return the invalid-arguments contract.
fn test_op_show_invalid_index_format_reports_invalid_arguments() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let output = run_libra_command(&["op", "show", "@{abc}"], repo.path());
    let (human, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(
        human.contains("fatal: invalid operation index: @{abc}"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
    assert!(report.hints.is_empty());
}

#[test]
/// Verifies that a missing direct operation id returns the invalid-target contract.
fn test_op_show_unknown_operation_id_reports_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let missing_id = "00000000-0000-0000-0000-000000000000";
    let output = run_libra_command(&["op", "show", missing_id], repo.path());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);

    assert_invalid_target_error(
        &output,
        "fatal: operation '00000000-0000-0000-0000-000000000000' not found",
    );
    assert_eq!(
        report.hints,
        vec!["use 'libra op log' to list available operations"]
    );
}

#[test]
/// Verifies that `op restore --dry-run` previews work without recording a new operation.
fn test_op_restore_dry_run_does_not_record_new_operation() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let before = listed_operation_count(repo.path());
    let output = run_libra_command(&["op", "restore", "@{0}", "--dry-run"], repo.path());
    assert_cli_success(&output, "op restore --dry-run");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("Would restore to operation ")
            && stdout.contains("HEAD would become:")
            && stdout.contains("Refs that would be restored:"),
        "unexpected stdout: {stdout}"
    );

    let after = listed_operation_count(repo.path());
    assert_eq!(after, before, "dry-run must not append a new operation");
}

#[test]
/// Verifies that an out-of-range restore target fails without appending history.
fn test_op_restore_out_of_range_index_reports_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    let before = listed_operation_count(repo.path());
    let output = run_libra_command(&["op", "restore", "@{99}"], repo.path());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);

    assert_invalid_target_error(&output, "fatal: operation index 99 out of range");
    assert_eq!(
        report.hints,
        vec!["use 'libra op log' to see available operations"]
    );
    assert_eq!(listed_operation_count(repo.path()), before);
}

#[test]
/// Verifies that restore rejects a dirty worktree unless `--force` is supplied.
fn test_op_restore_dirty_worktree_is_rejected_without_recording_new_operation() {
    let repo = create_committed_repo_via_cli();

    let feature = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&feature, "branch feature");

    std::fs::write(repo.path().join("tracked.txt"), "tracked\ndirty change\n")
        .expect("failed to dirty tracked file");

    let before = listed_operation_count(repo.path());
    let output = run_libra_command(&["op", "restore", "@{0}"], repo.path());
    let (human, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(
        human.contains("fatal: working tree has uncommitted changes"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.category, "conflict");
    assert_eq!(report.exit_code, 128);
    assert_eq!(
        report.hints,
        vec!["use --force to restore anyway, or commit/stash changes first"]
    );

    let after = listed_operation_count(repo.path());
    assert_eq!(
        after, before,
        "rejected restore must not record a new operation"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Verifies that `op restore --force` proceeds on a dirty worktree and records history.
async fn test_op_restore_force_allows_dirty_worktree_and_emits_confirmation() {
    let repo = create_committed_repo_via_cli();

    let branch_output = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch_output, "branch feature");
    let target_op_id = latest_operation_id(repo.path());

    let _guard = ChangeDirGuard::new(repo.path());
    let base_commit = Head::current_commit()
        .await
        .expect("expected base HEAD commit")
        .to_string();

    let switch_output = run_libra_command(&["switch", "feature"], repo.path());
    assert_cli_success(&switch_output, "switch feature");

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nfeature commit\n")
        .expect("failed to update tracked file");
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add_output, "add tracked.txt");
    let commit_output = run_libra_command(
        &["commit", "-m", "feature update", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit_output, "commit feature update");

    std::fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nfeature commit\ndirty worktree\n",
    )
    .expect("failed to dirty tracked file");

    let before = listed_operation_count(repo.path());
    let output = run_libra_command(&["op", "restore", &target_op_id, "--force"], repo.path());
    assert_cli_success(&output, "op restore --force");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Restored to operation"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("New operation recorded:"),
        "unexpected stdout: {stdout}"
    );
    assert_eq!(listed_operation_count(repo.path()), before + 1);

    match Head::current().await {
        Head::Branch(branch_name) => assert_eq!(branch_name, "main"),
        other => panic!("expected HEAD to restore to main branch, got {other:?}"),
    }

    let feature_branch = Branch::find_branch_result("feature", None)
        .await
        .expect("feature branch lookup should succeed")
        .expect("feature branch should still exist after force restore");
    assert_eq!(feature_branch.commit.to_string(), base_commit);
}

#[tokio::test]
#[serial(cwd)]
async fn undo_restores_current_symbolic_branch_tip_and_preserves_other_refs() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let base_commit = Head::current_commit()
        .await
        .expect("base commit")
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature branch",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "side"], repo.path()),
        "create side branch",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "feature"], repo.path()),
        "switch to feature",
    );

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nfeature one\n")
        .expect("write first feature revision");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage first feature revision",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature one", "--no-verify"], repo.path()),
        "commit first feature revision",
    );
    let first_feature_commit = Head::current_commit()
        .await
        .expect("first feature commit")
        .to_string();

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nfeature two\n")
        .expect("write second feature revision");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage second feature revision",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature two", "--no-verify"], repo.path()),
        "commit second feature revision",
    );
    let second_feature_op = latest_operation_id(repo.path());
    assert_ne!(first_feature_commit, base_commit);

    assert_cli_success(
        &run_libra_command(&["op", "undo", "--force", &second_feature_op], repo.path()),
        "undo second feature commit",
    );

    assert_eq!(
        Head::current_commit()
            .await
            .expect("restored feature commit")
            .to_string(),
        first_feature_commit
    );
    assert!(matches!(
        Head::current().await,
        Head::Branch(branch) if branch == "feature"
    ));
    for (branch_name, expected) in [("feature", first_feature_commit), ("side", base_commit)] {
        let branch = Branch::find_branch_result(branch_name, None)
            .await
            .expect("branch lookup")
            .expect("branch exists");
        assert_eq!(branch.commit.to_string(), expected, "{branch_name} ref");
    }
}

#[test]
/// Verifies the first-batch happy path across `op log`, `op show`, and `op restore --dry-run`.
fn test_op_command_smoke_flow_covers_first_batch_chain() {
    let repo = create_committed_repo_via_cli();

    let branch_output = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch_output, "branch feature");

    let log_output = run_libra_command(&["op", "log", "-n", "10"], repo.path());
    assert_cli_success(&log_output, "op log");
    let log_stdout = String::from_utf8_lossy(&log_output.stdout);
    assert!(
        log_stdout.contains("branch"),
        "unexpected stdout: {log_stdout}"
    );

    let show_output = run_libra_command(&["op", "show", "@{0}"], repo.path());
    assert_cli_success(&show_output, "op show @{0}");
    let show_stdout = String::from_utf8_lossy(&show_output.stdout);
    assert!(
        show_stdout.contains("Command: branch"),
        "unexpected stdout: {show_stdout}"
    );

    let restore_output = run_libra_command(&["op", "restore", "@{0}", "--dry-run"], repo.path());
    assert_cli_success(&restore_output, "op restore --dry-run");
    let restore_stdout = String::from_utf8_lossy(&restore_output.stdout);
    assert!(
        restore_stdout.starts_with("Would restore to operation ")
            && restore_stdout.contains("HEAD would become:")
            && restore_stdout.contains("Refs that would be restored:"),
        "unexpected stdout: {restore_stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Verifies that JSON restore updates HEAD and refs while recording a new restore operation.
async fn test_op_restore_json_records_new_operation_and_restores_head_and_branch_ref() {
    let repo = create_committed_repo_via_cli();

    let branch_output = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch_output, "branch feature");
    let target_op_id = latest_operation_id(repo.path());

    let _guard = ChangeDirGuard::new(repo.path());
    let base_commit = Head::current_commit()
        .await
        .expect("expected base HEAD commit")
        .to_string();

    let switch_output = run_libra_command(&["switch", "feature"], repo.path());
    assert_cli_success(&switch_output, "switch feature");

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nfeature change\n")
        .expect("failed to update tracked file");

    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add_output, "add tracked.txt");

    let commit_output = run_libra_command(
        &["commit", "-m", "feature update", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit_output, "commit feature update");

    let feature_tip_before_restore = Head::current_commit()
        .await
        .expect("expected feature HEAD commit")
        .to_string();
    assert_ne!(feature_tip_before_restore, base_commit);

    let restore_json = run_json_op(repo.path(), &["restore", &target_op_id]);
    assert_eq!(restore_json["command"], Value::String("op".to_string()));
    assert_eq!(
        restore_json["data"]["action"],
        Value::String("restore".to_string())
    );
    assert_eq!(restore_json["data"]["target_op_id"], target_op_id);

    let new_op_id = restore_json["data"]["new_op_id"]
        .as_str()
        .expect("expected new operation id")
        .to_string();
    assert_ne!(
        new_op_id, target_op_id,
        "restore must record a new operation"
    );

    match Head::current().await {
        Head::Branch(branch_name) => assert_eq!(branch_name, "main"),
        other => panic!("expected HEAD to restore to main branch, got {other:?}"),
    }

    let restored_head = Head::current_commit()
        .await
        .expect("expected restored HEAD commit")
        .to_string();
    assert_eq!(restored_head, base_commit);

    let feature_branch = Branch::find_branch_result("feature", None)
        .await
        .expect("feature branch lookup should succeed")
        .expect("feature branch should still exist after restore");
    assert_eq!(feature_branch.commit.to_string(), base_commit);

    let latest_log = run_json_op(repo.path(), &["log", "-n", "1"]);
    assert_eq!(latest_log["data"]["operations"][0]["op_id"], new_op_id);
    assert_eq!(
        latest_log["data"]["operations"][0]["command_name"],
        "op restore"
    );
}

// ---------------------------------------------------------------------------
// BRL-01 (#574): branch query forms must not record Operation v2 entries.
// ---------------------------------------------------------------------------

fn branch_op_total(repo: &Path) -> u64 {
    run_json_op(repo, &["log", "-n", "20", "--command", "branch"])["data"]["total"]
        .as_u64()
        .expect("branch op total")
}

fn assert_branch_query_records_no_operation(repo: &Path, args: &[&str]) {
    let before = branch_op_total(repo);
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &format!("branch query {:?}", args));
    assert_eq!(
        branch_op_total(repo),
        before,
        "query {:?} must not record an operation",
        args
    );
}

fn assert_branch_mutating_records_one_operation(repo: &Path, args: &[&str]) {
    let before = branch_op_total(repo);
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &format!("branch mutating {:?}", args));
    assert_eq!(
        branch_op_total(repo),
        before + 1,
        "mutating {:?} must record exactly one operation",
        args
    );
}

#[test]
fn branch_query_bare_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch"]);
}

#[test]
fn branch_query_l_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "-l"]);
}

#[test]
fn branch_query_r_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "-r"]);
}

#[test]
fn branch_query_a_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "-a"]);
}

#[test]
fn branch_query_show_current_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--show-current"]);
}

#[test]
fn branch_query_verbose_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "-v"]);
}

#[test]
fn branch_query_contains_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--contains", "HEAD"]);
}

#[test]
fn branch_query_no_contains_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--no-contains", "HEAD"]);
}

#[test]
fn branch_query_merged_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--merged", "HEAD"]);
}

#[test]
fn branch_query_no_merged_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--no-merged", "HEAD"]);
}

#[test]
fn branch_query_points_at_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--points-at", "HEAD"]);
}

#[test]
fn branch_query_sort_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--sort=-committerdate"]);
}

#[test]
fn branch_query_format_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--format=%(refname)"]);
}

#[test]
fn branch_query_column_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--column=always"]);
}

#[test]
fn branch_query_no_column_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--no-column"]);
}

#[test]
fn branch_query_ignore_case_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_query_records_no_operation(repo.path(), &["branch", "--ignore-case"]);
}

/// Deterministic fixture for G17: fixed identity/dates, unsigned commit, one
/// tracked file. Captured before BRL-01 against the current build; absolute
/// paths do not appear in these outputs so no path normalisation is needed.
fn create_deterministic_branch_query_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    std::fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("tracked.txt");
    let date_env = [
        ("GIT_AUTHOR_NAME", "Test User"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test User"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1577836800 +0000"),
        ("GIT_COMMITTER_DATE", "1577836800 +0000"),
    ];
    let add = run_libra_command_with_env(&["add", "tracked.txt"], repo.path(), &date_env);
    assert_cli_success(&add, "add tracked.txt");
    let commit = run_libra_command_with_env(
        &["commit", "-m", "base", "--no-verify", "--no-gpg-sign"],
        repo.path(),
        &date_env,
    );
    assert_cli_success(&commit, "deterministic commit");
    repo
}

#[test]
fn branch_query_output_matches_inline_expected() {
    // Inline expected values captured from a deterministic fixture
    // (GIT_*_DATE=1577836800 +0000, identity Test User / test@example.com,
    // unsigned commit of tracked.txt only).
    const EXPECTED_OID: &str = "25471f99af82b4f8103225ecc9c08c2ec36b9dc5";
    const EXPECTED_HUMAN_LIST: &str = "* main\n";
    const EXPECTED_JSON_LIST: &str = "{\n  \"command\": \"branch\",\n  \"data\": {\n    \"action\": \"list\",\n    \"branches\": [\n      {\n        \"commit\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n        \"current\": true,\n        \"name\": \"main\"\n      }\n    ]\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_MACHINE_LIST: &str = "{\"command\":\"branch\",\"data\":{\"action\":\"list\",\"branches\":[{\"commit\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"current\":true,\"name\":\"main\"}]},\"exit_code\":0,\"ok\":true}\n";
    const EXPECTED_HUMAN_SHOW: &str = "main\n";
    const EXPECTED_JSON_SHOW: &str = "{\n  \"command\": \"branch\",\n  \"data\": {\n    \"action\": \"show-current\",\n    \"commit\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n    \"detached\": false,\n    \"name\": \"main\"\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_MACHINE_SHOW: &str = "{\"command\":\"branch\",\"data\":{\"action\":\"show-current\",\"commit\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"detached\":false,\"name\":\"main\"},\"exit_code\":0,\"ok\":true}\n";

    let repo = create_deterministic_branch_query_fixture();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse");
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        EXPECTED_OID,
        "fixture commit oid drifted; re-capture inline expected values"
    );

    let human = run_libra_command(&["branch", "-l"], repo.path());
    assert_cli_success(&human, "branch -l");
    assert_eq!(
        String::from_utf8_lossy(&human.stdout),
        EXPECTED_HUMAN_LIST,
        "human list"
    );

    let json = run_libra_command(&["--json", "branch", "-l"], repo.path());
    assert_cli_success(&json, "branch -l --json");
    assert_eq!(
        String::from_utf8_lossy(&json.stdout),
        EXPECTED_JSON_LIST,
        "json list"
    );

    let machine = run_libra_command(&["--machine", "branch", "-l"], repo.path());
    assert_cli_success(&machine, "branch -l --machine");
    assert_eq!(
        String::from_utf8_lossy(&machine.stdout),
        EXPECTED_MACHINE_LIST,
        "machine list"
    );

    let show_human = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&show_human, "show-current");
    assert_eq!(
        String::from_utf8_lossy(&show_human.stdout),
        EXPECTED_HUMAN_SHOW,
        "human show-current"
    );

    let show_json = run_libra_command(&["--json", "branch", "--show-current"], repo.path());
    assert_cli_success(&show_json, "show-current --json");
    assert_eq!(
        String::from_utf8_lossy(&show_json.stdout),
        EXPECTED_JSON_SHOW,
        "json show-current"
    );

    let show_machine = run_libra_command(&["--machine", "branch", "--show-current"], repo.path());
    assert_cli_success(&show_machine, "show-current --machine");
    assert_eq!(
        String::from_utf8_lossy(&show_machine.stdout),
        EXPECTED_MACHINE_SHOW,
        "machine show-current"
    );
}

#[test]
fn branch_guard_diff_reserved_word_rejected_unchanged() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["branch", "-v", "diff"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("reserved branch verb") || human.contains("`diff`"),
        "stderr={human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn branch_guard_reset_reserved_word_rejected_unchanged() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["branch", "-v", "reset"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("reserved branch verb") || human.contains("`reset`"),
        "stderr={human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn branch_guard_invalid_column_error_unchanged() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["branch", "--column=bogus"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn branch_mutating_create_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_branch_mutating_records_one_operation(repo.path(), &["branch", "feature"]);
}

#[test]
fn branch_mutating_delete_safe_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    assert_branch_mutating_records_one_operation(repo.path(), &["branch", "-d", "feature"]);
}

#[test]
fn branch_mutating_delete_force_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    assert_branch_mutating_records_one_operation(repo.path(), &["branch", "-D", "feature"]);
}

#[test]
fn branch_mutating_rename_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    assert_branch_mutating_records_one_operation(
        repo.path(),
        &["branch", "-m", "feature", "topic"],
    );
}

#[test]
fn branch_mutating_copy_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    assert_branch_mutating_records_one_operation(
        repo.path(),
        &["branch", "-c", "feature", "topic"],
    );
}

#[test]
fn branch_mutating_copy_force_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], repo.path()),
        "create topic",
    );
    assert_branch_mutating_records_one_operation(
        repo.path(),
        &["branch", "-C", "feature", "topic"],
    );
}

#[test]
fn branch_mutating_set_upstream_non_idempotent_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
            repo.path(),
        ),
        "remote add origin",
    );
    // First `-u origin/main` writes tracking config → must record an operation.
    assert_branch_mutating_records_one_operation(repo.path(), &["branch", "-u", "origin/main"]);
}

#[test]
fn branch_mutating_set_upstream_other_branch_records_operation() {
    // G28 / pre-BRL-01 drift regression: when HEAD already tracks origin/main,
    // `-u origin/main other` must still record — target is `other`, not HEAD.
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
            repo.path(),
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], repo.path()),
        "create other",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "origin/main"], repo.path()),
        "set current upstream to origin/main",
    );
    assert_branch_mutating_records_one_operation(
        repo.path(),
        &["branch", "-u", "origin/main", "other"],
    );
}

#[test]
fn branch_mutating_unset_upstream_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "upstream-tip"], repo.path()),
        "create upstream-tip",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "upstream-tip"], repo.path()),
        "set upstream",
    );
    assert_branch_mutating_records_one_operation(repo.path(), &["branch", "--unset-upstream"]);
}

#[test]
fn branch_mutating_edit_description_records_operation() {
    let repo = create_committed_repo_via_cli();
    let editor = repo.path().join("fake-editor.sh");
    std::fs::write(&editor, "#!/bin/sh\nprintf 'desc from test\\n' > \"$1\"\n")
        .expect("write editor");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&editor).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&editor, perms).unwrap();
    }
    let before = branch_op_total(repo.path());
    let output = run_libra_command_with_env(
        &["branch", "--edit-description"],
        repo.path(),
        &[("GIT_EDITOR", editor.to_str().unwrap())],
    );
    assert_cli_success(&output, "edit-description");
    assert_eq!(
        branch_op_total(repo.path()),
        before + 1,
        "edit-description must record an operation"
    );
}

#[test]
fn branch_mutating_reset_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature",
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse");
    let oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_branch_mutating_records_one_operation(
        repo.path(),
        &["branch", "reset", "feature", &oid],
    );
}

// ---------------------------------------------------------------------------
// BRL-02 (#574): tag / remote / reflog / notes query forms must not record
// Operation v2 entries. Mutating forms still record exactly one.
// ---------------------------------------------------------------------------

fn repository_op_total(repo: &Path, command: &str) -> u64 {
    run_json_op(repo, &["log", "-n", "50", "--command", command])["data"]["total"]
        .as_u64()
        .unwrap_or_else(|| panic!("{command} op total"))
}

fn assert_repository_query_records_no_operation(repo: &Path, command: &str, args: &[&str]) {
    let before = repository_op_total(repo, command);
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &format!("{command} query {args:?}"));
    assert_eq!(
        repository_op_total(repo, command),
        before,
        "query {args:?} must not record an operation"
    );
}

fn assert_repository_mutating_records_one_operation(repo: &Path, command: &str, args: &[&str]) {
    let before = repository_op_total(repo, command);
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &format!("{command} mutating {args:?}"));
    assert_eq!(
        repository_op_total(repo, command),
        before + 1,
        "mutating {args:?} must record exactly one operation"
    );
}

/// Point `origin` at this repository so offline and local-discovery remote
/// queries have a configured remote without leaving the machine.
fn add_self_as_origin(repo: &Path) {
    let url = repo.to_str().expect("repo path is utf-8");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", url], repo),
        "remote add origin",
    );
}

#[test]
fn repository_query_tag_bare_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag"]);
}

#[test]
fn repository_query_tag_l_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "-l"]);
}

#[test]
fn repository_query_tag_n_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    // clap requires the line count; bare `tag -n` is a usage error.
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "-n", "1"]);
}

#[test]
fn repository_query_tag_contains_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "tag",
        &["tag", "--contains", "HEAD"],
    );
}

#[test]
fn repository_query_tag_no_contains_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "tag",
        &["tag", "--no-contains", "HEAD"],
    );
}

#[test]
fn repository_query_tag_points_at_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "tag",
        &["tag", "--points-at", "HEAD"],
    );
}

#[test]
fn repository_query_tag_merged_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "--merged", "HEAD"]);
}

#[test]
fn repository_query_tag_no_merged_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "tag",
        &["tag", "--no-merged", "HEAD"],
    );
}

#[test]
fn repository_query_tag_sort_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "tag",
        &["tag", "--sort=creatordate"],
    );
}

#[test]
fn repository_query_tag_column_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "--column=always"]);
}

#[test]
fn repository_query_tag_no_column_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "--no-column"]);
}

#[test]
fn repository_query_tag_no_column_with_pattern_records_no_operation() {
    // Under TG-05 (Git `builtin/tag.c` parity), `--no-column` alone does not
    // imply list mode when a positional argument is present; `-l --no-column <pattern>`
    // is the read-only list form and must not record an operation.
    let repo = create_committed_repo_via_cli();
    assert_cli_success(&run_libra_command(&["tag", "v1"], repo.path()), "create v1");
    let before = repository_op_total(repo.path(), "tag");
    let output = run_libra_command(&["tag", "-l", "--no-column", "v1"], repo.path());
    assert_cli_success(&output, "tag -l --no-column v1");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.split_whitespace().next() == Some("v1")),
        "list mode must print v1, got {stdout:?}"
    );
    assert!(
        !stdout.contains("Created"),
        "must list rather than create, got {stdout:?}"
    );
    assert_eq!(
        repository_op_total(repo.path(), "tag"),
        before,
        "tag -l --no-column v1 must not record an operation"
    );
}

#[test]
fn repository_query_tag_verify_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "signed", "v1.0"], repo.path()),
        "create signed tag",
    );
    assert_repository_query_records_no_operation(repo.path(), "tag", &["tag", "--verify", "v1.0"]);
}

#[test]
fn repository_query_remote_v_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "remote", &["remote", "-v"]);
}

#[test]
fn repository_query_remote_get_url_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_query_records_no_operation(
        repo.path(),
        "remote",
        &["remote", "get-url", "origin"],
    );
}

#[test]
fn repository_query_remote_show_no_query_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_query_records_no_operation(
        repo.path(),
        "remote",
        &["remote", "show", "--no-query", "origin"],
    );
}

#[test]
fn repository_query_remote_prune_dry_run_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_query_records_no_operation(
        repo.path(),
        "remote",
        &["remote", "prune", "--dry-run", "origin"],
    );
}

/// G21: `remote show origin` (network/local query) is ReadOnly per the
/// 2026-10-01 audit. A self-remote keeps the query on this machine.
#[test]
fn repository_show_query_classification_matches_audit() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_query_records_no_operation(
        repo.path(),
        "remote",
        &["remote", "show", "origin"],
    );
}

#[test]
fn repository_query_reflog_show_bare_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "reflog", &["reflog"]);
}

#[test]
fn repository_query_reflog_show_explicit_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "reflog",
        &["reflog", "show", "HEAD"],
    );
}

#[test]
fn repository_query_reflog_exists_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "reflog",
        &["reflog", "exists", "HEAD"],
    );
}

#[test]
fn repository_query_reflog_expire_dry_run_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    // Bare `expire --dry-run` exits 128 ("no reflog specified"). `--all` is the
    // successful dry-run of the same read-only mode.
    assert_repository_query_records_no_operation(
        repo.path(),
        "reflog",
        &["reflog", "expire", "--all", "--dry-run"],
    );
}

#[test]
fn repository_query_notes_list_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "notes", &["notes", "list"]);
}

#[test]
fn repository_query_notes_show_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "hello"], repo.path()),
        "notes add",
    );
    assert_repository_query_records_no_operation(repo.path(), "notes", &["notes", "show", "HEAD"]);
}

#[test]
fn repository_query_notes_get_ref_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(repo.path(), "notes", &["notes", "get-ref"]);
}

#[test]
fn repository_query_notes_prune_dry_run_records_no_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_query_records_no_operation(
        repo.path(),
        "notes",
        &["notes", "prune", "--dry-run"],
    );
}

#[test]
fn repository_mutating_tag_create_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(repo.path(), "tag", &["tag", "v1.0"]);
}

#[test]
fn repository_mutating_tag_delete_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "v1.0"], repo.path()),
        "create tag",
    );
    assert_repository_mutating_records_one_operation(repo.path(), "tag", &["tag", "-d", "v1.0"]);
}

#[test]
fn repository_mutating_remote_add_records_operation() {
    let repo = create_committed_repo_via_cli();
    let url = repo.path().to_str().expect("utf-8 path");
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "add", "origin", url],
    );
}

#[test]
fn repository_mutating_remote_remove_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "remove", "origin"],
    );
}

#[test]
fn repository_mutating_remote_rename_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "rename", "origin", "upstream"],
    );
}

#[test]
fn repository_mutating_remote_set_url_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/other.git",
        ],
    );
}

#[test]
fn repository_mutating_remote_prune_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "prune", "origin"],
    );
}

#[test]
fn repository_mutating_remote_set_head_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    // Deleting an absent remote HEAD is a successful no-op write path.
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "set-head", "origin", "-d"],
    );
}

#[test]
fn repository_mutating_remote_set_branches_records_operation() {
    let repo = create_committed_repo_via_cli();
    add_self_as_origin(repo.path());
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "remote",
        &["remote", "set-branches", "origin", "main"],
    );
}

#[test]
fn repository_mutating_remote_update_records_operation() {
    let repo = create_committed_repo_via_cli();
    // No configured remotes: update resolves an empty set and still records.
    assert_repository_mutating_records_one_operation(repo.path(), "remote", &["remote", "update"]);
}

#[test]
fn repository_mutating_reflog_delete_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "reflog",
        &["reflog", "delete", "HEAD@{0}"],
    );
}

#[test]
fn repository_mutating_reflog_expire_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "reflog",
        &["reflog", "expire", "--all", "--expire=never"],
    );
}

#[test]
fn repository_mutating_notes_add_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "notes",
        &["notes", "add", "-m", "hello"],
    );
}

#[test]
fn repository_mutating_notes_append_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "notes",
        &["notes", "append", "-m", "more"],
    );
}

#[test]
fn repository_mutating_notes_edit_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "notes",
        &["notes", "edit", "-m", "edited"],
    );
}

#[test]
fn repository_mutating_notes_copy_records_operation() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    std::fs::write(path.join("f.txt"), "x\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], path), "add f.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], path),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "on head", "HEAD"], path),
        "notes add",
    );
    assert_repository_mutating_records_one_operation(
        path,
        "notes",
        &["notes", "copy", "HEAD", "HEAD~1"],
    );
}

#[test]
fn repository_mutating_notes_remove_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "hello"], repo.path()),
        "notes add",
    );
    assert_repository_mutating_records_one_operation(
        repo.path(),
        "notes",
        &["notes", "remove", "HEAD"],
    );
}

#[test]
fn repository_mutating_notes_merge_records_operation() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    std::fs::write(path.join("f.txt"), "x\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], path), "add f.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], path),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "notes",
                "--ref",
                "refs/notes/other",
                "add",
                "-m",
                "from other",
                "HEAD~1",
            ],
            path,
        ),
        "notes add on other ref",
    );
    assert_repository_mutating_records_one_operation(
        path,
        "notes",
        &["notes", "merge", "refs/notes/other"],
    );
}

#[test]
fn repository_mutating_notes_prune_records_operation() {
    let repo = create_committed_repo_via_cli();
    assert_repository_mutating_records_one_operation(repo.path(), "notes", &["notes", "prune"]);
}

fn query_stdout(repo: &Path, args: &[&str]) -> String {
    let output = run_libra_command(args, repo);
    assert_cli_success(&output, &format!("query output {args:?}"));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Replace absolute repo paths and wall-clock reflog timestamps so inline
/// expected text stays stable across machines.
fn normalize_repository_output(raw: &str, repo: &Path) -> String {
    let mut text = raw.to_string();
    let mut paths = vec![repo.to_path_buf()];
    if let Ok(canonical) = repo.canonicalize() {
        paths.push(canonical);
    }
    for path in paths {
        text = text.replace(&path.to_string_lossy().to_string(), "<REPO>");
    }
    text = strip_ansi(&text);
    text = replace_json_number_field(&text, "timestamp", "0");
    replace_json_string_field_matching_datetime(&text)
}

fn strip_ansi(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn replace_json_number_field(raw: &str, field: &str, replacement: &str) -> String {
    // Pretty JSON is `"timestamp": 123`; `--machine` is `"timestamp":123`.
    let needle = format!("\"{field}\":");
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(&needle) {
        let after_key = at + needle.len();
        let tail = &rest[after_key..];
        let ws = tail.len() - tail.trim_start().len();
        let digits = &tail[ws..];
        let end = digits
            .find(|ch: char| !ch.is_ascii_digit() && ch != '-')
            .unwrap_or(digits.len());
        if end == 0 {
            out.push_str(&rest[..after_key]);
            rest = &rest[after_key..];
            continue;
        }
        out.push_str(&rest[..at]);
        out.push_str(&needle);
        out.push_str(&tail[..ws]);
        out.push_str(replacement);
        rest = &digits[end..];
    }
    out.push_str(rest);
    out
}

fn replace_json_string_field_matching_datetime(raw: &str) -> String {
    let needle = "\"datetime\":";
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(needle) {
        let after_key = at + needle.len();
        let tail = &rest[after_key..];
        let ws = tail.len() - tail.trim_start().len();
        let quoted = &tail[ws..];
        if !quoted.starts_with('"') {
            out.push_str(&rest[..after_key]);
            rest = &rest[after_key..];
            continue;
        }
        let value_and_rest = &quoted[1..];
        let end = value_and_rest.find('"').unwrap_or(value_and_rest.len());
        let value = &value_and_rest[..end];
        if looks_like_reflog_datetime(value) {
            out.push_str(&rest[..at]);
            out.push_str(needle);
            out.push_str(&tail[..ws]);
            out.push_str("\"<DATETIME>\"");
        } else {
            out.push_str(&rest[..after_key + ws + 1 + end]);
            if end < value_and_rest.len() {
                out.push('"');
            }
        }
        let consumed = after_key + ws + 1 + end + usize::from(end < value_and_rest.len());
        rest = &rest[consumed..];
    }
    out.push_str(rest);
    out
}

fn looks_like_reflog_datetime(value: &str) -> bool {
    let mut parts = value.split_whitespace();
    let Some(weekday) = parts.next() else {
        return false;
    };
    matches!(
        weekday,
        "Sun" | "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat"
    ) && parts.count() == 5
}

const DETERMINISTIC_OID: &str = "25471f99af82b4f8103225ecc9c08c2ec36b9dc5";

#[test]
fn repository_output_tag_matches_inline_expected() {
    // Captured from the deterministic fixture (GIT_*_DATE=1577836800 +0000,
    // identity Test User / test@example.com, unsigned commit of tracked.txt)
    // after `tag v1` (lightweight; list hash is the commit oid).
    const EXPECTED_HUMAN: &str = "v1\n";
    const EXPECTED_JSON: &str = "{\n  \"command\": \"tag\",\n  \"data\": {\n    \"action\": \"list\",\n    \"tags\": [\n      {\n        \"hash\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n        \"message\": null,\n        \"name\": \"v1\",\n        \"tag_type\": \"lightweight\"\n      }\n    ]\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_MACHINE: &str = "{\"command\":\"tag\",\"data\":{\"action\":\"list\",\"tags\":[{\"hash\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"message\":null,\"name\":\"v1\",\"tag_type\":\"lightweight\"}]},\"exit_code\":0,\"ok\":true}\n";

    let repo = create_deterministic_branch_query_fixture();
    let head = query_stdout(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(
        head.trim(),
        DETERMINISTIC_OID,
        "fixture commit oid drifted; re-capture inline expected values"
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v1"], repo.path()),
        "create lightweight v1",
    );
    let before = repository_op_total(repo.path(), "tag");
    assert_eq!(
        query_stdout(repo.path(), &["tag", "-l"]),
        EXPECTED_HUMAN,
        "human tag -l"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--json", "tag", "-l"]),
        EXPECTED_JSON,
        "json tag -l"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--machine", "tag", "-l"]),
        EXPECTED_MACHINE,
        "machine tag -l"
    );
    assert_eq!(repository_op_total(repo.path(), "tag"), before);
}

#[test]
fn repository_output_remote_matches_inline_expected() {
    // `user:s3cret` must not survive `remote -v` / `get-url`.
    const SECRET_URL: &str = "https://user:s3cret@example.com/repo.git";
    const EXPECTED_HUMAN: &str = "\
origin\thttps://example.com/repo.git (fetch)
origin\thttps://example.com/repo.git (push)
";
    const EXPECTED_JSON: &str = "{\n  \"command\": \"remote\",\n  \"data\": {\n    \"action\": \"list\",\n    \"remotes\": [\n      {\n        \"fetch_urls\": [\n          \"https://example.com/repo.git\"\n        ],\n        \"name\": \"origin\",\n        \"push_urls\": [\n          \"https://example.com/repo.git\"\n        ]\n      }\n    ],\n    \"verbose\": true\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_MACHINE: &str = "{\"command\":\"remote\",\"data\":{\"action\":\"list\",\"remotes\":[{\"fetch_urls\":[\"https://example.com/repo.git\"],\"name\":\"origin\",\"push_urls\":[\"https://example.com/repo.git\"]}],\"verbose\":true},\"exit_code\":0,\"ok\":true}\n";
    const EXPECTED_GET_URL: &str = "https://example.com/repo.git\n";

    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", SECRET_URL], repo.path()),
        "remote add with credentials",
    );
    let before = repository_op_total(repo.path(), "remote");
    for got in [
        query_stdout(repo.path(), &["remote", "-v"]),
        query_stdout(repo.path(), &["--json", "remote", "-v"]),
        query_stdout(repo.path(), &["--machine", "remote", "-v"]),
        query_stdout(repo.path(), &["remote", "get-url", "origin"]),
    ] {
        assert!(
            !got.contains("s3cret") && !got.contains("user:"),
            "credential leaked in remote query output: {got:?}"
        );
    }
    assert_eq!(
        query_stdout(repo.path(), &["remote", "-v"]),
        EXPECTED_HUMAN,
        "human remote -v"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--json", "remote", "-v"]),
        EXPECTED_JSON,
        "json remote -v"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--machine", "remote", "-v"]),
        EXPECTED_MACHINE,
        "machine remote -v"
    );
    assert_eq!(
        query_stdout(repo.path(), &["remote", "get-url", "origin"]),
        EXPECTED_GET_URL,
        "human remote get-url"
    );
    assert_eq!(repository_op_total(repo.path(), "remote"), before);
}

#[test]
fn repository_output_reflog_matches_inline_expected() {
    // Human oneline has no clock. JSON `timestamp` / `datetime` are wall-clock
    // and are normalized before the inline compare.
    const EXPECTED_HUMAN: &str = "25471f9 HEAD@{0}: commit (initial): base\n";
    const EXPECTED_JSON: &str = "{\n  \"command\": \"reflog.show\",\n  \"data\": {\n    \"count\": 1,\n    \"entries\": [\n      {\n        \"action\": \"commit\",\n        \"commit\": {\n          \"author\": {\n            \"email\": \"test@example.com\",\n            \"name\": \"Test User\"\n          },\n          \"message\": \"base\"\n        },\n        \"committer\": {\n          \"email\": \"test@example.com\",\n          \"name\": \"Test User\"\n        },\n        \"datetime\": \"<DATETIME>\",\n        \"index\": 0,\n        \"message\": \"base\",\n        \"new_oid\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n        \"old_oid\": \"0000000000000000000000000000000000000000\",\n        \"patch\": null,\n        \"ref_name\": \"HEAD\",\n        \"selector\": \"HEAD@{0}\",\n        \"short_new_oid\": \"25471f9\",\n        \"stat\": null,\n        \"summary\": \"commit (initial): base\",\n        \"timestamp\": 0\n      }\n    ],\n    \"filters\": {\n      \"author\": null,\n      \"grep\": null,\n      \"number\": null,\n      \"patch\": false,\n      \"since\": null,\n      \"stat\": false,\n      \"until\": null\n    },\n    \"pretty\": \"oneline\",\n    \"ref_name\": \"HEAD\",\n    \"total_count\": 1\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_MACHINE: &str = "{\"command\":\"reflog.show\",\"data\":{\"count\":1,\"entries\":[{\"action\":\"commit\",\"commit\":{\"author\":{\"email\":\"test@example.com\",\"name\":\"Test User\"},\"message\":\"base\"},\"committer\":{\"email\":\"test@example.com\",\"name\":\"Test User\"},\"datetime\":\"<DATETIME>\",\"index\":0,\"message\":\"base\",\"new_oid\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"old_oid\":\"0000000000000000000000000000000000000000\",\"patch\":null,\"ref_name\":\"HEAD\",\"selector\":\"HEAD@{0}\",\"short_new_oid\":\"25471f9\",\"stat\":null,\"summary\":\"commit (initial): base\",\"timestamp\":0}],\"filters\":{\"author\":null,\"grep\":null,\"number\":null,\"patch\":false,\"since\":null,\"stat\":false,\"until\":null},\"pretty\":\"oneline\",\"ref_name\":\"HEAD\",\"total_count\":1},\"exit_code\":0,\"ok\":true}\n";

    let repo = create_deterministic_branch_query_fixture();
    let head = query_stdout(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(head.trim(), DETERMINISTIC_OID);
    let before = repository_op_total(repo.path(), "reflog");
    assert_eq!(
        normalize_repository_output(&query_stdout(repo.path(), &["reflog"]), repo.path()),
        EXPECTED_HUMAN,
        "human reflog"
    );
    assert_eq!(
        normalize_repository_output(
            &query_stdout(repo.path(), &["--json", "reflog", "show", "HEAD"]),
            repo.path()
        ),
        EXPECTED_JSON,
        "json reflog show"
    );
    assert_eq!(
        normalize_repository_output(
            &query_stdout(repo.path(), &["--machine", "reflog", "show", "HEAD"]),
            repo.path()
        ),
        EXPECTED_MACHINE,
        "machine reflog show"
    );
    assert_eq!(repository_op_total(repo.path(), "reflog"), before);
}

#[test]
fn repository_output_notes_matches_inline_expected() {
    // Note blob is `Blob::from_content("pinned")` on the deterministic commit.
    const NOTE_HASH: &str = "e5df6cee8ea5bf2847658b99ebccea657e698c61";
    const EXPECTED_LIST_HUMAN: &str =
        "e5df6cee8ea5bf2847658b99ebccea657e698c61 25471f99af82b4f8103225ecc9c08c2ec36b9dc5\n";
    const EXPECTED_SHOW_HUMAN: &str = "pinned";
    const EXPECTED_GET_REF_HUMAN: &str = "refs/notes/commits\n";
    const EXPECTED_LIST_JSON: &str = "{\n  \"command\": \"notes\",\n  \"data\": {\n    \"action\": \"list\",\n    \"notes\": [\n      {\n        \"annotated_object\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n        \"note_hash\": \"e5df6cee8ea5bf2847658b99ebccea657e698c61\"\n      }\n    ],\n    \"ref\": \"refs/notes/commits\"\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_LIST_MACHINE: &str = "{\"command\":\"notes\",\"data\":{\"action\":\"list\",\"notes\":[{\"annotated_object\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"note_hash\":\"e5df6cee8ea5bf2847658b99ebccea657e698c61\"}],\"ref\":\"refs/notes/commits\"},\"exit_code\":0,\"ok\":true}\n";
    const EXPECTED_GET_REF_JSON: &str = "{\n  \"command\": \"notes\",\n  \"data\": {\n    \"action\": \"get-ref\",\n    \"ref\": \"refs/notes/commits\"\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_GET_REF_MACHINE: &str = "{\"command\":\"notes\",\"data\":{\"action\":\"get-ref\",\"ref\":\"refs/notes/commits\"},\"exit_code\":0,\"ok\":true}\n";
    const EXPECTED_SHOW_JSON: &str = "{\n  \"command\": \"notes\",\n  \"data\": {\n    \"action\": \"show\",\n    \"note_hash\": \"e5df6cee8ea5bf2847658b99ebccea657e698c61\",\n    \"object\": \"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\n    \"ref\": \"refs/notes/commits\",\n    \"text\": \"pinned\"\n  },\n  \"exit_code\": 0,\n  \"ok\": true\n}\n";
    const EXPECTED_SHOW_MACHINE: &str = "{\"command\":\"notes\",\"data\":{\"action\":\"show\",\"note_hash\":\"e5df6cee8ea5bf2847658b99ebccea657e698c61\",\"object\":\"25471f99af82b4f8103225ecc9c08c2ec36b9dc5\",\"ref\":\"refs/notes/commits\",\"text\":\"pinned\"},\"exit_code\":0,\"ok\":true}\n";

    let repo = create_deterministic_branch_query_fixture();
    let head = query_stdout(repo.path(), &["rev-parse", "HEAD"]);
    assert_eq!(head.trim(), DETERMINISTIC_OID);
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "pinned"], repo.path()),
        "notes add pinned",
    );
    let before = repository_op_total(repo.path(), "notes");
    assert_eq!(
        query_stdout(repo.path(), &["notes", "list"]),
        EXPECTED_LIST_HUMAN,
        "human notes list"
    );
    assert_eq!(
        query_stdout(repo.path(), &["notes", "show"]),
        EXPECTED_SHOW_HUMAN,
        "human notes show"
    );
    assert_eq!(
        query_stdout(repo.path(), &["notes", "get-ref"]),
        EXPECTED_GET_REF_HUMAN,
        "human notes get-ref"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--json", "notes", "list"]),
        EXPECTED_LIST_JSON,
        "json notes list"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--machine", "notes", "list"]),
        EXPECTED_LIST_MACHINE,
        "machine notes list"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--json", "notes", "get-ref"]),
        EXPECTED_GET_REF_JSON,
        "json notes get-ref"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--machine", "notes", "get-ref"]),
        EXPECTED_GET_REF_MACHINE,
        "machine notes get-ref"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--json", "notes", "show"]),
        EXPECTED_SHOW_JSON,
        "json notes show"
    );
    assert_eq!(
        query_stdout(repo.path(), &["--machine", "notes", "show"]),
        EXPECTED_SHOW_MACHINE,
        "machine notes show"
    );
    assert!(
        EXPECTED_SHOW_JSON.contains(NOTE_HASH),
        "show expectation must pin the note blob"
    );
    assert_eq!(repository_op_total(repo.path(), "notes"), before);
}

fn op_count(p: &Path) -> usize {
    let out = run_libra_command(&["--json", "op", "log"], p);
    assert_cli_success(&out, "op log");
    let json = parse_json_stdout(&out);
    json["data"]["operations"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0)
}

/// Issue #483: the preview exemption is narrow — real worktree mutations still
/// record an operation, while the `-n` form does not.
#[test]
#[serial_test::serial(cwd)]
fn test_worktree_mutations_still_record_operations() {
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
    fs::write(p.join("f"), "changed\n").unwrap();

    let before = op_count(p);
    assert_cli_success(&run_libra_command(&["add", "-u"], p), "add -u");
    let after = op_count(p);
    assert!(after > before, "real mutation records an operation");

    // A subsequent preview does not.
    fs::write(p.join("f"), "changed again\n").unwrap();
    let before_preview = op_count(p);
    assert_cli_success(&run_libra_command(&["add", "-n", "-u"], p), "add -n -u");
    assert_eq!(op_count(p), before_preview, "preview records no operation");
}

#[cfg(unix)]
#[test]
fn snapshot_scan_does_not_traverse_leading_symlinks() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (path, content) in [("a/b/c/d", "d\n"), ("a/b-2/c/d", "d\n"), ("a/x", "x\n")] {
        std::fs::create_dir_all(p.join(path).parent().unwrap()).unwrap();
        std::fs::write(p.join(path), content).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "add tree");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tree", "--no-gpg-sign"], p),
        "commit tree",
    );
    std::fs::remove_dir_all(p.join("a/b")).unwrap();
    std::os::unix::fs::symlink("b-2", p.join("a/b")).unwrap();
    std::fs::remove_dir_all(p.join("a/b-2")).unwrap();
    std::os::unix::fs::symlink("b", p.join("a/b-2")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add -A");
    let staged = run_libra_command(&["ls-files", "-s", "a/b", "a/b-2"], p);
    let lines: Vec<&str> = String::from_utf8_lossy(&staged.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>()
        .leak()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines.iter().all(|line| line.starts_with("120000 ")));
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "loop", "--no-gpg-sign"], p),
        "commit loop",
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "reset hard");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
}
