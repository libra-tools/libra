//! Integration tests for reflog command with filtering functionality.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use clap::Parser;
use libra::{
    command::{commit, reflog},
    storage::runtime::open_git_store_read_only,
    utils::output::OutputConfig,
};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

/// Helper: Get the number of reflog entries for HEAD
async fn count_reflog_entries() -> usize {
    let storage = libra::utils::util::storage_path();
    let Ok(store) = open_git_store_read_only(&storage).await else {
        return 0;
    };
    store
        .list_reflog("HEAD", None, None)
        .await
        .map(|logs| logs.len())
        .unwrap_or(0)
}

#[test]
fn test_reflog_show_json_outputs_entries() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reflog", "show", "-n", "1"], repo.path());
    assert_cli_success(&output, "json reflog show");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reflog.show");
    assert_eq!(json["data"]["ref_name"], "HEAD");
    assert_eq!(json["data"]["count"], 1);
    assert!(json["data"]["total_count"].as_u64().unwrap_or_default() >= 1);

    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["selector"], "HEAD@{0}");
    assert_eq!(entries[0]["index"], 0);
    assert_eq!(entries[0]["ref_name"], "HEAD");
    assert!(entries[0]["new_oid"].as_str().unwrap_or_default().len() >= 7);
    assert_eq!(
        entries[0]["short_new_oid"]
            .as_str()
            .unwrap_or_default()
            .len(),
        7
    );
    assert!(
        entries[0]["commit"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("base")
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn test_reflog_bare_defaults_to_show() {
    let repo = create_committed_repo_via_cli();

    // No subcommand should behave like `reflog show HEAD`.
    let output = run_libra_command(&["--json", "reflog"], repo.path());
    assert_cli_success(&output, "bare json reflog");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reflog.show");
    assert_eq!(json["data"]["ref_name"], "HEAD");
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert!(!entries.is_empty(), "bare reflog should list HEAD entries");
    assert_eq!(entries[0]["selector"], "HEAD@{0}");
}

#[test]
fn test_reflog_show_json_invalid_date_reports_invalid_arguments() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--json", "reflog", "show", "--since", "not-a-date"],
        repo.path(),
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(report.message.contains("invalid --since date"));
}

#[test]
fn test_reflog_exists_machine_outputs_single_json_line() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--machine", "reflog", "exists", "HEAD"], repo.path());
    assert_cli_success(&output, "machine reflog exists");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );

    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(json["command"], "reflog.exists");
    assert_eq!(json["data"]["ref_name"], "HEAD");
    assert_eq!(json["data"]["exists"], true);
    assert!(output.stderr.is_empty());
}

#[test]
fn test_reflog_exists_json_missing_ref_reports_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--json", "reflog", "exists", "refs/heads/missing"],
        repo.path(),
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report
            .message
            .contains("reflog entry for 'refs/heads/missing' not found")
    );
}

#[test]
fn test_reflog_exists_json_expands_bare_branch_name() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reflog", "exists", "main"], repo.path());
    assert_cli_success(&output, "json reflog exists main");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reflog.exists");
    assert_eq!(json["data"]["ref_name"], "refs/heads/main");
    assert_eq!(json["data"]["exists"], true);
}

#[test]
fn test_reflog_delete_json_reports_deleted_count() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reflog", "delete", "HEAD@{0}"], repo.path());
    assert_cli_success(&output, "json reflog delete");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reflog.delete");
    assert_eq!(json["data"]["deleted_count"], 1);
    assert_eq!(json["data"]["selectors"][0], "HEAD@{0}");
    assert!(output.stderr.is_empty());
}

#[test]
fn test_reflog_delete_json_expands_bare_branch_selector() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reflog", "delete", "main@{0}"], repo.path());
    assert_cli_success(&output, "json reflog delete main@{0}");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reflog.delete");
    assert_eq!(json["data"]["deleted_count"], 1);
    assert_eq!(json["data"]["selectors"][0], "main@{0}");
}

#[test]
fn test_reflog_delete_json_missing_selector_reports_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reflog", "delete", "HEAD@{99}"], repo.path());

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(report.message.contains("HEAD@{99}"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_filters() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create some commits to generate reflog entries
    for i in 1..=3 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Verify: 3 reflog entries should exist (init + 3 commits = 4 entries total)
    let total_entries = count_reflog_entries().await;
    assert!(
        total_entries >= 3,
        "Expected at least 3 reflog entries, found {}",
        total_entries
    );

    // Test basic reflog show - should not panic
    let args = reflog::ReflogArgs::parse_from(["reflog", "show"]);
    reflog::execute(args).await;

    // Test with --grep filter - should not panic and filter works
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--grep", "commit"]);
    reflog::execute(args).await;
    // All our commits have "commit" in the message, so this should work

    // Test with --since filter (relative date) - should not panic
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--since", "1 hour ago"]);
    reflog::execute(args).await;

    // Test with combined filters - should not panic
    let args = reflog::ReflogArgs::parse_from([
        "reflog",
        "show",
        "--grep",
        "Test",
        "--since",
        "1 day ago",
    ]);
    reflog::execute(args).await;

    // Test with --pretty flag - should not panic
    let args = reflog::ReflogArgs::parse_from([
        "reflog",
        "show",
        "--since",
        "1 day ago",
        "--pretty",
        "oneline",
    ]);
    reflog::execute(args).await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_invalid_date() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create a commit
    let commit_args = commit::CommitArgs {
        message: Some("Test commit".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(commit_args).await;

    // Test with invalid date format - should return error, not panic
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--since", "invalid-date-format"]);
    let result = reflog::execute_safe(args, &OutputConfig::default()).await;
    assert!(
        result.is_err(),
        "invalid --since date should return an error"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_author_filter() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create commits with different authors
    for i in 1..=3 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Verify: reflog entries should exist
    let total_entries = count_reflog_entries().await;
    assert!(
        total_entries >= 3,
        "Expected at least 3 reflog entries, found {}",
        total_entries
    );

    // Test with --author filter (should work without error)
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--author", "test"]);
    reflog::execute(args).await; // Should filter entries by author

    // Test with case-insensitive author filter
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--author", "TEST"]);
    reflog::execute(args).await; // Should work the same as lowercase

    // Verify: author filter doesn't delete entries
    let entries_after = count_reflog_entries().await;
    assert_eq!(
        total_entries, entries_after,
        "Author filter should not delete reflog entries"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_number_limit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create 5 commits
    for i in 1..=5 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Verify: At least 5 reflog entries should exist
    let total_entries = count_reflog_entries().await;
    assert!(
        total_entries >= 5,
        "Expected at least 5 reflog entries, found {}",
        total_entries
    );

    // Test with -n limit (should work without error)
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "-n", "3"]);
    reflog::execute(args).await; // Should display only 3 most recent entries

    // Test with --number limit
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--number", "2"]);
    reflog::execute(args).await; // Should display only 2 most recent entries

    // Test that number limit doesn't affect total reflog count
    let entries_after = count_reflog_entries().await;
    assert_eq!(
        total_entries, entries_after,
        "Number limit should not delete reflog entries"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_combined_filters() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create commits
    for i in 1..=3 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Verify: reflog entries should exist
    let total_entries = count_reflog_entries().await;
    assert!(
        total_entries >= 3,
        "Expected at least 3 reflog entries, found {}",
        total_entries
    );

    // Test with combined filters: author + number
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--author", "test", "-n", "2"]);
    reflog::execute(args).await; // Should filter by author AND limit to 2 entries

    // Test with combined filters: since + author + number
    let args = reflog::ReflogArgs::parse_from([
        "reflog",
        "show",
        "--since",
        "1 day ago",
        "--author",
        "test",
        "--number",
        "5",
    ]);
    reflog::execute(args).await; // Should apply all three filters together

    // Verify: combined filters don't delete entries
    let entries_after = count_reflog_entries().await;
    assert_eq!(
        total_entries, entries_after,
        "Combined filters should not delete reflog entries"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_patch() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create commits with file changes
    for i in 1..=3 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Test with --patch flag (should work without error)
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--patch"]);
    reflog::execute(args).await; // Should complete without panic

    // Test with -p shorthand
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "-p"]);
    reflog::execute(args).await; // Should complete without panic

    // Test with patch and number limit
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--patch", "-n", "2"]);
    reflog::execute(args).await; // Should complete without panic
}

#[tokio::test]
#[serial(cwd)]
async fn test_reflog_show_with_stat() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    // Create commits
    for i in 1..=3 {
        let commit_args = commit::CommitArgs {
            message: Some(format!("Test commit {}", i)),
            file: None,
            allow_empty: true,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: true,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        commit::execute(commit_args).await;
    }

    // Test with --stat flag (should work without error)
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--stat"]);
    reflog::execute(args).await; // Should complete without panic

    // Test with stat and number limit
    let args = reflog::ReflogArgs::parse_from(["reflog", "show", "--stat", "-n", "2"]);
    reflog::execute(args).await; // Should complete without panic
}

/// `libra reflog --help` surfaces the EXAMPLES banner so users see the
/// three sub-commands (`show`, `delete`, `exists`) plus a filtered show,
/// a HEAD@{N} delete selector, and the JSON variant for agents. Cross-cutting
/// `--help` EXAMPLES rollout per `docs/development/commands/_general.md` item B.
#[test]
fn test_reflog_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for reflog --help");
    let output = run_libra_command(&["reflog", "--help"], repo.path());
    assert!(
        output.status.success(),
        "reflog --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "reflog --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra reflog show",
        "libra reflog show main --number 20",
        "libra reflog exists refs/heads/feature-x",
        "libra reflog delete HEAD@{2}",
        "libra reflog expire --all --dry-run",
        "libra reflog expire --expire=now --all",
        "libra reflog --json show HEAD",
    ] {
        assert!(
            stdout.contains(invocation),
            "reflog --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

// ── reflog expire ─────────────────────────────────────────────────────────

#[test]
fn test_reflog_expire_no_refs_exits_128() {
    // Intentional difference from Git's silent no-op: an explicit error.
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["reflog", "expire"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("no reflog specified"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_reflog_expire_invalid_date_reports_cli_002() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(
        &["reflog", "expire", "--all", "--expire=garbage"],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(stderr.contains("invalid expire time"), "stderr: {stderr}");
}

#[test]
fn test_reflog_expire_all_dry_run_no_change() {
    let repo = create_committed_repo_via_cli();

    let before = run_libra_command(&["--json", "reflog", "show", "HEAD"], repo.path());
    let before_count = parse_json_stdout(&before)["data"]["total_count"]
        .as_u64()
        .unwrap_or(0);
    assert!(before_count >= 1, "fixture should have reflog entries");

    // --expire=all marks everything, but --dry-run must not delete.
    let dry = run_libra_command(
        &["reflog", "expire", "--all", "--dry-run", "--expire=all"],
        repo.path(),
    );
    assert_cli_success(&dry, "reflog expire --all --dry-run");

    let after = run_libra_command(&["--json", "reflog", "show", "HEAD"], repo.path());
    let after_count = parse_json_stdout(&after)["data"]["total_count"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(before_count, after_count, "dry-run must not prune entries");
}

#[test]
fn test_reflog_expire_json_envelope_and_prunes() {
    let repo = create_committed_repo_via_cli();

    // Dry-run JSON envelope: each ref reports pruned > 0 under --expire=all.
    let dry = run_libra_command(
        &[
            "--json",
            "reflog",
            "expire",
            "--all",
            "--dry-run",
            "--expire=all",
        ],
        repo.path(),
    );
    assert_cli_success(&dry, "json reflog expire dry-run");
    let json = parse_json_stdout(&dry);
    assert_eq!(json["command"], "reflog.expire");
    let data = json["data"].as_array().expect("expire data array");
    assert!(!data.is_empty(), "expire should report at least one ref");
    assert!(data.iter().all(|entry| entry["ref_name"].is_string()));
    assert!(
        data.iter()
            .any(|entry| entry["pruned"].as_u64().unwrap_or(0) > 0),
        "under --expire=all some ref should report pruned entries: {json}"
    );

    // Real prune, then a follow-up dry-run should find nothing left to prune.
    let real = run_libra_command(&["reflog", "expire", "--all", "--expire=all"], repo.path());
    assert_cli_success(&real, "reflog expire --all --expire=all");

    let again = run_libra_command(
        &[
            "--json",
            "reflog",
            "expire",
            "--all",
            "--dry-run",
            "--expire=all",
        ],
        repo.path(),
    );
    assert_cli_success(&again, "second dry-run");
    let again_data = parse_json_stdout(&again)["data"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        again_data
            .iter()
            .all(|entry| entry["pruned"].as_u64().unwrap_or(0) == 0),
        "after a real prune nothing should remain to prune"
    );
}

#[test]
fn test_reflog_no_abbrev_shows_full_hash() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Default reflog abbreviates the object name to 7 chars.
    let abbrev = run_libra_command(&["reflog"], p);
    assert_cli_success(&abbrev, "reflog");
    let ab_out = String::from_utf8_lossy(&abbrev.stdout);
    let ab_hash = ab_out.split_whitespace().next().expect("abbreviated hash");
    assert_eq!(ab_hash.len(), 7, "default abbreviates to 7: {ab_out:?}");

    // --no-abbrev prints the full object name (40 hex for sha1, 64 for sha256).
    let full = run_libra_command(&["reflog", "show", "--no-abbrev"], p);
    assert_cli_success(&full, "reflog --no-abbrev");
    let full_out = String::from_utf8_lossy(&full.stdout);
    let full_hash = full_out.split_whitespace().next().expect("full hash");
    assert!(
        full_hash.len() == 40 || full_hash.len() == 64,
        "--no-abbrev shows the full object name (sha1=40/sha256=64): {full_out:?}"
    );
    assert!(
        full_hash.len() > ab_hash.len(),
        "full hash is longer than the abbreviation"
    );
    assert!(full_hash.starts_with(ab_hash), "abbrev is a prefix of full");
}

/// Issue #483: `reflog expire --dry-run` writes no objects.
#[test]
#[serial(cwd)]
fn test_reflog_expire_dry_run_writes_no_objects() {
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

    let ops_before = {
        let log_out = run_libra_command(&["--json", "op", "log"], p);
        assert_cli_success(&log_out, "op log before reflog dry-run");
        parse_json_stdout(&log_out)["data"]["operations"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    };
    let before = count_objects_snapshot(p);
    let out = run_libra_command(&["reflog", "expire", "--dry-run", "--all"], p);
    assert_cli_success(&out, "reflog expire --dry-run --all");
    assert_no_objects_written(p, &before, "reflog expire --dry-run");
    let ops_after_dry = {
        let log_out = run_libra_command(&["--json", "op", "log"], p);
        assert_cli_success(&log_out, "op log after reflog dry-run");
        parse_json_stdout(&log_out)["data"]["operations"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    };
    assert_eq!(
        ops_after_dry, ops_before,
        "reflog expire --dry-run must not record an operation"
    );

    // Non-preview form still executes its operation boundary.
    let real = run_libra_command(&["reflog", "expire", "--all"], p);
    assert_cli_success(&real, "reflog expire --all");
    let ops_after_real = {
        let log_out = run_libra_command(&["--json", "op", "log"], p);
        assert_cli_success(&log_out, "op log after reflog expire");
        parse_json_stdout(&log_out)["data"]["operations"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    };
    assert!(
        ops_after_real > ops_after_dry,
        "non-preview reflog expire must record an operation ({ops_after_dry} -> {ops_after_real})"
    );
}

#[test]
#[serial(cwd)]
fn reflog_limit_no_trailing_blank_line() {
    let repo = create_committed_repo_via_cli();
    let one = run_libra_command(&["reflog", "-1"], repo.path());
    assert_cli_success(&one, "reflog -1");
    let text = String::from_utf8_lossy(&one.stdout);
    assert_eq!(text.lines().count(), 1, "{text:?}");
    assert!(!text.ends_with("\n\n"), "{text:?}");

    let two = run_libra_command(&["reflog", "show", "-n", "2"], repo.path());
    assert_cli_success(&two, "reflog show -n 2");
    let text = String::from_utf8_lossy(&two.stdout);
    assert!(text.lines().all(|line| !line.is_empty()), "{text:?}");
}

#[test]
fn test_reflog_bare_log_options_matrix() {
    let repo = tempdir().expect("tempdir for reflog bare log options");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    for i in 1..=4 {
        fs::write(p.join("f.txt"), format!("v{i}\n")).expect("write f.txt");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("commit #{i}"), "--no-verify"], p),
            "commit",
        );
    }

    // M-REFLOG G1: bare `-3`, `-n 2`, `--max-count 2`
    let bare_3 = run_libra_command(&["reflog", "-3"], p);
    assert_cli_success(&bare_3, "reflog -3");
    let bare_3_out = String::from_utf8_lossy(&bare_3.stdout);
    assert_eq!(bare_3_out.lines().count(), 3, "bare -3: {bare_3_out}");
    assert!(bare_3_out.contains("HEAD@{0}:"), "{bare_3_out}");
    assert!(bare_3_out.contains("HEAD@{2}:"), "{bare_3_out}");

    let bare_n2 = run_libra_command(&["reflog", "-n", "2"], p);
    assert_cli_success(&bare_n2, "reflog -n 2");
    assert_eq!(String::from_utf8_lossy(&bare_n2.stdout).lines().count(), 2);

    let max_count = run_libra_command(&["reflog", "--max-count=2"], p);
    assert_cli_success(&max_count, "reflog --max-count=2");
    assert_eq!(
        String::from_utf8_lossy(&max_count.stdout).lines().count(),
        2
    );

    // M-REFLOG G2: `--date=iso` on both bare `reflog` and `reflog show`
    let bare_date = run_libra_command(&["reflog", "--date=iso", "-n", "1"], p);
    assert_cli_success(&bare_date, "reflog --date=iso -n 1");
    let bare_date_out = String::from_utf8_lossy(&bare_date.stdout);
    assert!(
        bare_date_out.contains("HEAD@{")
            && bare_date_out.contains(" +0000}:")
            && !bare_date_out.contains("HEAD@{0}"),
        "expected HEAD@{{<iso-date>}}, got: {bare_date_out}"
    );

    let show_date = run_libra_command(&["reflog", "show", "--date=iso", "-n", "1"], p);
    assert_cli_success(&show_date, "reflog show --date=iso -n 1");
    assert_eq!(
        String::from_utf8_lossy(&show_date.stdout),
        bare_date_out,
        "bare reflog and reflog show must agree on --date=iso"
    );

    // M-REFLOG G3: `--grep-reflog` and `--format=%gd` / `--format=%gd %gs` (t1411)
    let grep_reflog = run_libra_command(&["reflog", "--grep-reflog=commit #2", "-n", "1"], p);
    assert_cli_success(&grep_reflog, "reflog --grep-reflog");
    let grep_out = String::from_utf8_lossy(&grep_reflog.stdout);
    assert_eq!(grep_out.lines().count(), 1, "{grep_out}");
    assert!(grep_out.contains("commit #2"), "{grep_out}");

    let fmt_gd = run_libra_command(&["reflog", "--format=%gd", "-n", "2"], p);
    assert_cli_success(&fmt_gd, "reflog --format=%gd");
    let fmt_gd_lines: Vec<&str> = std::str::from_utf8(&fmt_gd.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(fmt_gd_lines, vec!["HEAD@{0}", "HEAD@{1}"]);

    let fmt_gd_date = run_libra_command(&["reflog", "--date=short", "--format=%gd", "-n", "1"], p);
    assert_cli_success(&fmt_gd_date, "reflog --date=short --format=%gd");
    let fmt_gd_date_line = String::from_utf8_lossy(&fmt_gd_date.stdout);
    assert!(
        fmt_gd_date_line.trim().starts_with("HEAD@{20") && fmt_gd_date_line.trim().ends_with('}'),
        "expected HEAD@{{YYYY-MM-DD}}, got: {fmt_gd_date_line:?}"
    );

    let fmt_gs = run_libra_command(&["reflog", "--format=%gd %gs", "-n", "1"], p);
    assert_cli_success(&fmt_gs, "reflog --format=%gd %gs");
    let fmt_gs_out = String::from_utf8_lossy(&fmt_gs.stdout);
    assert!(
        fmt_gs_out.trim().starts_with("HEAD@{0} commit: commit #4"),
        "expected %gd %gs output, got: {fmt_gs_out:?}"
    );

    // M-REFLOG G5: `reflog delete HEAD@{1}` removes the entry
    let before_del = run_libra_command(&["reflog", "--format=%gs"], p);
    assert_cli_success(&before_del, "reflog before delete");
    let before_count = String::from_utf8_lossy(&before_del.stdout).lines().count();
    let del = run_libra_command(&["reflog", "delete", "HEAD@{1}"], p);
    assert_cli_success(&del, "reflog delete HEAD@{1}");
    let after_del = run_libra_command(&["reflog", "--format=%gs"], p);
    assert_cli_success(&after_del, "reflog after delete");
    let after_text = String::from_utf8_lossy(&after_del.stdout);
    assert_eq!(after_text.lines().count(), before_count - 1);
    assert!(
        !after_text.contains("commit #3"),
        "HEAD@{{1}} (commit #3) should be deleted: {after_text}"
    );
}

#[test]
fn test_reflog_exists_exit_status() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // M-REFLOG G4: existing ref exits 0 with empty stdout and stderr.
    let ok = run_libra_command(&["reflog", "exists", "HEAD"], p);
    assert_eq!(ok.status.code(), Some(0));
    assert!(ok.stdout.is_empty(), "stdout should be empty");
    assert!(ok.stderr.is_empty(), "stderr should be empty");

    // Missing ref exits 1 silently (no stdout, no stderr).
    let missing = run_libra_command(&["reflog", "exists", "refs/heads/nope"], p);
    assert_eq!(
        missing.status.code(),
        Some(1),
        "expected exit 1, stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(
        missing.stdout.is_empty(),
        "missing reflog exists must not write stdout"
    );
    assert!(
        missing.stderr.is_empty(),
        "missing reflog exists must be silent on stderr, got: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

#[test]
fn reflog_custom_format_expands_hex_escapes_without_consuming_invalid_suffixes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_output = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head_output, "rev-parse HEAD");
    let head = String::from_utf8(head_output.stdout)
        .expect("HEAD object id is UTF-8")
        .trim()
        .to_owned();

    let output = run_libra_command(
        &[
            "reflog",
            "show",
            "--format=%x41|%x00|%x80|%xFF|%x0%H|%xGG|%x",
            "-n",
            "1",
        ],
        p,
    );
    assert_cli_success(&output, "reflog custom hexadecimal escapes");
    let rendered = output
        .stdout
        .strip_suffix(b"\n")
        .expect("custom reflog row ends with a newline");
    let mut expected = b"A|".to_vec();
    expected.push(0);
    expected.extend_from_slice(b"|");
    expected.push(0x80);
    expected.extend_from_slice(b"|");
    expected.push(0xff);
    expected.extend_from_slice(b"|%x0");
    expected.extend_from_slice(head.as_bytes());
    expected.extend_from_slice(b"|%xGG|%x");
    assert_eq!(rendered, expected);

    let newline = run_libra_command(&["reflog", "show", "--format=%x0A", "-n", "1"], p);
    assert_cli_success(&newline, "newline-only custom reflog format");
    assert_eq!(newline.stdout, b"\n\n");

    let trailing_newline = run_libra_command(&["reflog", "show", "--format=%H%x0A", "-n", "1"], p);
    assert_cli_success(
        &trailing_newline,
        "custom reflog format with trailing newline",
    );
    assert_eq!(trailing_newline.stdout, format!("{head}\n\n").into_bytes());
}

#[test]
fn reflog_root_and_later_commit_subjects_match_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "second", "--no-verify"],
            p,
        ),
        "second commit",
    );

    let custom = run_libra_command(&["reflog", "show", "--format=%gs"], p);
    assert_cli_success(&custom, "reflog commit subjects");
    assert_eq!(
        String::from_utf8_lossy(&custom.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec!["commit: second", "commit (initial): base"]
    );

    let log_walk = run_libra_command(&["log", "-g", "--format=%gs"], p);
    assert_cli_success(&log_walk, "log -g commit subjects");
    assert_eq!(
        String::from_utf8_lossy(&log_walk.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec!["commit: second", "commit (initial): base"]
    );

    let human = run_libra_command(&["reflog", "show"], p);
    assert_cli_success(&human, "human reflog commit subjects");
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(human.contains("commit: second"), "{human}");
    assert!(human.contains("commit (initial): base"), "{human}");

    let json = run_libra_command(&["--json", "reflog", "show"], p);
    assert_cli_success(&json, "JSON reflog commit subjects");
    let json = parse_json_stdout(&json);
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert_eq!(entries[0]["summary"], "commit: second");
    assert_eq!(entries[1]["summary"], "commit (initial): base");
}

#[test]
fn reflog_update_ref_subjects_are_exactly_the_reason() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base_output = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&base_output, "rev-parse base");
    let base = String::from_utf8(base_output.stdout)
        .expect("base object id is UTF-8")
        .trim()
        .to_owned();
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "second", "--no-verify"],
            p,
        ),
        "second commit",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-ref",
                "-m",
                "manual update",
                "refs/heads/main",
                &base,
            ],
            p,
        ),
        "update-ref with reason",
    );

    for ref_name in ["HEAD", "refs/heads/main"] {
        let output = run_libra_command(&["reflog", "show", ref_name, "--format=%gs", "-n", "1"], p);
        assert_cli_success(&output, "update-ref custom subject");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "manual update"
        );
    }

    let log_walk = run_libra_command(&["log", "-g", "--format=%gs", "-n", "1"], p);
    assert_cli_success(&log_walk, "log -g update-ref subject");
    assert_eq!(
        String::from_utf8_lossy(&log_walk.stdout).trim(),
        "manual update"
    );

    let json = run_libra_command(
        &["--json", "reflog", "show", "refs/heads/main", "-n", "1"],
        p,
    );
    assert_cli_success(&json, "update-ref JSON subject");
    assert_eq!(
        parse_json_stdout(&json)["data"]["entries"][0]["summary"],
        "manual update"
    );

    let batch = format!("create refs/heads/stdin-note {base}\n");
    assert_cli_success(
        &run_libra_command_with_stdin(&["update-ref", "-m", "stdin note", "--stdin"], p, &batch),
        "stdin update-ref with reason",
    );
    let stdin_subject = run_libra_command(
        &[
            "reflog",
            "show",
            "refs/heads/stdin-note",
            "--format=%gs",
            "-n",
            "1",
        ],
        p,
    );
    assert_cli_success(&stdin_subject, "stdin update-ref custom subject");
    assert_eq!(
        String::from_utf8_lossy(&stdin_subject.stdout).trim(),
        "stdin note"
    );
}

#[test]
fn reflog_show_distinguishes_missing_refs_from_existing_refs_without_logs() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let missing = run_libra_command(&["reflog", "show", "refs/heads/missing"], p);
    assert_eq!(missing.status.code(), Some(128));
    assert!(missing.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("ambiguous argument 'refs/heads/missing': unknown revision")
            && stderr.contains("Use '--' to separate paths from revisions"),
        "{stderr}"
    );

    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/no-logs", "HEAD"], p),
        "create tag with one reflog row",
    );
    assert_cli_success(
        &run_libra_command(&["reflog", "delete", "refs/tags/no-logs@{0}"], p),
        "remove the tag's only reflog row",
    );
    let empty = run_libra_command(&["reflog", "show", "refs/tags/no-logs"], p);
    assert_cli_success(&empty, "existing tag without reflog rows");
    assert!(empty.stdout.is_empty());
    assert!(empty.stderr.is_empty());

    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/deleted", "HEAD"], p),
        "create tag before deletion",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "-d", "refs/tags/deleted"], p),
        "delete tag while retaining stale reflog rows",
    );
    let deleted = run_libra_command(&["reflog", "show", "refs/tags/deleted"], p);
    assert_eq!(deleted.status.code(), Some(128));
    assert!(deleted.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&deleted.stderr)
            .contains("ambiguous argument 'refs/tags/deleted': unknown revision")
    );
}

#[test]
fn reflog_show_existing_pseudoref_without_logs() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["update-ref", "ORIG_HEAD", "HEAD"], p),
        "create ORIG_HEAD without reflog rows",
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "ORIG_HEAD"], p),
        "ORIG_HEAD remains present without reflog rows",
    );

    let output = run_libra_command(&["reflog", "show", "ORIG_HEAD"], p);
    assert_cli_success(&output, "existing ORIG_HEAD without reflog rows");
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn reflog_show_existing_ref_with_missing_object_is_not_unknown_revision() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base_output = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&base_output, "rev-parse dangling base");
    let base = String::from_utf8(base_output.stdout)
        .expect("base object id is UTF-8")
        .trim()
        .to_owned();
    assert_cli_success(
        &run_libra_command(&["branch", "dangling", &base], p),
        "create branch before removing its object",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "second", "--no-verify"],
            p,
        ),
        "move HEAD beyond the dangling branch",
    );
    let object = p
        .join(".libra")
        .join("objects")
        .join(&base[..2])
        .join(&base[2..]);
    fs::remove_file(&object).expect("remove the dangling branch target object");

    let output = run_libra_command(&["reflog", "show", "refs/heads/dangling"], p);
    assert_eq!(output.status.code(), Some(128));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("unknown revision"), "{stderr}");
    assert!(
        stderr.contains("failed to resolve reflog ref 'refs/heads/dangling'"),
        "{stderr}"
    );
    assert!(stderr.contains("LBR-REPO-002"), "{stderr}");
}

#[test]
fn reflog_show_omits_zero_new_oid_deletions_without_renumbering() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_output = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head_output, "rev-parse HEAD");
    let head = String::from_utf8(head_output.stdout)
        .expect("HEAD object id is UTF-8")
        .trim()
        .to_owned();

    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/recreated", &head], p),
        "create tag",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "-d", "refs/tags/recreated"], p),
        "delete tag",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/recreated", &head], p),
        "recreate tag",
    );

    let custom = run_libra_command(
        &["reflog", "show", "refs/tags/recreated", "--format=%gD:%H"],
        p,
    );
    assert_cli_success(&custom, "reflog with a deletion row");
    assert_eq!(
        String::from_utf8_lossy(&custom.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec![
            format!("refs/tags/recreated@{{0}}:{head}"),
            format!("refs/tags/recreated@{{2}}:{head}"),
        ]
    );

    let json = run_libra_command(&["--json", "reflog", "show", "refs/tags/recreated"], p);
    assert_cli_success(&json, "JSON reflog with a deletion row");
    let json = parse_json_stdout(&json);
    assert_eq!(json["data"]["count"], 2);
    assert_eq!(json["data"]["total_count"], 2);
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["index"], 0);
    assert_eq!(entries[0]["selector"], "refs/tags/recreated@{0}");
    assert_eq!(entries[0]["new_oid"], head);
    assert_eq!(entries[1]["index"], 2);
    assert_eq!(entries[1]["selector"], "refs/tags/recreated@{2}");
    assert_eq!(entries[1]["new_oid"], head);
}

#[cfg(feature = "storage-redb")]
#[test]
fn test_gc_expires_tag_reflogs_on_redb() {
    let repo = tempdir().expect("create redb gc reflog repo");
    let p = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], p, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Reflog Tester"], p, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "reflog@example.com"],
            p,
            &redb_env,
        ),
        "config user.email",
    );

    fs::write(p.join("a.txt"), "one\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &redb_env),
        "add a.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], p, &redb_env),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &redb_env).stdout,
    )
    .trim()
    .to_string();

    fs::write(p.join("a.txt"), "two\n").expect("write a.txt v2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &redb_env),
        "add a.txt v2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], p, &redb_env),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &redb_env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["tag", "--create-reflog", "v1", &c1], p, &redb_env),
        "create tag v1 with reflog",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["tag", "-f", "v1", &c2], p, &redb_env),
        "force-update tag v1",
    );

    let before_exists =
        run_libra_command_with_env(&["reflog", "exists", "refs/tags/v1"], p, &redb_env);
    assert_eq!(
        before_exists.status.code(),
        Some(0),
        "tag reflog must exist before gc"
    );

    // Expire all reflog entries during `libra gc`.
    assert_cli_success(
        &run_libra_command_with_env(&["config", "gc.reflogExpire", "all"], p, &redb_env),
        "config gc.reflogExpire=all",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["gc"], p, &redb_env),
        "run libra gc on redb",
    );

    let after_exists =
        run_libra_command_with_env(&["reflog", "exists", "refs/tags/v1"], p, &redb_env);
    assert_eq!(
        after_exists.status.code(),
        Some(1),
        "gc must expire refs/tags/v1 reflog on Redb"
    );

    // The tag ref itself must remain intact pointing to c2.
    let tag_tip = run_libra_command_with_env(&["rev-parse", "v1"], p, &redb_env);
    assert_cli_success(&tag_tip, "rev-parse v1 after gc");
    assert_eq!(String::from_utf8_lossy(&tag_tip.stdout).trim(), c2);
}

/// LG-25 (M-INTEROP I7 reflog): regression guard for `reflog delete HEAD@{1}`.
#[test]
fn test_reflog_delete_regression() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    std::fs::write(p.join("f2.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second commit", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    std::fs::write(p.join("f3.txt"), "three\n").expect("write f3");
    assert_cli_success(&run_libra_command(&["add", "f3.txt"], p), "add f3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "third commit", "--no-verify"], p),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let before = run_libra_command(&["reflog", "-n", "3"], p);
    assert_cli_success(&before, "reflog before delete");
    let before_text = String::from_utf8_lossy(&before.stdout);
    assert!(
        before_text.contains(&c2[..7]),
        "expected c2 in reflog before delete:\n{before_text}"
    );

    let deleted = run_libra_command(&["reflog", "delete", "HEAD@{1}"], p);
    assert_cli_success(&deleted, "reflog delete HEAD@{1}");

    let after = run_libra_command(&["reflog", "-n", "2"], p);
    assert_cli_success(&after, "reflog -n 2 after delete");
    let after_lines: Vec<&str> = std::str::from_utf8(&after.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(after_lines.len(), 2, "expected 2 entries: {after_lines:?}");
    assert!(
        after_lines[0].contains(&c3[..7]),
        "HEAD@{{0}} must still be c3: {:?}",
        after_lines[0]
    );
    assert!(
        after_lines[1].contains(&c1[..7]),
        "HEAD@{{1}} must now be c1 (c2 removed): {:?}",
        after_lines[1]
    );
    assert!(
        !after_lines.iter().any(|line| line.contains(&c2[..7])),
        "deleted entry c2 must not appear: {after_lines:?}"
    );
}
