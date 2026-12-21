//! Integration tests for the grep command.

use std::{
    fs,
    path::{Path, PathBuf},
};

use libra::{
    command::{
        add::{self, AddArgs},
        branch::{self, BranchArgs},
        commit::{self, CommitArgs},
    },
    utils::{output::OutputConfig, test},
};
use serde_json::Value;
use serial_test::serial;
use tempfile::tempdir;

use super::{
    assert_cli_success, parse_cli_error_stderr, parse_json_stdout, run_libra_command,
    run_libra_command_with_env,
};

async fn add_and_commit(message: &str, pathspec: Vec<String>) {
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec,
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
    .expect("failed to add files");

    commit::execute_safe(
        CommitArgs {
            message: Some(message.to_string()),
            allow_empty: false,
            conventional: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: false,
            all: false,
            no_verify: true,
            author: None,
            file: None,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("failed to commit files");
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_working_tree_searches_only_tracked_files() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("tracked.txt", "needle in tracked file\n").expect("failed to write tracked file");
    add_and_commit("add tracked file", vec!["tracked.txt".to_string()]).await;

    fs::write("tracked.txt", "needle in tracked file\nupdated needle\n")
        .expect("failed to update tracked file");
    fs::write("untracked.txt", "needle in untracked file\n")
        .expect("failed to write untracked file");

    let output = run_libra_command(&["--json=compact", "grep", "needle"], repo.path());
    assert_cli_success(&output, "grep should succeed for tracked files only");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    let paths: Vec<&str> = matches
        .iter()
        .map(|entry| entry["path"].as_str().expect("expected match path"))
        .collect();

    assert!(paths.iter().all(|path| *path == "tracked.txt"));
    assert!(
        matches
            .iter()
            .any(|entry| entry["line"] == "updated needle")
    );
    assert!(!paths.contains(&"untracked.txt"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_untracked_searches_untracked_non_ignored_files() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("tracked.txt", "needle in tracked file\n").expect("write tracked");
    add_and_commit("add tracked file", vec!["tracked.txt".to_string()]).await;
    fs::write("untracked.txt", "needle in untracked file\n").expect("write untracked");
    fs::write(".libraignore", "ignored.txt\n").expect("write ignore");
    fs::write("ignored.txt", "needle in ignored file\n").expect("write ignored");

    let output = run_libra_command(
        &["--json=compact", "grep", "--untracked", "needle"],
        repo.path(),
    );
    assert_cli_success(&output, "grep --untracked should succeed");
    let json = parse_json_stdout(&output);
    let paths: Vec<String> = json["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path").to_string())
        .collect();

    // Tracked AND untracked (non-ignored) are searched; the ignored file is not.
    assert!(
        paths
            .iter()
            .any(|candidate| candidate.as_str() == "tracked.txt"),
        "tracked searched: {paths:?}"
    );
    assert!(
        paths
            .iter()
            .any(|candidate| candidate.as_str() == "untracked.txt"),
        "untracked non-ignored searched: {paths:?}"
    );
    assert!(
        !paths
            .iter()
            .any(|candidate| candidate.as_str() == "ignored.txt"),
        "ignored file is not searched: {paths:?}"
    );

    // --untracked conflicts with --cached (clap, exit 129).
    let conflict = run_libra_command(&["grep", "--untracked", "--cached", "needle"], repo.path());
    assert_eq!(conflict.status.code(), Some(129));

    // --untracked with a --tree revision is a command-level grep error.
    let with_tree = run_libra_command(
        &["grep", "--untracked", "--tree", "HEAD", "needle"],
        repo.path(),
    );
    assert_eq!(with_tree.status.code(), Some(2));
    let (_stderr, report) = parse_cli_error_stderr(&with_tree.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn test_grep_no_index_searches_filesystem_without_repository() {
    // `--no-index` works with no `.libra` present and greps the filesystem recursively.
    let dir = tempdir().expect("failed to create temp dir");
    let p = dir.path();
    fs::write(p.join("a.txt"), "needle x\n").expect("write a");
    fs::create_dir(p.join("d")).expect("mkdir d");
    fs::write(p.join("d").join("b.txt"), "needle y\n").expect("write b");

    let output = run_libra_command(&["--json=compact", "grep", "--no-index", "needle"], p);
    assert_cli_success(&output, "grep --no-index without a repository");
    let json = parse_json_stdout(&output);
    let paths: Vec<String> = json["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path").to_string())
        .collect();
    assert!(
        paths.iter().any(|path| path == "a.txt"),
        "a.txt searched: {paths:?}"
    );
    assert!(
        paths.iter().any(|path| path == "d/b.txt"),
        "nested d/b.txt searched recursively: {paths:?}"
    );

    // A path argument restricts the walk to that subtree.
    let scoped = run_libra_command(&["--json=compact", "grep", "--no-index", "needle", "d"], p);
    assert_cli_success(&scoped, "grep --no-index d");
    let scoped_paths: Vec<String> = parse_json_stdout(&scoped)["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path").to_string())
        .collect();
    assert_eq!(
        scoped_paths,
        vec!["d/b.txt".to_string()],
        "scoped to d/: {scoped_paths:?}"
    );

    // --no-index conflicts with --cached (clap, exit 129).
    let conflict = run_libra_command(&["grep", "--no-index", "--cached", "needle"], p);
    assert_eq!(conflict.status.code(), Some(129));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_no_index_searches_ignored_files_inside_repo() {
    // Inside a repository, `--no-index` searches every file, including ignored ones
    // (it does not honor ignore rules), unlike a normal grep.
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("tracked.txt", "needle tracked\n").expect("write tracked");
    add_and_commit("add tracked", vec!["tracked.txt".to_string()]).await;
    fs::write(".libraignore", "ignored.txt\n").expect("write ignore");
    fs::write("ignored.txt", "needle ignored\n").expect("write ignored");

    let output = run_libra_command(
        &["--json=compact", "grep", "--no-index", "needle"],
        repo.path(),
    );
    assert_cli_success(&output, "grep --no-index inside repo");
    let paths: Vec<String> = parse_json_stdout(&output)["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("path").to_string())
        .collect();
    assert!(
        paths.iter().any(|path| path == "tracked.txt"),
        "tracked searched: {paths:?}"
    );
    assert!(
        paths.iter().any(|path| path == "ignored.txt"),
        "ignored file IS searched under --no-index: {paths:?}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_after_context_marks_context_lines() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("f.txt", "alpha\nNEEDLE\nbeta\ngamma\n").expect("failed to write file");
    add_and_commit("add f", vec!["f.txt".to_string()]).await;

    let output = run_libra_command(
        &["--json=compact", "grep", "-A", "1", "NEEDLE"],
        repo.path(),
    );
    assert_cli_success(&output, "grep -A 1 should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    // The match line plus one trailing context line.
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["line"], "NEEDLE");
    assert_eq!(matches[0]["line_number"], 2);
    // Real match lines omit the is_context field (serde skip when false).
    assert!(matches[0].get("is_context").is_none_or(|v| v == false));
    assert_eq!(matches[1]["line"], "beta");
    assert_eq!(matches[1]["line_number"], 3);
    assert_eq!(matches[1]["is_context"], true);
    // total_matches counts only real matches, not context lines.
    assert_eq!(json["data"]["total_matches"], 1);
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_perl_regexp_unsupported_syntax_is_rejected() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("f.txt", "needle\n").expect("failed to write file");
    add_and_commit("add f", vec!["f.txt".to_string()]).await;

    // ADR-LG-09: `\K` is an intentional unsupported-feature error.
    let output = run_libra_command(&["grep", "-P", r"\Kneedle"], repo.path());
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not supported"),
        "unexpected stderr: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_tree_head_searches_committed_content() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("history.txt", "present in head\n").expect("failed to write file");
    add_and_commit("add history file", vec!["history.txt".to_string()]).await;

    fs::write("history.txt", "working tree only\n").expect("failed to update file");

    let output = run_libra_command(
        &["--json=compact", "grep", "--tree", "HEAD", "present"],
        repo.path(),
    );
    assert_cli_success(&output, "grep --tree HEAD should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");

    assert_eq!(
        json["data"]["context"],
        Value::String("tree:HEAD".to_string())
    );
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], Value::String("history.txt".to_string()));
    assert_eq!(
        matches[0]["line"],
        Value::String("present in head".to_string())
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_tree_accepts_branch_revisions() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("branch.txt", "main branch text\n").expect("failed to write file");
    add_and_commit("base commit", vec!["branch.txt".to_string()]).await;

    branch::execute_safe(
        BranchArgs {
            subcommand: None,
            format: None,
            no_column: false,
            new_branch: Some("feature/grep-tree".to_string()),
            commit_hash: None,
            list: false,
            delete: None,
            delete_safe: None,
            set_upstream_to: None,
            track: None,
            no_track: false,
            unset_upstream: None,
            edit_description: None,
            show_current: false,
            rename: Vec::new(),
            copy: Vec::new(),
            copy_force: Vec::new(),
            remotes: false,
            all: false,
            contains: Vec::new(),
            no_contains: Vec::new(),
            points_at: None,
            merged: None,
            no_merged: None,
            sort: None,
            ignore_case: false,
            column: None,
            verbose: 0,
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .expect("failed to create branch");

    fs::write("branch.txt", "feature branch text\n").expect("failed to update file");
    add_and_commit("update current branch", vec!["branch.txt".to_string()]).await;

    let output = run_libra_command(
        &[
            "--json=compact",
            "grep",
            "--tree",
            "feature/grep-tree",
            "main",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "grep should resolve branch revisions");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");

    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0]["line"],
        Value::String("main branch text".to_string())
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_word_regexp_preserves_regex_semantics() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("words.txt", "foo\nbar\nfoobar\nbarista\n").expect("failed to write file");
    add_and_commit("add words file", vec!["words.txt".to_string()]).await;

    let output = run_libra_command(&["--json=compact", "grep", "-w", "foo|bar"], repo.path());
    assert_cli_success(&output, "-w should preserve regex alternation semantics");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    let lines: Vec<&str> = matches
        .iter()
        .map(|entry| entry["line"].as_str().expect("expected matched line"))
        .collect();
    assert_eq!(lines, vec!["foo", "bar"]);
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_tree_reports_invalid_revision() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("tracked.txt", "tracked\n").expect("failed to write file");
    add_and_commit("add tracked file", vec!["tracked.txt".to_string()]).await;

    let output = run_libra_command(
        &["--json=compact", "grep", "--tree", "missing-ref", "tracked"],
        repo.path(),
    );
    assert!(
        !output.status.success(),
        "grep with invalid revision should fail"
    );

    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(report.message.contains("invalid revision: missing-ref"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_byte_offset_reports_zero_based_match_offset() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("offset.txt", "alpha\nfoo bar\n").expect("failed to write file");
    add_and_commit("add offset file", vec!["offset.txt".to_string()]).await;

    let output = run_libra_command(&["--json=compact", "grep", "-b", "bar"], repo.path());
    assert_cli_success(&output, "grep -b should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], Value::String("offset.txt".to_string()));
    assert_eq!(matches[0]["byte_offset"], Value::from(4));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_tree_skips_large_blob_files() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    let large_content = "needle\n".repeat(90_000);
    fs::write("large.txt", large_content).expect("failed to write large file");
    add_and_commit("add large file", vec!["large.txt".to_string()]).await;

    let output = run_libra_command(
        &["--json=compact", "grep", "--tree", "HEAD", "needle"],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(1));
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["total_matches"], Value::from(0));
    assert_eq!(json["data"]["total_files"], Value::from(0));
    assert_eq!(json["data"]["matches"], Value::Array(Vec::new()));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_reports_total_files_as_number_of_matched_files() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "needle once\n").expect("failed to write a.txt");
    fs::write("b.txt", "needle twice\nneedle again\n").expect("failed to write b.txt");
    fs::write("c.txt", "no match here\n").expect("failed to write c.txt");
    add_and_commit(
        "add multiple files",
        vec![
            "a.txt".to_string(),
            "b.txt".to_string(),
            "c.txt".to_string(),
        ],
    )
    .await;

    let output = run_libra_command(&["--json=compact", "grep", "needle"], repo.path());
    assert_cli_success(&output, "grep should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["total_files"], Value::from(2));
    assert_eq!(json["data"]["total_matches"], Value::from(3));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_count_reports_matching_lines_per_file() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("count.txt", "needle needle\nneedle again\nnone\n")
        .expect("failed to write count file");
    add_and_commit("add count file", vec!["count.txt".to_string()]).await;

    let output = run_libra_command(&["--json=compact", "grep", "-c", "needle"], repo.path());
    assert_cli_success(&output, "grep -c should succeed");

    let json = parse_json_stdout(&output);
    let counts = json["data"]["counts"]
        .as_array()
        .expect("expected grep counts array");

    assert_eq!(json["data"]["total_files"], Value::from(1));
    assert_eq!(json["data"]["total_matches"], Value::from(2));
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0]["path"], Value::String("count.txt".to_string()));
    assert_eq!(counts[0]["count"], Value::from(2));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_files_without_matches_uses_plural_json_field() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("match.txt", "needle here\n").expect("failed to write match file");
    fs::write("miss.txt", "nothing here\n").expect("failed to write miss file");
    add_and_commit(
        "add match and miss files",
        vec!["match.txt".to_string(), "miss.txt".to_string()],
    )
    .await;

    let output = run_libra_command(&["--json=compact", "grep", "-L", "needle"], repo.path());
    assert_cli_success(&output, "grep -L should succeed");

    let json = parse_json_stdout(&output);
    let misses = json["data"]["files_without_matches"]
        .as_array()
        .expect("expected files_without_matches array");

    assert_eq!(json["data"]["total_files"], Value::from(1));
    assert_eq!(misses.len(), 1);
    assert_eq!(misses[0], Value::String("miss.txt".to_string()));
    assert_eq!(json["data"]["files_without_match"], Value::Null);
    assert_eq!(json["data"]["files_with_matches"], Value::Null);
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_multiple_regexp_patterns_match_any() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("multi.txt", "alpha\nbeta\ngamma\n").expect("failed to write file");
    add_and_commit("add multi file", vec!["multi.txt".to_string()]).await;

    let output = run_libra_command(
        &["--json=compact", "grep", "-e", "alpha", "-e", "gamma"],
        repo.path(),
    );
    assert_cli_success(&output, "grep with multiple -e patterns should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    assert_eq!(matches.len(), 2);
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_reads_patterns_from_file() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("target.txt", "alpha\nbeta\ngamma\n").expect("failed to write file");
    fs::write("patterns.txt", "beta\ngamma\n").expect("failed to write pattern file");
    add_and_commit("add target file", vec!["target.txt".to_string()]).await;

    let output = run_libra_command(
        &["--json=compact", "grep", "-f", "patterns.txt"],
        repo.path(),
    );
    assert_cli_success(&output, "grep -f should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    assert_eq!(matches.len(), 2);
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_invalid_pattern_file_returns_structured_error() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    let output = run_libra_command(
        &["--json=compact", "grep", "-f", "missing.txt"],
        repo.path(),
    );
    assert!(
        !output.status.success(),
        "grep with missing pattern file should fail"
    );

    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        report
            .message
            .contains("failed to read pattern file 'missing.txt'")
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_tree_large_blob_emits_warning_in_json() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    let large_content = "needle\n".repeat(90_000);
    fs::write("large-warning.txt", large_content).expect("failed to write large file");
    add_and_commit(
        "add large warning file",
        vec!["large-warning.txt".to_string()],
    )
    .await;

    let output = run_libra_command(
        &["--json=compact", "grep", "--tree", "HEAD", "needle"],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(1));

    let json = parse_json_stdout(&output);
    let warnings = json["data"]["warnings"]
        .as_array()
        .expect("expected warnings array");
    assert!(!warnings.is_empty());
    assert!(warnings[0]["path"] == "large-warning.txt");
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_grep_working_tree_symlink_emits_warning_and_skips_target() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("real.txt", "needle\n").expect("failed to write real file");
    fs::write("link.txt", "needle\n").expect("failed to write tracked file");
    add_and_commit(
        "add target and tracked path",
        vec!["real.txt".to_string(), "link.txt".to_string()],
    )
    .await;
    fs::remove_file("link.txt").expect("failed to remove tracked file");
    symlink("real.txt", "link.txt").expect("failed to create symlink");

    let output = run_libra_command(&["--json=compact", "grep", "needle"], repo.path());
    assert_cli_success(&output, "grep should succeed while skipping symlink");

    let json = parse_json_stdout(&output);
    let warnings = json["data"]["warnings"]
        .as_array()
        .expect("expected warnings array");
    assert!(warnings.iter().any(|warning| warning["path"] == "link.txt"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_returns_nonzero_when_no_matches_found() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("nomatch.txt", "alpha\nbeta\n").expect("failed to write file");
    add_and_commit("add no-match file", vec!["nomatch.txt".to_string()]).await;

    let output = run_libra_command(&["grep", "needle"], repo.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr.is_empty(),
        "no-match grep should be a silent status signal: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_all_match_requires_all_patterns_in_same_file() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("all-match.txt", "alpha\nonly-one\nbeta\n").expect("failed to write file");
    fs::write("partial.txt", "alpha only\n").expect("failed to write file");
    add_and_commit(
        "add all-match files",
        vec!["all-match.txt".to_string(), "partial.txt".to_string()],
    )
    .await;

    let output = run_libra_command(
        &[
            "--json=compact",
            "grep",
            "--all-match",
            "-e",
            "alpha",
            "-e",
            "beta",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "grep --all-match should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    let paths: Vec<&str> = matches
        .iter()
        .map(|entry| entry["path"].as_str().expect("expected match path"))
        .collect();
    assert!(paths.iter().all(|path| *path == "all-match.txt"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_all_match_is_based_on_positive_pattern_presence_even_with_invert() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("both.txt", "alpha\nkeep\nbeta\n").expect("failed to write file");
    fs::write("only-alpha.txt", "alpha\nkeep\n").expect("failed to write file");
    add_and_commit(
        "add invert all-match files",
        vec!["both.txt".to_string(), "only-alpha.txt".to_string()],
    )
    .await;

    let output = run_libra_command(
        &[
            "--json=compact",
            "grep",
            "-v",
            "--all-match",
            "-e",
            "alpha",
            "-e",
            "beta",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "grep -v --all-match should succeed");

    let json = parse_json_stdout(&output);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected grep matches array");
    let paths: Vec<&str> = matches
        .iter()
        .map(|entry| entry["path"].as_str().expect("expected match path"))
        .collect();
    assert!(paths.iter().all(|path| *path == "both.txt"));
}

/// `libra grep --help` surfaces the EXAMPLES banner so users see the
/// canonical invocations (regex vs literal, multi-pattern, --cached,
/// --tree REV, count, filename listing, --json) without reading the
/// design doc. Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
#[test]
fn test_grep_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for grep --help");
    let output = run_libra_command(&["grep", "--help"], repo.path());
    assert!(
        output.status.success(),
        "grep --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "grep --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra grep 'TODO'",
        "libra grep -F 'fn foo()'",
        "libra grep -i 'panic'",
        "libra grep -n 'TODO' src/",
        "libra grep -c 'unsafe' src/",
        "libra grep -l 'unwrap()' src/",
        "libra grep -e 'TODO' -e 'FIXME'",
        "libra grep --cached 'TODO'",
        "libra grep --tree HEAD~5 'TODO'",
        "libra grep --json 'TODO'",
    ] {
        assert!(
            stdout.contains(invocation),
            "grep --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_default_output_is_unchanged() {
    // Regression guard: with none of the new grouping flags, output is exactly
    // the historical `path:[lineno:]content` form, sorted by path.
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\nbeta\ngamma foo\n").expect("failed to write a.txt");
    fs::write("b.txt", "delta foo\n").expect("failed to write b.txt");
    add_and_commit("add files", vec!["a.txt".to_string(), "b.txt".to_string()]).await;

    let output = run_libra_command(&["grep", "-n", "foo"], repo.path());
    assert_cli_success(&output, "default grep should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt:1:alpha foo\na.txt:3:gamma foo\nb.txt:1:delta foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_heading_groups_matches_under_file_name() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\nbeta\ngamma foo\n").expect("failed to write a.txt");
    fs::write("b.txt", "delta foo\n").expect("failed to write b.txt");
    add_and_commit("add files", vec!["a.txt".to_string(), "b.txt".to_string()]).await;

    // --heading: file name on its own line; match lines drop the prefix.
    let heading = "a.txt\n1:alpha foo\n3:gamma foo\nb.txt\n1:delta foo\n";
    let output = run_libra_command(&["grep", "--heading", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep --heading should succeed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), heading);

    // Last-one-wins: `--no-heading --heading` keeps headings on.
    let output = run_libra_command(
        &["grep", "--no-heading", "--heading", "-n", "foo"],
        repo.path(),
    );
    assert_cli_success(&output, "grep --no-heading --heading should succeed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), heading);

    // ...and `--heading --no-heading` falls back to the default prefixed form.
    let output = run_libra_command(
        &["grep", "--heading", "--no-heading", "-n", "foo"],
        repo.path(),
    );
    assert_cli_success(&output, "grep --heading --no-heading should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt:1:alpha foo\na.txt:3:gamma foo\nb.txt:1:delta foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_break_inserts_blank_line_between_files() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\ngamma foo\n").expect("failed to write a.txt");
    fs::write("b.txt", "delta foo\n").expect("failed to write b.txt");
    add_and_commit("add files", vec!["a.txt".to_string(), "b.txt".to_string()]).await;

    // One blank line between file groups; per-line prefix preserved.
    let expected = "a.txt:1:alpha foo\na.txt:2:gamma foo\n\nb.txt:1:delta foo\n";
    let output = run_libra_command(&["grep", "--break", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep --break should succeed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    // Last-one-wins for the negated pair.
    let output = run_libra_command(&["grep", "--no-break", "--break", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep --no-break --break should succeed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    // A single matching file gets no leading or trailing blank line.
    let output = run_libra_command(&["grep", "--break", "-n", "foo", "a.txt"], repo.path());
    assert_cli_success(&output, "grep --break single file should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt:1:alpha foo\na.txt:2:gamma foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_heading_and_break_combine() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\nbeta\ngamma foo\n").expect("failed to write a.txt");
    fs::write("b.txt", "delta foo\n").expect("failed to write b.txt");
    add_and_commit("add files", vec!["a.txt".to_string(), "b.txt".to_string()]).await;

    // Each new file emits a blank line (--break) then a heading (--heading).
    let output = run_libra_command(&["grep", "--heading", "--break", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep --heading --break should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt\n1:alpha foo\n3:gamma foo\n\nb.txt\n1:delta foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_heading_with_context_keeps_group_separator() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("d.txt", "m foo\nx\ny\nm2 foo\n").expect("failed to write d.txt");
    add_and_commit("add d", vec!["d.txt".to_string()]).await;

    // Heading drops the prefix; context lines use '-'; non-adjacent groups keep '--'.
    let output = run_libra_command(&["grep", "--heading", "-A", "1", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep --heading -A1 should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "d.txt\n1:m foo\n2-x\n--\n4:m2 foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_null_separates_fields_with_nul_byte() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\ngamma foo\n").expect("failed to write a.txt");
    fs::write("b.txt", "delta foo\n").expect("failed to write b.txt");
    fs::write("c.txt", "no match here\n").expect("failed to write c.txt");
    add_and_commit(
        "add files",
        vec![
            "a.txt".to_string(),
            "b.txt".to_string(),
            "c.txt".to_string(),
        ],
    )
    .await;

    // -z -n: every field separator becomes NUL; lines stay newline-terminated.
    let output = run_libra_command(&["grep", "-z", "-n", "foo"], repo.path());
    assert_cli_success(&output, "grep -z should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt\u{0}1\u{0}alpha foo\na.txt\u{0}2\u{0}gamma foo\nb.txt\u{0}1\u{0}delta foo\n"
    );

    // -lz: NUL-terminated file names, no trailing newline.
    let output = run_libra_command(&["grep", "-lz", "foo"], repo.path());
    assert_cli_success(&output, "grep -lz should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt\u{0}b.txt\u{0}"
    );

    // -cz: `path\0count`, newline-terminated record (zero-count files omitted).
    let output = run_libra_command(&["grep", "-cz", "foo"], repo.path());
    assert_cli_success(&output, "grep -cz should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "a.txt\u{0}2\nb.txt\u{0}1\n"
    );

    // -Lz: files without a match, NUL-terminated.
    let output = run_libra_command(&["grep", "-Lz", "foo"], repo.path());
    assert_cli_success(&output, "grep -Lz should succeed");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "c.txt\u{0}");
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_null_with_context_uses_nul_and_literal_separator() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("d.txt", "m foo\nx\ny\nm2 foo\n").expect("failed to write d.txt");
    add_and_commit("add d", vec!["d.txt".to_string()]).await;

    // Context lines use NUL after the file name too; the group separator stays "--".
    let output = run_libra_command(&["grep", "-z", "-A", "1", "foo"], repo.path());
    assert_cli_success(&output, "grep -z -A1 should succeed");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "d.txt\u{0}m foo\nd.txt\u{0}x\n--\nd.txt\u{0}m2 foo\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_no_match_emits_no_output() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("a.txt", "alpha foo\n").expect("failed to write a.txt");
    add_and_commit("add a", vec!["a.txt".to_string()]).await;

    // No match: stdout is empty regardless of the grouping flags, and the
    // command reports failure (Git-style exit code).
    let output = run_libra_command(
        &["grep", "--heading", "--break", "-z", "-n", "zzz"],
        repo.path(),
    );
    assert!(
        output.stdout.is_empty(),
        "no-match output should be empty, stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !output.status.success(),
        "no-match grep should exit non-zero"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_grep_max_count_and_only_matching() {
    let repo = tempdir().expect("repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write("f.txt", "foo foo\nbar foo\nfoo end\nplain line\n").expect("write");
    add_and_commit("add f", vec!["f.txt".to_string()]).await;

    // -m 2: stop after 2 matching lines in the file.
    let capped = run_libra_command(&["--json=compact", "grep", "-m", "2", "foo"], repo.path());
    assert_cli_success(&capped, "grep -m 2");
    let cj = parse_json_stdout(&capped);
    let cm = cj["data"]["matches"].as_array().expect("matches array");
    assert_eq!(cm.len(), 2, "-m 2 caps at 2 matching lines: {cm:?}");

    // -o: emit each matched substring (line 1 has two "foo"s) -> 2+1+1 = 4.
    let only = run_libra_command(&["--json=compact", "grep", "-o", "foo"], repo.path());
    assert_cli_success(&only, "grep -o");
    let oj = parse_json_stdout(&only);
    let om = oj["data"]["matches"].as_array().expect("matches array");
    assert_eq!(
        om.len(),
        4,
        "-o emits one entry per match occurrence: {om:?}"
    );
    assert!(
        om.iter().all(|m| m["line"] == "foo"),
        "-o emits only the matched substring: {om:?}"
    );

    // -m 1 -o: cap at the first matching line, then expand its matches (2).
    let both = run_libra_command(
        &["--json=compact", "grep", "-m", "1", "-o", "foo"],
        repo.path(),
    );
    assert_cli_success(&both, "grep -m 1 -o");
    let bj = parse_json_stdout(&both);
    let bm = bj["data"]["matches"].as_array().expect("matches array");
    assert_eq!(
        bm.len(),
        2,
        "-m 1 keeps line 1 only, -o expands its 2 matches: {bm:?}"
    );

    // -o -b: each match reports its OWN within-line byte offset.
    // Matches in order: line1 "foo foo" -> 0, 4; line2 "bar foo" -> 4; line3 "foo end" -> 0.
    let ob = run_libra_command(&["--json=compact", "grep", "-o", "-b", "foo"], repo.path());
    assert_cli_success(&ob, "grep -o -b");
    let obj = parse_json_stdout(&ob);
    let obm = obj["data"]["matches"].as_array().expect("matches array");
    assert_eq!(obm[0]["byte_offset"], 0, "line1 match1 offset 0: {obm:?}");
    assert_eq!(obm[1]["byte_offset"], 4, "line1 match2 offset 4: {obm:?}");
    // line2 "bar foo": the match's within-line offset is 4. The earlier buggy
    // `byte_off + m.start()` would have reported 8 here (byte_off=4, m.start()=4).
    assert_eq!(
        obm[2]["byte_offset"], 4,
        "line2 match offset 4 (not 8): {obm:?}"
    );
}

/// `--max-depth` limits how many directory levels below each pathspec (or below
/// the search root when no pathspec is given) `grep` descends, matching Git: a
/// file directly inside the pathspec directory is depth 0.
#[tokio::test]
#[serial(cwd)]
async fn test_grep_max_depth_limits_directory_descent() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::create_dir_all("a/b/c").expect("failed to create nested dirs");
    fs::write("top.txt", "match\n").expect("write top");
    fs::write("a/m1.txt", "match\n").expect("write a/m1");
    fs::write("a/b/m2.txt", "match\n").expect("write a/b/m2");
    fs::write("a/b/c/m3.txt", "match\n").expect("write a/b/c/m3");
    add_and_commit(
        "add nested files",
        vec![
            "top.txt".to_string(),
            "a/m1.txt".to_string(),
            "a/b/m2.txt".to_string(),
            "a/b/c/m3.txt".to_string(),
        ],
    )
    .await;

    // Names with matches, sorted, for the given args.
    let names = |args: &[&str]| -> Vec<String> {
        let mut full = vec!["grep", "-l", "match"];
        full.extend_from_slice(args);
        let out = run_libra_command(&full, repo.path());
        assert_cli_success(&out, "grep -l --max-depth");
        let mut paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect();
        paths.sort();
        paths
    };

    // No pathspec: depth 0 is top-level files only; depth 1 adds files one
    // directory down; a high depth (or negative) reaches everything.
    assert_eq!(names(&["--max-depth", "0"]), vec!["top.txt"]);
    assert_eq!(names(&["--max-depth", "1"]), vec!["a/m1.txt", "top.txt"]);
    assert_eq!(
        names(&["--max-depth", "2"]),
        vec!["a/b/m2.txt", "a/m1.txt", "top.txt"]
    );
    assert_eq!(
        names(&["--max-depth", "-1"]),
        vec!["a/b/c/m3.txt", "a/b/m2.txt", "a/m1.txt", "top.txt"]
    );

    // With a pathspec, depth is measured relative to that directory: depth 0
    // keeps only the files directly inside it.
    assert_eq!(names(&["--max-depth", "0", "a"]), vec!["a/m1.txt"]);
    assert_eq!(names(&["--max-depth", "0", "a/b"]), vec!["a/b/m2.txt"]);
    assert_eq!(
        names(&["--max-depth", "1", "a"]),
        vec!["a/b/m2.txt", "a/m1.txt"]
    );

    // A pathspec naming a file exactly is always within depth 0 (no directory
    // descent), and multiple pathspecs union their in-depth matches.
    assert_eq!(
        names(&["--max-depth", "0", "a/b/c/m3.txt"]),
        vec!["a/b/c/m3.txt"]
    );
    assert_eq!(
        names(&["--max-depth", "0", "a", "a/b"]),
        vec!["a/b/m2.txt", "a/m1.txt"]
    );

    // A `.` / `./` pathspec is the search root (depth 0 = top-level files),
    // matching Git — the `CurDir` component must not be counted toward depth.
    assert_eq!(names(&["--max-depth", "0", "."]), vec!["top.txt"]);
    assert_eq!(names(&["--max-depth", "0", "./"]), vec!["top.txt"]);
}

/// Shared fixture for the GR-01/GR-02 matrices (ADR-GR-04): a repository with
/// tracked `trk`, `sub/strk`; untracked `file1`, `sub/file2`, `sub/deep/file3`;
/// ignored `sub/ign.log`; ignore rules `.*o*` and `*.log`; every file's content
/// contains the letter `o`.
///
/// Built through the subprocess binary (no `ChangeDirGuard`), so the matrix
/// rows can each be executed with their own subprocess `cwd` (GC-GR-01).
async fn gr488_fixture(repo: &Path) {
    test::setup_with_new_libra_in(repo).await;
    fs::write(repo.join(".libraignore"), ".*o*\n*.log\n").expect("write ignore");
    fs::write(repo.join("trk"), "tracked o\n").expect("write trk");
    fs::create_dir_all(repo.join("sub/deep")).expect("mkdir sub/deep");
    fs::write(repo.join("sub/strk"), "subtracked o\n").expect("write strk");
    fs::write(repo.join("file1"), "hello\n").expect("write file1");
    fs::write(repo.join("sub/file2"), "world\n").expect("write file2");
    fs::write(repo.join("sub/deep/file3"), "foo\n").expect("write file3");
    fs::write(repo.join("sub/ign.log"), "ignored log o\n").expect("write ign.log");

    let out = run_libra_command(&["add", "trk", "sub/strk"], repo);
    assert_cli_success(&out, "fixture add");
    let out = run_libra_command(&["commit", "-m", "init", "--no-gpg-sign"], repo);
    assert_cli_success(&out, "fixture commit");
}

/// M-EXC matrix rows E1-E5/E8/E9 (ADR-GR-04): `--[no-]exclude-standard` selects
/// whether the filesystem walk / untracked inclusion honors standard ignore
/// rules. Every row is executed as a subprocess with its own `cwd` (GC-GR-01)
/// and must not mutate the repository (GC-GR-02).
#[tokio::test]
async fn test_grep_exclude_standard_matrix() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;

    let status_before = run_libra_command(&["status", "--porcelain"], repo.path());
    let lines = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect()
    };

    // E1: root `--no-index --exclude-standard o` — the ignore files themselves
    // and `sub/ign.log` are excluded (5 lines).
    let out = run_libra_command(
        &["grep", "--no-index", "--exclude-standard", "o"],
        repo.path(),
    );
    assert_cli_success(&out, "E1 no-index --exclude-standard");
    assert_eq!(
        lines(&out),
        vec![
            "file1:hello",
            "sub/deep/file3:foo",
            "sub/file2:world",
            "sub/strk:subtracked o",
            "trk:tracked o",
        ]
    );

    // E2: from `sub`, the root-level `*.log` still excludes `sub/ign.log`
    // (the worktree root is the decision root, ADR-GR-01).
    let out = run_libra_command(
        &["grep", "--no-index", "--exclude-standard", "o"],
        &repo.path().join("sub"),
    );
    assert_cli_success(&out, "E2 sub no-index --exclude-standard");
    assert_eq!(
        lines(&out),
        vec!["deep/file3:foo", "file2:world", "strk:subtracked o"]
    );

    // E3: root `--untracked --no-exclude-standard o` — ignored files included.
    let out = run_libra_command(
        &["grep", "--untracked", "--no-exclude-standard", "o"],
        repo.path(),
    );
    assert_cli_success(&out, "E3 untracked --no-exclude-standard");
    assert_eq!(
        lines(&out),
        vec![
            ".libraignore:.*o*",
            ".libraignore:*.log",
            "file1:hello",
            "sub/deep/file3:foo",
            "sub/file2:world",
            "sub/ign.log:ignored log o",
            "sub/strk:subtracked o",
            "trk:tracked o",
        ]
    );

    // E4: root `--no-index --no-exclude-standard o` equals plain `--no-index`.
    let plain = run_libra_command(&["grep", "--no-index", "o"], repo.path());
    let out = run_libra_command(
        &["grep", "--no-index", "--no-exclude-standard", "o"],
        repo.path(),
    );
    assert_cli_success(&out, "E4 no-index --no-exclude-standard");
    assert_eq!(lines(&out), lines(&plain));

    // E5: root `--untracked o` is unchanged (ignore rules apply by default).
    let out = run_libra_command(&["grep", "--untracked", "o"], repo.path());
    assert_cli_success(&out, "E5 untracked default");
    assert_eq!(
        lines(&out),
        vec![
            "file1:hello",
            "sub/deep/file3:foo",
            "sub/file2:world",
            "sub/strk:subtracked o",
            "trk:tracked o",
        ]
    );

    // E8: the pair is last-one-wins, matching `git grep`.
    let excl_then_no = run_libra_command(
        &[
            "grep",
            "--no-index",
            "--exclude-standard",
            "--no-exclude-standard",
            "o",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "E8 exclude-standard then no-exclude-standard");
    assert_eq!(lines(&excl_then_no), lines(&plain));

    let no_then_excl = run_libra_command(
        &[
            "grep",
            "--no-index",
            "--no-exclude-standard",
            "--exclude-standard",
            "o",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "E8 no-exclude-standard then exclude-standard");
    assert_eq!(
        lines(&no_then_excl),
        lines(&run_libra_command(
            &["grep", "--no-index", "--exclude-standard", "o"],
            repo.path(),
        ))
    );

    // E9: JSON result set matches the human rows; structure unchanged.
    let out = run_libra_command(
        &[
            "--json=compact",
            "grep",
            "--no-index",
            "--exclude-standard",
            "o",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "E9 json");
    let json = parse_json_stdout(&out);
    let paths: Vec<String> = json["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|m| m["path"].as_str().expect("path").to_string())
        .collect();
    assert_eq!(
        paths,
        vec!["file1", "sub/deep/file3", "sub/file2", "sub/strk", "trk"]
    );

    // GC-GR-02: every invocation above is read-only.
    let status_after = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&status_before.stdout),
        String::from_utf8_lossy(&status_after.stdout),
        "grep must not mutate the repository"
    );
}

/// M-EXC E6 (ADR-GR-04): using `--[no-]exclude-standard` for tracked contents
/// (default / `--cached` / `--tree`) is a usage error with Git's message.
#[tokio::test]
async fn test_grep_exclude_standard_rejected_for_tracked_contents() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;

    for args in [
        vec!["grep", "--exclude-standard", "o"],
        vec!["grep", "--cached", "--no-exclude-standard", "o"],
        vec!["grep", "--tree", "HEAD", "--exclude-standard", "o"],
        vec!["grep", "--no-exclude-standard", "o"],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_eq!(
            out.status.code(),
            Some(2),
            "tracked contents must reject {args:?} with a usage error"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--[no-]exclude-standard cannot be used for tracked contents"),
            "unexpected stderr for {args:?}: {stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "no match output expected for {args:?}"
        );
    }
}

/// M-EXC E7 (ADR-GR-04): outside a repository, each traversal root is its own
/// decision root — only `.gitignore`/`.libraignore` under it (plus
/// `core.excludesFile`) are read, never anything above the traversal root.
/// Libra reads both ignore sources per directory (Git reads only `.gitignore`,
/// so the identical fixture shows `x` and `y` under git — a documented
/// intentional difference per ADR-GR-01 decision 5).
#[test]
fn test_grep_no_index_exclude_standard_outside_repo() {
    let parent = tempdir().expect("parent dir");
    // A parent-level rule that would exclude everything if it leaked.
    fs::write(parent.path().join(".libraignore"), "x*\n").expect("parent ignore");
    let dir = parent.path().join("scan");
    fs::create_dir_all(&dir).expect("mkdir scan");
    fs::write(dir.join(".gitignore"), "z*\n").expect("write .gitignore");
    fs::write(dir.join(".libraignore"), "y*\n").expect("write .libraignore");
    fs::write(dir.join("z"), "zoo\n").expect("write z");
    fs::write(dir.join("y"), "yoo\n").expect("write y");
    fs::write(dir.join("x"), "xoo\n").expect("write x");

    let out = run_libra_command(&["grep", "--no-index", "--exclude-standard", "o"], &dir);
    assert_cli_success(&out, "E7 outside --no-index --exclude-standard");
    let actual: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    // z excluded by `.gitignore: z*`, y by `.libraignore: y*`; the parent's
    // `x*` must NOT leak in (x survives), proving nothing above the traversal
    // root is read.
    assert_eq!(actual, vec!["x:xoo"]);
}

/// M-SCOPE S1-S4 + S9 (ADR-GR-04): repository-mode searches (default,
/// `--cached`, `--untracked`, `--tree`) scope to the current directory when no
/// positive pathspec is given, and display paths relative to it; from the root
/// everything is byte-for-byte unchanged.
#[tokio::test]
async fn test_grep_subdirectory_scope_matrix() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;

    let lines = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.to_string())
            .collect()
    };

    // S1: from `sub`, default and `--cached` only see files under `sub`.
    let out = run_libra_command(&["grep", "o"], &repo.path().join("sub"));
    assert_cli_success(&out, "S1 default from sub");
    assert_eq!(lines(&out), vec!["strk:subtracked o"]);

    let out = run_libra_command(&["grep", "--cached", "o"], &repo.path().join("sub"));
    assert_cli_success(&out, "S1 cached from sub");
    assert_eq!(lines(&out), vec!["strk:subtracked o"]);

    // S2: from `sub`, `--untracked` sees the three files under `sub`,
    // cwd-relative.
    let out = run_libra_command(&["grep", "--untracked", "o"], &repo.path().join("sub"));
    assert_cli_success(&out, "S2 untracked from sub");
    assert_eq!(
        lines(&out),
        vec!["deep/file3:foo", "file2:world", "strk:subtracked o"]
    );

    // S3: from `sub/deep`, `--untracked` sees only `file3`.
    let out = run_libra_command(&["grep", "--untracked", "o"], &repo.path().join("sub/deep"));
    assert_cli_success(&out, "S3 untracked from sub/deep");
    assert_eq!(lines(&out), vec!["file3:foo"]);

    // S3b: from `sub/deep`, a default search has nothing in scope: exit 1,
    // silent.
    let out = run_libra_command(&["grep", "o"], &repo.path().join("sub/deep"));
    assert_eq!(out.status.code(), Some(1), "no matches in scope");
    assert!(out.stdout.is_empty());

    // S4: `--tree HEAD` from `sub` only covers the current directory.
    let out = run_libra_command(&["grep", "--tree", "HEAD", "o"], &repo.path().join("sub"));
    assert_cli_success(&out, "S4 tree from sub");
    assert_eq!(lines(&out), vec!["strk:subtracked o"]);

    // S6: explicit pathspecs keep working and display `../` for files above
    // the current directory.
    let out = run_libra_command(&["grep", "o", "--", "../trk"], &repo.path().join("sub"));
    assert_cli_success(&out, "S6 ../trk");
    assert_eq!(lines(&out), vec!["../trk:tracked o"]);

    let out = run_libra_command(&["grep", "o", "--", ":(top)trk"], &repo.path().join("sub"));
    assert_cli_success(&out, "S6 :(top)trk");
    assert_eq!(lines(&out), vec!["../trk:tracked o"]);

    let out = run_libra_command(
        &["grep", "--untracked", "o", "--", "../file1"],
        &repo.path().join("sub"),
    );
    assert_cli_success(&out, "S6 ../file1");
    assert_eq!(lines(&out), vec!["../file1:hello"]);

    let out = run_libra_command(
        &["grep", "--untracked", "o", "--", ":/"],
        &repo.path().join("sub"),
    );
    assert_cli_success(&out, "S6 :/");
    assert_eq!(
        lines(&out),
        vec![
            "../file1:hello",
            "deep/file3:foo",
            "file2:world",
            "strk:subtracked o",
            "../trk:tracked o",
        ]
    );

    // S9: from the root, default output is unchanged (worktree-relative).
    let out = run_libra_command(&["grep", "-n", "o"], repo.path());
    assert_cli_success(&out, "S9 root regression");
    assert_eq!(
        lines(&out),
        vec!["sub/strk:1:subtracked o", "trk:1:tracked o"]
    );
}

/// M-SCOPE S7 (ADR-GR-04): every human output form (`-l`, `-c`, `--heading`,
/// `-z -l`) uses current-directory-relative paths from a subdirectory, with
/// unchanged formats.
#[tokio::test]
async fn test_grep_subdirectory_output_modes_relative_paths() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;
    let sub = repo.path().join("sub");

    let out = run_libra_command(&["grep", "-l", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S7 -l");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "deep/file3\nfile2\nstrk\n"
    );

    let out = run_libra_command(&["grep", "-c", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S7 -c");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "deep/file3:1\nfile2:1\nstrk:1\n"
    );

    let out = run_libra_command(&["grep", "--heading", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S7 --heading");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "deep/file3\nfoo\nfile2\nworld\nstrk\nsubtracked o\n"
    );

    let out = run_libra_command(&["grep", "-z", "-l", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S7 -z -l");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "deep/file3\u{0}file2\u{0}strk\u{0}"
    );

    // -L from a subdirectory: files without a match, cwd-relative.
    let out = run_libra_command(&["grep", "-L", "--untracked", "nomatch"], &sub);
    assert_cli_success(&out, "S7 -L");
    let paths: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(paths, vec!["deep/file3", "file2", "strk"]);
}

/// M-SCOPE S5 (ADR-GR-04): `--full-name` restores worktree-root-relative paths.
#[tokio::test]
async fn test_grep_full_name() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;
    let sub = repo.path().join("sub");

    let out = run_libra_command(&["grep", "--full-name", "o"], &sub);
    assert_cli_success(&out, "S5 --full-name");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "sub/strk:subtracked o\n"
    );

    let out = run_libra_command(&["grep", "--full-name", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S5 --full-name --untracked");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "sub/deep/file3:foo\nsub/file2:world\nsub/strk:subtracked o\n"
    );

    // `--full-name` also works for -l/-c forms.
    let out = run_libra_command(&["grep", "-l", "--full-name", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S5 -l --full-name");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "sub/deep/file3\nsub/file2\nsub/strk\n"
    );
}

/// M-SCOPE S8 (ADR-GR-04): `--max-depth` with no pathspec measures depth from
/// the current directory once the scope is applied.
#[tokio::test]
async fn test_grep_max_depth_from_subdirectory() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;
    let sub = repo.path().join("sub");

    // Depth 0 from `sub` keeps only files directly inside `sub` (file2, strk);
    // `deep/file3` is one level down.
    let out = run_libra_command(&["grep", "--max-depth", "0", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S8 --max-depth 0 from sub");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file2:world\nstrk:subtracked o\n"
    );

    // Depth 1 adds the file one directory down.
    let out = run_libra_command(&["grep", "--max-depth", "1", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S8 --max-depth 1 from sub");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "deep/file3:foo\nfile2:world\nstrk:subtracked o\n"
    );
}

/// M-SCOPE S10 (ADR-GR-03): JSON `path` stays worktree-root-relative even from
/// a subdirectory, while the result set is scoped to the current directory.
#[tokio::test]
async fn test_grep_json_paths_stay_worktree_relative() {
    let repo = tempdir().expect("repo dir");
    gr488_fixture(repo.path()).await;
    let sub = repo.path().join("sub");

    let out = run_libra_command(&["--json=compact", "grep", "--untracked", "o"], &sub);
    assert_cli_success(&out, "S10 json from sub");
    let json = parse_json_stdout(&out);
    let matches = json["data"]["matches"].as_array().expect("matches array");
    assert_eq!(matches.len(), 3);
    let paths: Vec<String> = matches
        .iter()
        .map(|m| m["path"].as_str().expect("path").to_string())
        .collect();
    assert_eq!(paths, vec!["sub/deep/file3", "sub/file2", "sub/strk"]);
}

/// M-SCOPE S11 (ADR-GR-04): port of libra-testcases TC-1596
/// (`t/t7810-grep.sh:1288-1328` equivalent) — a fresh repository whose ignore
/// file is `.*o*`, proving the issue's two reported flows:
///   1. root `grep --no-index --exclude-standard o` prints `file1:hello` and
///      `sub/file2:world` (exit 0);
///   2. from `sub`, `grep --untracked o` prints only `file2:world` (exit 0).
#[tokio::test]
async fn test_grep_t7810_inside_repo_with_no_index_tc1596() {
    let repo = tempdir().expect("repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    fs::write(repo.path().join(".libraignore"), ".*o*\n").expect("write ignore");
    fs::write(repo.path().join("file1"), "hello\n").expect("write file1");
    fs::create_dir_all(repo.path().join("sub")).expect("mkdir sub");
    fs::write(repo.path().join("sub/file2"), "world\n").expect("write sub/file2");

    // Step 1: root `--no-index --exclude-standard o` excludes the ignore file
    // itself (matching git) and reports both files.
    let out = run_libra_command(
        &["grep", "--no-index", "--exclude-standard", "o"],
        repo.path(),
    );
    assert_cli_success(&out, "TC-1596 step 1");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file1:hello\nsub/file2:world\n"
    );

    // Step 2: from `sub`, `--untracked o` is scoped to the current directory
    // and reports only `file2`.
    let out = run_libra_command(&["grep", "--untracked", "o"], &repo.path().join("sub"));
    assert_cli_success(&out, "TC-1596 step 2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "file2:world\n");
}

/// LG-14 (M-GTYPE P1–P6): fixed-string long name, Perl engine, backtrack limit,
/// and dialect regressions.
#[tokio::test]
#[serial(cwd)]
async fn test_grep_pattern_types_matrix() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write(
        "code.c",
        "int main(void)\n{\n  return foo.bar;\n}\nfoobar\naa\nword foo\n",
    )
    .expect("write code.c");
    fs::write("long.txt", format!("{}!\n", "ab".repeat(30))).expect("write long.txt");
    add_and_commit(
        "add code",
        vec!["code.c".to_string(), "long.txt".to_string()],
    )
    .await;

    let run = |args: &[&str]| run_libra_command(args, repo.path());
    let stdout = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).to_string();

    // P1: `--fixed-strings` and `-F` are literal.
    for flag in ["--fixed-strings", "-F"] {
        let out = run(&["grep", flag, "foo.bar"]);
        assert_cli_success(&out, flag);
        assert_eq!(stdout(&out).trim(), "code.c:  return foo.bar;");
    }

    // P2: the singular alias still works but is hidden from help.
    let alias = run(&["grep", "--fixed-string", "foo.bar"]);
    assert_cli_success(&alias, "--fixed-string alias");
    assert_eq!(stdout(&alias).trim(), "code.c:  return foo.bar;");
    let help = run(&["grep", "--help"]);
    let help_text = stdout(&help);
    assert!(help_text.contains("--fixed-strings"), "{help_text}");
    assert_eq!(
        help_text.matches("--fixed-string").count(),
        help_text.matches("--fixed-strings").count(),
        "the singular alias must stay hidden"
    );

    // P3: lookahead.
    let lookahead = run(&["grep", "-P", "foo(?=bar)"]);
    assert_cli_success(&lookahead, "grep -P lookahead");
    assert_eq!(stdout(&lookahead).trim(), "code.c:foobar");

    // P4: backreference works; unsupported `\K` is a usage error.
    let backref = run(&["grep", "-P", r"(a)\1"]);
    assert_cli_success(&backref, "grep -P backref");
    assert_eq!(stdout(&backref).trim(), "code.c:aa");
    let keepout = run(&["grep", "-P", r"\Kfoo"]);
    assert_eq!(keepout.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&keepout.stderr).contains("not supported"),
        "{}",
        String::from_utf8_lossy(&keepout.stderr)
    );

    // P5: a backtracking-heavy pattern fails within the limit instead of hanging.
    let catastrophic = run(&["grep", "-P", r"(?i)(a|b|ab)*(?>c)"]);
    assert_eq!(catastrophic.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&catastrophic.stderr).contains("backtracking"),
        "{}",
        String::from_utf8_lossy(&catastrophic.stderr)
    );

    // P6: existing dialect/context/no-index/heading regressions.
    assert_eq!(
        stdout(&run(&["grep", "-E", "foo.bar"])).trim(),
        "code.c:  return foo.bar;"
    );
    assert_eq!(
        stdout(&run(&["grep", "-G", "foo.bar"])).trim(),
        "code.c:  return foo.bar;"
    );
    let word = run(&["grep", "-w", "foo"]);
    assert_cli_success(&word, "grep -w");
    let word_text = stdout(&word);
    // `foo` is a word in both `foo.bar` and `word foo`.
    assert!(
        word_text.contains("code.c:  return foo.bar;"),
        "{word_text}"
    );
    assert!(word_text.contains("code.c:word foo"), "{word_text}");
    let untracked = run(&["grep", "--untracked", "foo"]);
    assert!(
        untracked.status.success() || untracked.status.code() == Some(1),
        "--untracked must run"
    );
    let no_index = run(&["grep", "--no-index", "main"]);
    assert_cli_success(&no_index, "grep --no-index");
    assert!(stdout(&no_index).contains("code.c:int main(void)"));
    let heading = run(&["grep", "--heading", "--break", "return"]);
    assert_cli_success(&heading, "grep --heading --break");
    assert!(!stdout(&heading).trim().is_empty(), "heading output");
}

/// LG-15 (M-GBOOL O1–O6): boolean expressions with `--and`/`--or`/`--not` and
/// parentheses (t7810:715/:736 ports).
#[tokio::test]
#[serial(cwd)]
async fn test_grep_boolean_expressions_matrix() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write(
        "code.c",
        "int main(void)\n{\n  return foo.bar;\n}\nword foo\n",
    )
    .expect("write code.c");
    add_and_commit("add code", vec!["code.c".to_string()]).await;

    let run = |args: &[&str]| run_libra_command(args, repo.path());
    let lines = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // O1: `--and` requires both patterns on the same line.
    let o1 = run(&["grep", "-e", "foo", "--and", "-e", "word"]);
    assert_cli_success(&o1, "grep --and");
    assert_eq!(lines(&o1), vec!["code.c:word foo"]);

    // O2: `--or` unions the matches.
    let o2 = run(&["grep", "-e", "return", "--or", "-e", "word"]);
    assert_cli_success(&o2, "grep --or");
    assert_eq!(
        lines(&o2),
        vec!["code.c:  return foo.bar;", "code.c:word foo"]
    );

    // O3: `--not` negates a pattern.
    let o3 = run(&["grep", "--not", "-e", "foo", "--", "code.c"]);
    assert_cli_success(&o3, "grep --not");
    assert_eq!(
        lines(&o3),
        vec!["code.c:int main(void)", "code.c:{", "code.c:}"]
    );

    // O4: parentheses bind before `--and` (t7810:715 port).
    let o4 = run(&[
        "grep", "(", "-e", "return", "--or", "-e", "word", ")", "--and", "-e", "foo",
    ]);
    assert_cli_success(&o4, "grep parenthesized expression");
    assert_eq!(
        lines(&o4),
        vec!["code.c:  return foo.bar;", "code.c:word foo"]
    );

    // t7810:736 port: nested NOT around a grouped OR.
    let nested = run(&[
        "grep", "--not", "(", "-e", "return", "--or", "-e", "word", ")",
    ]);
    assert_cli_success(&nested, "grep nested --not");
    assert_eq!(
        lines(&nested),
        vec!["code.c:int main(void)", "code.c:{", "code.c:}"]
    );

    // O6: an operator without operands is a usage error with no output.
    let o6 = run(&["grep", "-e", "foo", "--and"]);
    assert!(!o6.status.success(), "--and without operand must fail");
    assert!(o6.stdout.is_empty(), "no output on syntax error");
}

/// LG-16 (M-GCTX X1–X4): function header (`-p`), function context (`-W`) and
/// numeric context (`-<n>`).
#[tokio::test]
#[serial(cwd)]
async fn test_grep_function_and_numeric_context_matrix() {
    let repo = tempdir().expect("failed to create repo dir");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());
    fs::write(
        "code.c",
        "int main(void)\n{\n  return foo.bar;\n}\nword foo\n",
    )
    .expect("write code.c");
    add_and_commit("add code", vec!["code.c".to_string()]).await;

    let run = |args: &[&str]| run_libra_command(args, repo.path());
    let lines = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // X1: `-p` prints the nearest header as `<path>=<header>`.
    let p = run(&["grep", "-p", "return", "code.c"]);
    assert_cli_success(&p, "grep -p");
    assert_eq!(
        lines(&p),
        vec!["code.c=int main(void)", "code.c:  return foo.bar;"]
    );

    // X2: `-W` prints the whole function (`=` header, `-` body, `:` match).
    let w = run(&["grep", "-W", "return", "code.c"]);
    assert_cli_success(&w, "grep -W");
    assert_eq!(
        lines(&w),
        vec![
            "code.c=int main(void)",
            "code.c-{",
            "code.c:  return foo.bar;",
            "code.c-}",
        ]
    );

    // X3: `-1` is `-C 1` (t7810:848 port shape).
    let numeric = run(&["grep", "-1", "return", "code.c"]);
    assert_cli_success(&numeric, "grep -1");
    assert_eq!(
        lines(&numeric),
        vec!["code.c-{", "code.c:  return foo.bar;", "code.c-}"]
    );
    let explicit = run(&["grep", "-C", "1", "return", "code.c"]);
    assert_eq!(lines(&explicit), lines(&numeric));

    // `-p` with a configured userdiff regex would use that rule; the default
    // rule is covered above.
}

// ============================================================================
// Issue #535 GP-01: Positional syntax, argv pre-scan, revision search,
// and `--no-index` pathspec semantics (171 gates).
// ============================================================================

const GP01_H1: &str = "Use '--' to separate paths from revisions, like this: 'libra grep [<revision>...] -- [<file>...]'";
const GP01_H2: &str = "Use 'libra grep -- <path>...' to specify paths that do not exist locally.";

const GP01_FILE_MMAP_LINES: &str = "file:foo mmap bar\nfile:foo_mmap bar\nfile:foo_mmap bar mmap\nfile:foo mmap bar_mmap\nfile:foo_mmap bar mmap baz\n";
const GP01_HEAD_FILE_MMAP_LINES: &str = "HEAD:file:foo mmap bar\nHEAD:file:foo_mmap bar\nHEAD:file:foo_mmap bar mmap\nHEAD:file:foo mmap bar_mmap\nHEAD:file:foo_mmap bar mmap baz\n";
const GP01_HEAD_FILE_WORD_MMAP_LINES: &str = "HEAD:file:foo mmap bar\nHEAD:file:foo_mmap bar mmap\nHEAD:file:foo mmap bar_mmap\nHEAD:file:foo_mmap bar mmap baz\n";
const GP01_HEAD_FILE_WORD_MMAP_LINE_NUMBERS: &str = "HEAD:file:1:foo mmap bar\nHEAD:file:3:foo_mmap bar mmap\nHEAD:file:4:foo mmap bar_mmap\nHEAD:file:5:foo_mmap bar mmap baz\n";

fn grep_fx(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("t/a")).expect("create fixture dirs");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init FX");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], &repo),
        "config name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], &repo),
        "config email",
    );

    fs::write(
        repo.join("file"),
        "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
    )
    .expect("write file");
    fs::write(
        repo.join("hello_world"),
        "Hello world\nHeLLo world\nHello_world\nHeLLo_world\n",
    )
    .expect("write hello_world");
    fs::write(repo.join("and.txt"), "foo bar baz\nfoo only\nbar only\n").expect("write and.txt");
    fs::write(repo.join("refs.txt"), "see and.txt\n").expect("write refs.txt");
    fs::write(
        repo.join("hello.c"),
        "#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n",
    )
    .expect("write hello.c");
    fs::write(
        repo.join("hello.ps1"),
        "# No-op.\nfunction dummy() {}\n\n# Say hello.\nfunction hello() {\n  echo \"Hello world.\"\n  echo \"Hello again.\"\n} # hello\n\n# Still a no-op.\nfunction dummy() {}\n",
    )
    .expect("write hello.ps1");
    fs::write(repo.join("bin"), b"binary\0file\0m[*]c\0*\0\n").expect("write bin");
    fs::write(repo.join("text.txt"), "text\n").expect("write text.txt");
    fs::write(repo.join("dd"), "--\n").expect("write dd");
    fs::write(repo.join("v"), "vvv\n").expect("write v");
    fs::write(repo.join("t/v"), "vvv\n").expect("write t/v");
    fs::write(repo.join("t/a/v"), "vvv\n").expect("write t/a/v");
    fs::write(repo.join("t/t"), "test\n").expect("write t/t");

    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add FX");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit FX",
    );
    repo
}

fn gp_run_with_prefix(
    repo: &Path,
    prefix: &[&str],
    argv: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Output {
    let mut full: Vec<&str> = Vec::with_capacity(prefix.len() + argv.len());
    full.extend_from_slice(prefix);
    full.extend_from_slice(argv);
    if envs.is_empty() {
        run_libra_command(&full, repo)
    } else {
        run_libra_command_with_env(&full, repo, envs)
    }
}

macro_rules! grep_refusal_gates {
    (
        U $msg_fn:ident, $code_fn:ident, $exit_fn:ident, $stdout_fn:ident,
        $json_fn:ident, $machine_lines_fn:ident, $machine_json_fn:ident;
        code = $code:expr,
        category = $cat:expr,
        msg = $msg:expr,
        argv = $argv:expr,
        env = $env:expr,
        setup = $setup:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, format!("Error-Code: {}", $code), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert_eq!(out.status.code(), Some(2));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert!(out.stdout.is_empty(), "expected empty stdout");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--json"], $argv, $env);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 2,
                "severity": "fatal",
                "message": $msg
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let line = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON stderr line");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 2,
                "severity": "fatal",
                "message": $msg
            });
            assert_eq!(actual, expected);
        }
    };
    (
        U128 $msg_fn:ident, $code_fn:ident, $exit_fn:ident, $stdout_fn:ident,
        $json_fn:ident, $machine_lines_fn:ident, $machine_json_fn:ident;
        code = $code:expr,
        category = $cat:expr,
        msg = $msg:expr,
        argv = $argv:expr,
        env = $env:expr,
        setup = $setup:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, format!("Error-Code: {}", $code), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert_eq!(out.status.code(), Some(128));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert!(out.stdout.is_empty(), "expected empty stdout");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--json"], $argv, $env);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let line = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON stderr line");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg
            });
            assert_eq!(actual, expected);
        }
    };
    (
        UH $msg_fn:ident, $code_fn:ident, $exit_fn:ident, $stdout_fn:ident,
        $json_fn:ident, $machine_lines_fn:ident, $machine_json_fn:ident, $hint_fn:ident;
        code = $code:expr,
        category = $cat:expr,
        msg = $msg:expr,
        hint = $hint:expr,
        argv = $argv:expr,
        env = $env:expr,
        setup = $setup:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, format!("Error-Code: {}", $code), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert_eq!(out.status.code(), Some(2));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert!(out.stdout.is_empty(), "expected empty stdout");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--json"], $argv, $env);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 2,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let line = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON stderr line");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 2,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_line = format!("Hint: {}", $hint);
            assert_eq!(
                stderr.lines().filter(|l| *l == expected_line).count(),
                1,
                "expected exact hint line in stderr:\n{stderr}"
            );
        }
    };
    (
        UH128 $msg_fn:ident, $code_fn:ident, $exit_fn:ident, $stdout_fn:ident,
        $json_fn:ident, $machine_lines_fn:ident, $machine_json_fn:ident, $hint_fn:ident;
        code = $code:expr,
        category = $cat:expr,
        msg = $msg:expr,
        hint = $hint:expr,
        argv = $argv:expr,
        env = $env:expr,
        setup = $setup:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, format!("Error-Code: {}", $code), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert_eq!(out.status.code(), Some(128));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert!(out.stdout.is_empty(), "expected empty stdout");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--json"], $argv, $env);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let line = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON stderr line");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $cat,
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_line = format!("Hint: {}", $hint);
            assert_eq!(
                stderr.lines().filter(|l| *l == expected_line).count(),
                1,
                "expected exact hint line in stderr:\n{stderr}"
            );
        }
    };
    (
        X $msg_fn:ident, $code_fn:ident, $exit_fn:ident, $stdout_fn:ident,
        $json_fn:ident, $machine_lines_fn:ident, $machine_json_fn:ident, $hint_fn:ident;
        msg = $msg:expr,
        hint = $hint:expr,
        argv = $argv:expr,
        env = $env:expr,
        setup = $setup:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("error: {}", $msg), "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-UNSUPPORTED-001", "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert_eq!(out.status.code(), Some(2));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            assert!(out.stdout.is_empty(), "expected empty stdout");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--json"], $argv, $env);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 2,
                "severity": "error",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &["--machine"], $argv, $env);
            let line = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON stderr line");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 2,
                "severity": "error",
                "message": $msg,
                "hints": [$hint]
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let root = tempdir().expect("tempdir");
            let repo = grep_fx(root.path());
            let setup_fn: fn(&Path) = $setup;
            setup_fn(&repo);
            let out = gp_run_with_prefix(&repo, &[], $argv, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_line = format!("Hint: {}", $hint);
            assert_eq!(
                stderr.lines().filter(|l| *l == expected_line).count(),
                1,
                "expected exact hint line in stderr:\n{stderr}"
            );
        }
    };
}

fn gp_noop_setup(_repo: &Path) {}

fn gp_write_untracked_main(repo: &Path) {
    fs::write(repo.join("main"), "content\n").expect("write untracked main");
}

fn gp_write_untracked_head(repo: &Path) {
    fs::write(repo.join("HEAD"), "mmap\n").expect("write untracked HEAD");
}

grep_refusal_gates!(
    UH gp01_unknown_arg__msg, gp01_unknown_arg__code, gp01_unknown_arg__exit,
       gp01_unknown_arg__stdout, gp01_unknown_arg__json, gp01_unknown_arg__machine_lines,
       gp01_unknown_arg__machine_json, gp01_unknown_arg__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "ambiguous argument 'nonexist': unknown revision or path not in the working tree.",
    hint = GP01_H1,
    argv = &["grep", "-e", "mmap", "nonexist"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH128 gp01_untracked_missing__msg, gp01_untracked_missing__code, gp01_untracked_missing__exit,
          gp01_untracked_missing__stdout, gp01_untracked_missing__json, gp01_untracked_missing__machine_lines,
          gp01_untracked_missing__machine_json, gp01_untracked_missing__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "nonexist: no such path in the working tree.",
    hint = GP01_H2,
    argv = &["grep", "--untracked", "-e", "mmap", "nonexist"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH128 gp01_no_index_missing__msg, gp01_no_index_missing__code, gp01_no_index_missing__exit,
          gp01_no_index_missing__stdout, gp01_no_index_missing__json, gp01_no_index_missing__machine_lines,
          gp01_no_index_missing__machine_json, gp01_no_index_missing__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "nonexist: no such path in the working tree.",
    hint = GP01_H2,
    argv = &["grep", "--no-index", "-e", "mmap", "nonexist"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH gp01_ambiguous_rev_file__msg, gp01_ambiguous_rev_file__code, gp01_ambiguous_rev_file__exit,
       gp01_ambiguous_rev_file__stdout, gp01_ambiguous_rev_file__json, gp01_ambiguous_rev_file__machine_lines,
       gp01_ambiguous_rev_file__machine_json, gp01_ambiguous_rev_file__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "ambiguous argument 'main': both revision and filename",
    hint = GP01_H1,
    argv = &["grep", "o", "main"],
    env = &[],
    setup = gp_write_untracked_main
);

grep_refusal_gates!(
    U gp01_unresolved_rev__msg, gp01_unresolved_rev__code, gp01_unresolved_rev__exit,
      gp01_unresolved_rev__stdout, gp01_unresolved_rev__json, gp01_unresolved_rev__machine_lines,
      gp01_unresolved_rev__machine_json;
    code = "LBR-CLI-003", category = "cli",
    msg = "unable to resolve revision: nosuchrev",
    argv = &["grep", "-e", "mmap", "nosuchrev", "--"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp01_no_index_revs__msg, gp01_no_index_revs__code, gp01_no_index_revs__exit,
         gp01_no_index_revs__stdout, gp01_no_index_revs__json, gp01_no_index_revs__machine_lines,
         gp01_no_index_revs__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--no-index or --untracked cannot be used with revs",
    argv = &["grep", "--no-index", "-e", "mmap", "HEAD", "--"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp01_untracked_revs__msg, gp01_untracked_revs__code, gp01_untracked_revs__exit,
         gp01_untracked_revs__stdout, gp01_untracked_revs__json, gp01_untracked_revs__machine_lines,
         gp01_untracked_revs__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--no-index or --untracked cannot be used with revs",
    argv = &["grep", "--untracked", "-e", "mmap", "HEAD", "--"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp01_cached_revs__msg, gp01_cached_revs__code, gp01_cached_revs__exit,
      gp01_cached_revs__stdout, gp01_cached_revs__json, gp01_cached_revs__machine_lines,
      gp01_cached_revs__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "both --cached and trees are given",
    argv = &["grep", "--cached", "-e", "mmap", "HEAD"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp01_tree_with_revs__msg, gp01_tree_with_revs__code, gp01_tree_with_revs__exit,
      gp01_tree_with_revs__stdout, gp01_tree_with_revs__json, gp01_tree_with_revs__machine_lines,
      gp01_tree_with_revs__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--tree cannot be used with revision arguments",
    argv = &["grep", "--tree", "HEAD", "-e", "mmap", "HEAD"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp01_option_after_positional__msg, gp01_option_after_positional__code, gp01_option_after_positional__exit,
      gp01_option_after_positional__stdout, gp01_option_after_positional__json, gp01_option_after_positional__machine_lines,
      gp01_option_after_positional__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "option '-e' must come before non-option arguments",
    argv = &["grep", "mmap", "-e", "foo", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH gp01_escaped_glob_missing__msg, gp01_escaped_glob_missing__code, gp01_escaped_glob_missing__exit,
       gp01_escaped_glob_missing__stdout, gp01_escaped_glob_missing__json, gp01_escaped_glob_missing__machine_lines,
       gp01_escaped_glob_missing__machine_json, gp01_escaped_glob_missing__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "ambiguous argument 'fi\\*': unknown revision or path not in the working tree.",
    hint = GP01_H1,
    argv = &["grep", "-e", "mmap", "fi\\*"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH gp01_top_magic_missing__msg, gp01_top_magic_missing__code, gp01_top_magic_missing__exit,
       gp01_top_magic_missing__stdout, gp01_top_magic_missing__json, gp01_top_magic_missing__machine_lines,
       gp01_top_magic_missing__machine_json, gp01_top_magic_missing__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "ambiguous argument ':/nonexist': unknown revision or path not in the working tree.",
    hint = GP01_H1,
    argv = &["grep", "-e", "mmap", ":/nonexist"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    UH gp01_second_path_missing__msg, gp01_second_path_missing__code, gp01_second_path_missing__exit,
       gp01_second_path_missing__stdout, gp01_second_path_missing__json, gp01_second_path_missing__machine_lines,
       gp01_second_path_missing__machine_json, gp01_second_path_missing__hint;
    code = "LBR-CLI-002", category = "cli",
    msg = "nonexist: no such path in the working tree.",
    hint = GP01_H2,
    argv = &["grep", "-e", "mmap", "file", "nonexist"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp01_rev_read_failure_dashdash__msg, gp01_rev_read_failure_dashdash__code, gp01_rev_read_failure_dashdash__exit,
      gp01_rev_read_failure_dashdash__stdout, gp01_rev_read_failure_dashdash__json, gp01_rev_read_failure_dashdash__machine_lines,
      gp01_rev_read_failure_dashdash__machine_json;
    code = "LBR-REPO-002", category = "repo",
    msg = "failed to resolve revision 'HEAD': injected read failure (LIBRA_TEST_GREP_FAIL_REV_RESOLVE)",
    argv = &["grep", "-e", "mmap", "HEAD", "--", "file"],
    env = &[("LIBRA_TEST", "1"), ("LIBRA_TEST_GREP_FAIL_REV_RESOLVE", "HEAD")],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp01_rev_read_failure_no_fallback__msg, gp01_rev_read_failure_no_fallback__code, gp01_rev_read_failure_no_fallback__exit,
      gp01_rev_read_failure_no_fallback__stdout, gp01_rev_read_failure_no_fallback__json, gp01_rev_read_failure_no_fallback__machine_lines,
      gp01_rev_read_failure_no_fallback__machine_json;
    code = "LBR-REPO-002", category = "repo",
    msg = "failed to resolve revision 'HEAD': injected read failure (LIBRA_TEST_GREP_FAIL_REV_RESOLVE)",
    argv = &["grep", "-e", "mmap", "HEAD"],
    env = &[("LIBRA_TEST", "1"), ("LIBRA_TEST_GREP_FAIL_REV_RESOLVE", "HEAD")],
    setup = gp_write_untracked_head
);

#[test]
fn gp01_e_then_path() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", "file"], &repo);
    assert_cli_success(&out, "gp01_e_then_path");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_dashdash_file() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_dashdash_file");
    assert_eq!(out.stdout, b"v:1:vvv\n");
}

#[test]
fn gp01_dashdash_dir() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "t"], &repo);
    assert_cli_success(&out, "gp01_dashdash_dir");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\n");
}

#[test]
fn gp01_dashdash_missing_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "nonexistent"], &repo);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp01_dashdash_missing_stdout() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "nonexistent"], &repo);
    assert!(out.stdout.is_empty());
}

#[test]
fn gp01_multiple_paths() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-e", "Hello", "--", "hello.c", "hello_world"],
        &repo,
    );
    assert_cli_success(&out, "gp01_multiple_paths");
    assert_eq!(
        out.stdout,
        b"hello.c:\tprintf(\"Hello world.\\n\");\nhello_world:Hello world\nhello_world:Hello_world\n"
    );
}

#[test]
fn gp01_path_never_pattern() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "only", "and.txt"], &repo);
    assert_cli_success(&out, "gp01_path_never_pattern");
    assert_eq!(out.stdout, b"and.txt:foo only\nand.txt:bar only\n");
}

#[test]
fn gp01_dashdash_pattern_value() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "--", "--", "dd"], &repo);
    assert_cli_success(&out, "gp01_dashdash_pattern_value");
    assert_eq!(out.stdout, b"dd:--\n");
}

#[test]
fn gp01_positional_pattern_kept() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "mmap", "file"], &repo);
    assert_cli_success(&out, "gp01_positional_pattern_kept");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_glob_path_accepted() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", "fi*"], &repo);
    assert_cli_success(&out, "gp01_glob_path_accepted");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_json_patterns() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--json", "grep", "-e", "mmap", "file"], &repo);
    assert_cli_success(&out, "gp01_json_patterns");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["patterns"], serde_json::json!(["mmap"]));
}

#[test]
fn gp01_help_usage() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--help"], &repo);
    assert_cli_success(&out, "gp01_help_usage");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .any(|l| l == "Usage: libra grep [OPTIONS] [-e] <PATTERN> [<rev>...] [[--] <path>...]"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn gp01_rev_prefix() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", "HEAD"], &repo);
    assert_cli_success(&out, "gp01_rev_prefix");
    assert_eq!(out.stdout, GP01_HEAD_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_rev_line_number() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "mmap", "HEAD", "--", "file"], &repo);
    assert_cli_success(&out, "gp01_rev_line_number");
    assert_eq!(
        out.stdout,
        b"HEAD:file:1:foo mmap bar\nHEAD:file:2:foo_mmap bar\nHEAD:file:3:foo_mmap bar mmap\nHEAD:file:4:foo mmap bar_mmap\nHEAD:file:5:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp01_rev_linenumber_config_word_regexp() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = gp_run_with_prefix(
        &repo,
        &["-c", "grep.linenumber=true"],
        &["grep", "-w", "-e", "mmap", "HEAD"],
        &[],
    );
    assert_cli_success(&out, "gp01_rev_linenumber_config_word_regexp");
    assert_eq!(out.stdout, GP01_HEAD_FILE_WORD_MMAP_LINE_NUMBERS.as_bytes());
}

#[test]
fn gp01_rev_linenumber_config_tree() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = gp_run_with_prefix(
        &repo,
        &["-c", "grep.linenumber=true"],
        &["grep", "--tree", "HEAD", "-w", "-e", "mmap"],
        &[],
    );
    assert_cli_success(&out, "gp01_rev_linenumber_config_tree");
    assert_eq!(
        out.stdout,
        b"file:1:foo mmap bar\nfile:3:foo_mmap bar mmap\nfile:4:foo mmap bar_mmap\nfile:5:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp01_rev_linenumber_default_and_false() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());

    let absent = run_libra_command(&["grep", "-w", "-e", "mmap", "HEAD"], &repo);
    assert_cli_success(&absent, "gp01_rev_linenumber absent");
    assert_eq!(absent.stdout, GP01_HEAD_FILE_WORD_MMAP_LINES.as_bytes());

    let false_config = gp_run_with_prefix(
        &repo,
        &["-c", "grep.linenumber=false"],
        &["grep", "-w", "-e", "mmap", "HEAD"],
        &[],
    );
    assert_cli_success(&false_config, "gp01_rev_linenumber false");
    assert_eq!(
        false_config.stdout,
        GP01_HEAD_FILE_WORD_MMAP_LINES.as_bytes()
    );
}

#[test]
fn gp01_rev_linenumber_cli_precedence() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let cases: [(&str, &[&str], &[&str], &str); 4] = [
        (
            "--line-number overrides false",
            &["-c", "grep.linenumber=false"],
            &["grep", "--line-number", "-w", "-e", "mmap", "HEAD"],
            GP01_HEAD_FILE_WORD_MMAP_LINE_NUMBERS,
        ),
        (
            "--no-line-number overrides true",
            &["-c", "grep.linenumber=true"],
            &["grep", "--no-line-number", "-w", "-e", "mmap", "HEAD"],
            GP01_HEAD_FILE_WORD_MMAP_LINES,
        ),
        (
            "last positive flag wins",
            &["-c", "grep.linenumber=true"],
            &[
                "grep",
                "--no-line-number",
                "--line-number",
                "-w",
                "-e",
                "mmap",
                "HEAD",
            ],
            GP01_HEAD_FILE_WORD_MMAP_LINE_NUMBERS,
        ),
        (
            "last negative flag wins",
            &["-c", "grep.linenumber=false"],
            &[
                "grep",
                "-n",
                "--no-line-number",
                "-w",
                "-e",
                "mmap",
                "HEAD",
            ],
            GP01_HEAD_FILE_WORD_MMAP_LINES,
        ),
    ];

    for (label, prefix, argv, expected) in cases {
        let out = gp_run_with_prefix(&repo, prefix, argv, &[]);
        assert_cli_success(&out, label);
        assert_eq!(out.stdout, expected.as_bytes(), "{label}");
    }
}

#[test]
fn gp01_rev_linenumber_byte_offset_unchanged() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let baseline = run_libra_command(&["grep", "-b", "-w", "-e", "mmap", "HEAD"], &repo);
    assert_cli_success(&baseline, "gp01_rev_linenumber byte-offset baseline");
    assert_eq!(
        baseline.stdout,
        b"HEAD:file:1:4:foo mmap bar\nHEAD:file:3:13:foo_mmap bar mmap\nHEAD:file:4:4:foo mmap bar_mmap\nHEAD:file:5:13:foo_mmap bar mmap baz\n"
    );

    let configured = gp_run_with_prefix(
        &repo,
        &["-c", "grep.linenumber=true"],
        &[
            "grep",
            "--no-line-number",
            "-b",
            "-w",
            "-e",
            "mmap",
            "HEAD",
        ],
        &[],
    );
    assert_cli_success(&configured, "gp01_rev_linenumber byte-offset override");
    assert_eq!(configured.stdout, baseline.stdout);
}

#[test]
fn gp01_rev_files_with_matches() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-l", "mmap", "HEAD"], &repo);
    assert_cli_success(&out, "gp01_rev_files_with_matches");
    assert_eq!(out.stdout, b"HEAD:file\n");
}

#[test]
fn gp01_rev_count() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-c", "mmap", "HEAD", "--", "file"], &repo);
    assert_cli_success(&out, "gp01_rev_count");
    assert_eq!(out.stdout, b"HEAD:file:5\n");
}

#[test]
fn gp01_rev_files_without_match() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-L", "mmap", "HEAD", "--", "file", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp01_rev_files_without_match");
    assert_eq!(out.stdout, b"HEAD:and.txt\n");
}

#[test]
fn gp01_two_revs_order() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "vvv", "HEAD", "HEAD~0", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_two_revs_order");
    assert_eq!(out.stdout, b"HEAD:v:vvv\nHEAD~0:v:vvv\n");
}

#[test]
fn gp01_tree_object_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "vvv", "HEAD^{tree}", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_tree_object_rev");
    assert_eq!(out.stdout, b"HEAD^{tree}:v:vvv\n");
}

#[test]
fn gp01_tree_path_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "vvv", "HEAD:t"], &repo);
    assert_cli_success(&out, "gp01_tree_path_rev");
    assert_eq!(out.stdout, b"HEAD:t:a/v:vvv\nHEAD:t:v:vvv\n");
}

#[test]
fn gp01_blob_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "foo", "HEAD:and.txt"], &repo);
    assert_cli_success(&out, "gp01_blob_rev");
    assert_eq!(
        out.stdout,
        b"HEAD:and.txt:foo bar baz\nHEAD:and.txt:foo only\n"
    );
}

#[test]
fn gp01_dashdash_rev_over_file() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join("main"), "content\n").unwrap();
    let out = run_libra_command(&["grep", "-l", "o", "main", "--", "hello.c"], &repo);
    assert_cli_success(&out, "gp01_dashdash_rev_over_file");
    assert_eq!(out.stdout, b"main:hello.c\n");
}

#[test]
fn gp01_dashdash_path_over_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join("main"), "content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main"], &repo), "add main");
    let out = run_libra_command(&["grep", "o", "--", "main"], &repo);
    assert_cli_success(&out, "gp01_dashdash_path_over_rev");
    assert_eq!(out.stdout, b"main:content\n");
}

#[test]
fn gp01_rev_from_subdir() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-e", "test", "HEAD"], &repo.join("t"));
    assert_cli_success(&out, "gp01_rev_from_subdir");
    assert_eq!(out.stdout, b"HEAD:t:1:test\n");
}

#[test]
fn gp01_rev_full_name() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--full-name", "-n", "-e", "test", "HEAD"],
        &repo.join("t"),
    );
    assert_cli_success(&out, "gp01_rev_full_name");
    assert_eq!(out.stdout, b"HEAD:t/t:1:test\n");
}

#[test]
fn gp01_rev_null_bytes() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-z", "-n", "-e", "vvv", "HEAD", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_rev_null_bytes");
    assert_eq!(out.stdout, b"HEAD:v\x001\x00vvv\n");
}

#[test]
fn gp01_rev_heading() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--heading", "-e", "vvv", "HEAD", "--", "v", "t/v"],
        &repo,
    );
    assert_cli_success(&out, "gp01_rev_heading");
    assert_eq!(out.stdout, b"HEAD:t/v\nvvv\nHEAD:v\nvvv\n");
}

#[test]
fn gp01_rev_json_match() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--json", "grep", "-e", "vvv", "HEAD", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_rev_json_match");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["matches"],
        serde_json::json!([{"path": "v", "revision": "HEAD", "line_number": 1, "line": "vvv"}])
    );
}

#[test]
fn gp01_rev_json_files() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["--json", "grep", "-l", "-e", "vvv", "HEAD", "--", "v"],
        &repo,
    );
    assert_cli_success(&out, "gp01_rev_json_files");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["files_with_matches"],
        serde_json::json!(["HEAD:v"])
    );
}

#[test]
fn gp01_tree_option_unprefixed() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--tree", "HEAD", "-e", "vvv", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_tree_option_unprefixed");
    assert_eq!(out.stdout, b"v:vvv\n");
}

#[test]
fn gp01_no_index_rev_name_is_path() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join("main"), "content\n").unwrap();
    let out = run_libra_command(&["grep", "--no-index", "-e", "o", "main"], &repo);
    assert_cli_success(&out, "gp01_no_index_rev_name_is_path");
    assert_eq!(out.stdout, b"main:content\n");
}

#[test]
fn gp01_terminator_pattern_rev_path() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--", "mmap", "HEAD", "--", "file"], &repo);
    assert_cli_success(&out, "gp01_terminator_pattern_rev_path");
    assert_eq!(out.stdout, GP01_HEAD_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_terminator_pattern_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--", "mmap", "HEAD"], &repo);
    assert_cli_success(&out, "gp01_terminator_pattern_rev");
    assert_eq!(out.stdout, GP01_HEAD_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_terminator_hyphen_pattern() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--", "--", "dd"], &repo);
    assert_cli_success(&out, "gp01_terminator_hyphen_pattern");
    assert_eq!(out.stdout, b"dd:--\n");
}

#[test]
fn gp01_empty_pattern_file() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let empty_file = root.path().join("empty.pats");
    fs::write(&empty_file, "").unwrap();
    let out = run_libra_command(
        &["grep", "-f", empty_file.to_str().unwrap(), "--", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp01_empty_pattern_file");
    assert_eq!(out.stdout, b"refs.txt:see and.txt\n");
}

#[test]
fn gp01_no_index_missing_after_dashdash_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "mmap", "--", "nonexist"],
        &repo,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp01_no_index_missing_after_dashdash_stdout() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "mmap", "--", "nonexist"],
        &repo,
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn gp01_no_index_missing_after_dashdash_stderr() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "mmap", "--", "nonexist"],
        &repo,
    );
    assert!(out.stderr.is_empty());
}

#[test]
fn gp01_global_value_after_subcommand() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-connections",
            "2",
            "-e",
            "foo",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp01_global_value_after_subcommand");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp01_global_value_before_subcommand() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--max-connections",
            "2",
            "grep",
            "-e",
            "foo",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp01_global_value_before_subcommand");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp01_attached_short_value() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-efoo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp01_attached_short_value");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp01_top_magic_existing() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", ":/file"], &repo);
    assert_cli_success(&out, "gp01_top_magic_existing");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_long_magic_missing_accepted() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", ":(top)nonexist"], &repo);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp01_question_glob() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "mmap", "f?le"], &repo);
    assert_cli_success(&out, "gp01_question_glob");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_no_index_literal_magic() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "foo", "--", ":(literal)file"],
        &repo,
    );
    assert_cli_success(&out, "gp01_no_index_literal_magic");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_no_index_exclude_only() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "vvv", "--", ":(exclude)v"],
        &repo.join("t"),
    );
    assert_cli_success(&out, "gp01_no_index_exclude_only");
    assert_eq!(out.stdout, b"a/v:vvv\n");
}

#[test]
fn gp01_no_index_top_magic() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "vvv", "--", ":(top)v"],
        &repo.join("t"),
    );
    assert_cli_success(&out, "gp01_no_index_top_magic");
    assert_eq!(out.stdout, b"../v:vvv\n");
}

#[test]
fn gp01_no_index_icase_glob() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "vvv", "--", ":(icase)T/*"],
        &repo,
    );
    assert_cli_success(&out, "gp01_no_index_icase_glob");
    assert_eq!(out.stdout, b"t/a/v:vvv\nt/v:vvv\n");
}

#[test]
fn gp01_no_index_icase_parent_literal() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "vvv", "--", ":(icase)../V"],
        &repo.join("t"),
    );
    assert_cli_success(&out, "gp01_no_index_icase_parent_literal");
    assert_eq!(out.stdout, b"../v:vvv\n");
}

#[test]
fn gp01_no_index_icase_parent_glob() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "vvv", "--", ":(icase)../T/*"],
        &repo.join("t"),
    );
    assert_cli_success(&out, "gp01_no_index_icase_parent_glob");
    assert_eq!(out.stdout, b"a/v:vvv\nv:vvv\n");
}

#[test]
fn gp01_hyphen_short_value() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-index", "-e", "-.", "--", "dd"], &repo);
    assert_cli_success(&out, "gp01_hyphen_short_value");
    assert_eq!(out.stdout, b"dd:--\n");
}

#[test]
fn gp01_hyphen_long_value() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-index", "--regexp", "-.", "--", "dd"], &repo);
    assert_cli_success(&out, "gp01_hyphen_long_value");
    assert_eq!(out.stdout, b"dd:--\n");
}

#[test]
fn gp01_operator_like_value() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join("opts.txt"), "--not\n").unwrap();
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "--not", "--", "opts.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp01_operator_like_value");
    assert_eq!(out.stdout, b"opts.txt:--not\n");
}

#[test]
fn gp01_no_index_glob_dashdash() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-index", "-e", "mmap", "--", "fi*"], &repo);
    assert_cli_success(&out, "gp01_no_index_glob_dashdash");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_no_index_glob_positional() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-index", "-e", "mmap", "fi*"], &repo);
    assert_cli_success(&out, "gp01_no_index_glob_positional");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_no_index_dir_glob() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-n", "-e", "vvv", "--", "t/*"],
        &repo,
    );
    assert_cli_success(&out, "gp01_no_index_dir_glob");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\n");
}

#[test]
fn gp01_no_index_overlapping_roots() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--no-index", "-e", "mmap", "--", "file", "fi*"],
        &repo,
    );
    assert_cli_success(&out, "gp01_no_index_overlapping_roots");
    assert_eq!(out.stdout, GP01_FILE_MMAP_LINES.as_bytes());
}

#[test]
fn gp01_annotated_tag_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "v1"], &repo),
        "create annotated tag v1",
    );
    let out = run_libra_command(&["grep", "-e", "vvv", "v1", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_annotated_tag_rev");
    assert_eq!(out.stdout, b"v1:v:vvv\n");
}

#[test]
fn gp01_nested_tag_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "v1"], &repo),
        "create annotated tag v1",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1n", "-m", "n", "v1"], &repo),
        "create nested tag v1n",
    );
    let out = run_libra_command(&["grep", "-e", "vvv", "v1n", "--", "v"], &repo);
    assert_cli_success(&out, "gp01_nested_tag_rev");
    assert_eq!(out.stdout, b"v1n:v:vvv\n");
}

// ── GP-02: Pattern expressions ───────────────────────────────────────

grep_refusal_gates!(
    U128 gp02_and_not_preceded__msg, gp02_and_not_preceded__code, gp02_and_not_preceded__exit,
         gp02_and_not_preceded__stdout, gp02_and_not_preceded__json, gp02_and_not_preceded__machine_lines,
         gp02_and_not_preceded__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--and not preceded by pattern expression",
    argv = &["grep", "--and", "-e", "bar", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp02_and_not_followed__msg, gp02_and_not_followed__code, gp02_and_not_followed__exit,
         gp02_and_not_followed__stdout, gp02_and_not_followed__json, gp02_and_not_followed__machine_lines,
         gp02_and_not_followed__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--and not followed by pattern expression",
    argv = &["grep", "-e", "foo", "--and", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp02_not_not_followed__msg, gp02_not_not_followed__code, gp02_not_not_followed__exit,
         gp02_not_not_followed__stdout, gp02_not_not_followed__json, gp02_not_not_followed__machine_lines,
         gp02_not_not_followed__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--not not followed by pattern expression",
    argv = &["grep", "--not", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp02_not_non_pattern__msg, gp02_not_non_pattern__code, gp02_not_non_pattern__exit,
         gp02_not_non_pattern__stdout, gp02_not_non_pattern__json, gp02_not_non_pattern__machine_lines,
         gp02_not_non_pattern__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--not followed by non pattern expression",
    argv = &["grep", "--not", "--and", "-e", "foo", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp02_unmatched_open__msg, gp02_unmatched_open__code, gp02_unmatched_open__exit,
         gp02_unmatched_open__stdout, gp02_unmatched_open__json, gp02_unmatched_open__machine_lines,
         gp02_unmatched_open__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "unmatched ( for expression group",
    argv = &["grep", "(", "-e", "foo", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp02_stray_close__msg, gp02_stray_close__code, gp02_stray_close__exit,
         gp02_stray_close__stdout, gp02_stray_close__json, gp02_stray_close__machine_lines,
         gp02_stray_close__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "incomplete pattern expression group: )",
    argv = &["grep", "-e", "foo", ")", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U gp02_operator_after_positional__msg, gp02_operator_after_positional__code, gp02_operator_after_positional__exit,
      gp02_operator_after_positional__stdout, gp02_operator_after_positional__json, gp02_operator_after_positional__machine_lines,
      gp02_operator_after_positional__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "option '--and' must come before non-option arguments",
    argv = &["grep", "foo", "--and", "-e", "bar", "and.txt"],
    env = &[],
    setup = gp_noop_setup
);

#[test]
fn gp02_and() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-e", "foo", "--and", "-e", "bar", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp02_and");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\n");
}

#[test]
fn gp02_or_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_or_not");
    assert_eq!(
        out.stdout,
        b"hello_world:Hello world\nhello_world:HeLLo world\nhello_world:Hello_world\n"
    );
}

#[test]
fn gp02_not_and_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_not_and_not");
    assert_eq!(out.stdout, b"hello_world:HeLLo world\n");
}

#[test]
fn gp02_invert_not_and_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "-v",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_invert_not_and_not");
    assert_eq!(
        out.stdout,
        b"hello_world:Hello world\nhello_world:Hello_world\nhello_world:HeLLo_world\n"
    );
}

#[test]
fn gp02_and_binds_tighter() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-e", "foo", "-e", "bar", "--and", "-e", "baz", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_and_binds_tighter");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp02_group_and() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "(", "-e", "foo", "--or", "-e", "bar", ")", "--and", "-e", "only", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_group_and");
    assert_eq!(out.stdout, b"and.txt:foo only\nand.txt:bar only\n");
}

#[test]
fn gp02_not_group() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--not", "(", "-e", "foo", "--or", "-e", "baz", ")", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_not_group");
    assert_eq!(out.stdout, b"and.txt:bar only\n");
}

#[test]
fn gp02_double_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--not", "--not", "-e", "foo", "and.txt"], &repo);
    assert_cli_success(&out, "gp02_double_not");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp02_all_match_implicit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--all-match", "-e", "foo", "-e", "baz", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp02_all_match_implicit");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp02_all_match_explicit_or() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--all-match",
            "-e",
            "foo",
            "--or",
            "-e",
            "nope",
            "and.txt",
        ],
        &repo,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp02_all_match_group() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--all-match",
            "(",
            "-e",
            "foo",
            "--or",
            "-e",
            "nope",
            ")",
            "-e",
            "bar",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_all_match_group");
    assert_eq!(
        out.stdout,
        b"and.txt:foo bar baz\nand.txt:foo only\nand.txt:bar only\n"
    );
}

#[test]
fn gp02_all_match_sole_group() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--all-match",
            "(",
            "-e",
            "foo",
            "--or",
            "-e",
            "nope",
            ")",
            "and.txt",
        ],
        &repo,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp02_all_match_rightmost_group() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--all-match",
            "-e",
            "bar",
            "(",
            "-e",
            "foo",
            "--or",
            "-e",
            "nope",
            ")",
            "and.txt",
        ],
        &repo,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp02_newline_pattern_binding() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-e", "foo\nbar", "--and", "-e", "only", "--", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_newline_pattern_binding");
    assert_eq!(
        out.stdout,
        b"and.txt:foo bar baz\nand.txt:foo only\nand.txt:bar only\n"
    );
}

#[test]
fn gp02_newline_positional() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "zzz\nonly", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp02_newline_positional");
    assert_eq!(out.stdout, b"and.txt:foo only\nand.txt:bar only\n");
}

#[test]
fn gp02_newline_all_match() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--all-match", "-e", "foo\nnope", "--", "and.txt"],
        &repo,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp02_newline_empty_fragment() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "zzz\n", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp02_newline_empty_fragment");
    assert_eq!(
        out.stdout,
        b"and.txt:foo bar baz\nand.txt:foo only\nand.txt:bar only\n"
    );
}

#[test]
fn gp02_file_patterns_in_order() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let pats = root.path().join("pats.txt");
    fs::write(&pats, "foo\nbar\n").unwrap();
    let out = run_libra_command(
        &[
            "grep",
            "-f",
            pats.to_str().unwrap(),
            "--and",
            "-e",
            "baz",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_file_patterns_in_order");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp02_invert_and() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-v", "-e", "foo", "--and", "-e", "bar", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp02_invert_and");
    assert_eq!(out.stdout, b"and.txt:foo only\nand.txt:bar only\n");
}

#[test]
fn gp02_and_then_or() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-e", "foo", "--and", "-e", "bar", "--or", "-e", "only", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_and_then_or");
    assert_eq!(
        out.stdout,
        b"and.txt:foo bar baz\nand.txt:foo only\nand.txt:bar only\n"
    );
}

#[test]
fn gp02_leading_or_ignored() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--or", "-e", "foo", "and.txt"], &repo);
    assert_cli_success(&out, "gp02_leading_or_ignored");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\nand.txt:foo only\n");
}

#[test]
fn gp02_json_total() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--json", "grep", "-e", "foo", "--and", "-e", "bar", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp02_json_total");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["total_matches"], serde_json::json!(1));
}

#[test]
fn gp02_or_only_positional_pattern() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--or", "and.txt"], &repo);
    assert_cli_success(&out, "gp02_or_only_positional_pattern");
    assert_eq!(out.stdout, b"refs.txt:see and.txt\n");
}

// =========================================================================
// GP-03 (`--column` column numbers and ADR-GP-05 fragment selection)
// =========================================================================

#[test]
fn gp03_first_match_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--column", "-e", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp03_first_match_column");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:5:foo mmap bar\n\
         file:5:foo_mmap bar\n\
         file:5:foo_mmap bar mmap\n\
         file:5:foo mmap bar_mmap\n\
         file:5:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_line_and_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--column", "-n", "-e", "mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_line_and_column");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:1:5:foo mmap bar\n\
         file:2:5:foo_mmap bar\n\
         file:3:5:foo_mmap bar mmap\n\
         file:4:5:foo mmap bar_mmap\n\
         file:5:5:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_only_matching() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--column", "-n", "-o", "-e", "mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_only_matching");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:1:5:mmap\n\
         file:2:5:mmap\n\
         file:3:5:mmap\n\
         file:3:14:mmap\n\
         file:4:5:mmap\n\
         file:4:14:mmap\n\
         file:5:5:mmap\n\
         file:5:14:mmap\n"
    );
}

#[test]
fn gp03_or_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_or_not");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello_world:3:Hello world\n\
         hello_world:1:HeLLo world\n\
         hello_world:3:Hello_world\n"
    );
}

#[test]
fn gp03_invert_or_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "-v",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_invert_or_not");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello_world:6:HeLLo_world\n"
    );
}

#[test]
fn gp03_invert_not_and_not() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "--invert-match",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_invert_not_and_not");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello_world:3:Hello world\n\
         hello_world:3:Hello_world\n\
         hello_world:6:HeLLo_world\n"
    );
}

#[test]
fn gp03_word_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--column", "-w", "-C1", "-e", "mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_word_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:5:foo mmap bar\n\
         file-foo_mmap bar\n\
         file:14:foo_mmap bar mmap\n\
         file:5:foo mmap bar_mmap\n\
         file:14:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_word_leftmost() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-w", "-e", "bar", "-e", "mmap", "--", "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_word_leftmost");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:5:foo mmap bar\n\
         file:10:foo_mmap bar\n\
         file:10:foo_mmap bar mmap\n\
         file:5:foo mmap bar_mmap\n\
         file:10:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_invert_and_unmatched() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-v", "-e", "bar", "--and", "-e", "nomatch", "--", "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_invert_and_unmatched");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:1:foo mmap bar\n\
         file:1:foo_mmap bar\n\
         file:1:foo_mmap bar mmap\n\
         file:1:foo mmap bar_mmap\n\
         file:1:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_and_not_positive() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-e", "o", "--and", "--not", "-e", "zzz", "--", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_and_not_positive");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:2:foo bar baz\n\
         and.txt:2:foo only\n\
         and.txt:5:bar only\n"
    );
}

#[test]
fn gp03_anchor_or() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-n", "-e", "mmap$", "--or", "-e", "baz", "--", "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_anchor_or");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:3:14:foo_mmap bar mmap\n\
         file:4:14:foo mmap bar_mmap\n\
         file:5:19:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_rev_prefix() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--column", "-e", "mmap", "HEAD", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_rev_prefix");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD:file:5:foo mmap bar\n\
         HEAD:file:5:foo_mmap bar\n\
         HEAD:file:5:foo_mmap bar mmap\n\
         HEAD:file:5:foo mmap bar_mmap\n\
         HEAD:file:5:foo_mmap bar mmap baz\n"
    );
}

#[test]
fn gp03_fragments_leftmost() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-o", "-e", "bar", "-e", "foo", "--", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp03_fragments_leftmost");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo\n\
         and.txt:bar\n\
         and.txt:foo\n\
         and.txt:bar\n"
    );
}

#[test]
fn gp03_fragments_longest_at_same_start() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-o", "-e", "foo", "-e", "foo mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_fragments_longest_at_same_start");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "file:foo mmap\n\
         file:foo\n\
         file:foo\n\
         file:foo mmap\n\
         file:foo\n"
    );
}

#[test]
fn gp03_fragments_empty_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-o", "-e", "", "--", "and.txt"], &repo);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn gp03_fragments_empty_stdout() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-o", "-e", "", "--", "and.txt"], &repo);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "expected 0 bytes stdout for -o -e '', got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn gp03_fragments_zero_width_first() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-o", "-e", "", "-e", "only", "--", "and.txt"],
        &repo,
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "expected 0 bytes stdout when zero-width wins first, got {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn gp03_fragments_longer_at_same_start() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-o", "-e", "", "-e", "foo", "--", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp03_fragments_longer_at_same_start");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo\nand.txt:foo\n"
    );
}

#[test]
fn gp03_count_unaffected() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--column", "-c", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp03_count_unaffected");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "file:5\n");
}

#[test]
fn gp03_after_context_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-A1", "-e", "foo", "--and", "-e", "bar", "--", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_after_context_column");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:1:foo bar baz\nand.txt-1-foo only\n"
    );
}

#[test]
fn gp03_before_context_no_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "--column", "-B1", "-e", "bar", "--and", "-e", "only", "--", "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_before_context_no_column");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt-foo only\nand.txt:1:bar only\n"
    );
}

#[test]
fn gp03_byte_offset_unchanged() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-b", "-v", "-e", "bar", "--and", "-e", "nomatch", "--", "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp03_byte_offset_unchanged");
    let first_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    assert_eq!(first_line, "file:1:9:foo mmap bar");
}

#[test]
fn gp03_json_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["--json", "grep", "--column", "-e", "mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp03_json_column");
    let json = parse_json_stdout(&out);
    let cols: Vec<u64> = json["data"]["matches"]
        .as_array()
        .expect("matches array")
        .iter()
        .map(|item| item["column"].as_u64().expect("column field"))
        .collect();
    assert_eq!(cols, vec![5, 5, 5, 5, 5]);
}

// ---------------------------------------------------------------------------
// GP-05: Binary file detection & reporting (ADR-GP-07)
// ---------------------------------------------------------------------------

fn grep_fx_with_attr(root: &Path, attr_content: &str) -> PathBuf {
    let repo = grep_fx(root);
    fs::write(repo.join(".gitattributes"), attr_content).expect("write .gitattributes");
    repo
}

fn grep_fx_with_index_attr(root: &Path) -> PathBuf {
    let repo = grep_fx_with_attr(root, "text.txt -diff\n");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], &repo),
        "add .gitattributes",
    );
    fs::remove_file(repo.join(".gitattributes")).expect("remove worktree .gitattributes");
    repo
}

#[test]
fn gp05_match_line() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_match_line");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file bin matches\n"
    );
}

#[test]
fn gp05_match_stderr_empty() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_match_stderr_empty");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn gp05_files_with_matches() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-l", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_files_with_matches");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "bin\n");
}

#[test]
fn gp05_count() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-c", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_count");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "bin:1\n");
}

#[test]
fn gp05_quiet_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-q", "ina", "bin"], &repo);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn gp05_ignore_binary_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-I", "ina", "bin"], &repo);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp05_ignore_binary_stderr() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-I", "ina", "bin"], &repo);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn gp05_files_without_match_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-L", "ina", "bin"], &repo);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp05_invert() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-v", "zzz", "bin"], &repo);
    assert_cli_success(&out, "gp05_invert");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file bin matches\n"
    );
}

#[test]
fn gp05_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "ina", "HEAD", "--", "bin"], &repo);
    assert_cli_success(&out, "gp05_rev");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file HEAD:bin matches\n"
    );
}

#[test]
fn gp05_cached() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--cached", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_cached");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file bin matches\n"
    );
}

#[test]
fn gp05_text_flag() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-a", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_text_flag");
    assert_eq!(out.stdout.as_slice(), b"bin:binary\0file\0m[*]c\0*\0\n");
}

#[test]
fn gp05_attr_worktree() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(&["grep", "text", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_worktree");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file text.txt matches\n"
    );
}

#[test]
fn gp05_attr_cached() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(&["grep", "--cached", "text", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_cached");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file text.txt matches\n"
    );
}

#[test]
fn gp05_attr_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(&["grep", "text", "HEAD", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_rev");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file HEAD:text.txt matches\n"
    );
}

#[test]
fn gp05_attr_index_fallback() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_index_attr(root.path());
    let out = run_libra_command(&["grep", "text", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_index_fallback");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file text.txt matches\n"
    );
}

#[test]
fn gp05_attr_rev_ignores_index() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_index_attr(root.path());
    let out = run_libra_command(&["grep", "text", "HEAD", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_rev_ignores_index");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "HEAD:text.txt:text\n");
}

#[test]
fn gp05_attr_binary_macro() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt binary\n");
    let out = run_libra_command(&["grep", "text", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_binary_macro");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file text.txt matches\n"
    );
}

#[test]
fn gp05_attr_diff_forces_text() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "bin diff\n");
    let out = run_libra_command(&["grep", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_attr_diff_forces_text");
    assert_eq!(out.stdout.as_slice(), b"bin:binary\0file\0m[*]c\0*\0\n");
}

#[test]
fn gp05_json_binary_matches() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--json", "grep", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_json_binary_matches");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["binary_matches"], serde_json::json!(["bin"]));
    assert_eq!(json["data"]["total_matches"], 1);
    assert_eq!(json["data"]["total_files"], 1);
    assert_eq!(json["data"]["matches"], serde_json::json!([]));
}

#[test]
fn gp05_attr_diff_then_binary() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt diff binary\n");
    let out = run_libra_command(&["grep", "text", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_diff_then_binary");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file text.txt matches\n"
    );
}

#[test]
fn gp05_attr_binary_then_diff() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt binary diff\n");
    let out = run_libra_command(&["grep", "text", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_binary_then_diff");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "text.txt:text\n");
}

#[test]
fn gp05_attr_binary_then_unset() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt binary !diff\n");
    let out = run_libra_command(&["grep", "text", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_binary_then_unset");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "text.txt:text\n");
}

#[test]
fn gp05_attr_tree_object_ignored() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(&["grep", "text", "HEAD^{tree}", "--", "text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_tree_object_ignored");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD^{tree}:text.txt:text\n"
    );
}

#[test]
fn gp05_attr_tree_object_ignore_binary_flag() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(
        &["grep", "-I", "text", "HEAD^{tree}", "--", "text.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp05_attr_tree_object_ignore_binary_flag");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD^{tree}:text.txt:text\n"
    );
}

#[test]
fn gp05_attr_blob_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_attr(root.path(), "text.txt -diff\n");
    let out = run_libra_command(&["grep", "text", "HEAD:text.txt"], &repo);
    assert_cli_success(&out, "gp05_attr_blob_rev");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Binary file HEAD:text.txt matches\n"
    );
}

#[test]
fn gp05_ignore_then_text() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-I", "-a", "ina", "bin"], &repo);
    assert_cli_success(&out, "gp05_ignore_then_text");
    assert_eq!(out.stdout.as_slice(), b"bin:binary\0file\0m[*]c\0*\0\n");
}

#[test]
fn gp05_text_then_ignore_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-a", "-I", "ina", "bin"], &repo);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn gp05_index_loaded_once() {
    let root = tempdir().unwrap();
    let repo = grep_fx_with_index_attr(root.path());
    let out = run_libra_command_with_env(
        &["grep", "text", "--", "text.txt", "t"],
        &repo,
        &[("LIBRA_TEST_GREP_ATTR_STATS", "1")],
    );
    assert_cli_success(&out, "gp05_index_loaded_once");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "grep-attr-stats: index-loads=1\n"
    );
}

// ---------------------------------------------------------------------------
// Issue #535 GP-04: `-p`/`--show-function` function header lines (40 gates)
// ---------------------------------------------------------------------------

fn gp04_setup_custom_funcname(repo: &Path) {
    fs::write(repo.join(".gitattributes"), "hello.c diff=custom\n").expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.funcname", "^#"], repo),
        "config diff.custom.funcname",
    );
}

fn gp04_setup_custom_xfuncname(repo: &Path) {
    fs::write(repo.join(".gitattributes"), "hello.ps1 diff=custom\n")
        .expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.xfuncname", "^function .*$"], repo),
        "config diff.custom.xfuncname",
    );
}

fn gp04_setup_negated_last(repo: &Path) {
    fs::write(repo.join(".gitattributes"), "hello.c diff=custom\n").expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.xfuncname", "!foo"], repo),
        "config diff.custom.xfuncname !foo",
    );
}

fn gp04_setup_bad_funcname(repo: &Path) {
    fs::write(repo.join(".gitattributes"), "hello.c diff=custom\n").expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.xfuncname", "^("], repo),
        "config diff.custom.xfuncname ^(",
    );
}

#[test]
fn gp04_show_function() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_show_function");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=int main(int argc, const char **argv)\nhello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_before_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-p", "-B5", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_before_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.c-#include <stdio.h>\n",
            "hello.c-\n",
            "hello.c=int main(int argc, const char **argv)\n",
            "hello.c-{\n",
            "hello.c-\tprintf(\"Hello world.\\n\");\n",
            "hello.c:\treturn 0;\n",
        )
    );
}

#[test]
fn gp04_context_and() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-p", "-C3", "-e", "int", "--and", "-e", "Hello", "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_context_and");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.c-\n",
            "hello.c=int main(int argc, const char **argv)\n",
            "hello.c-{\n",
            "hello.c:\tprintf(\"Hello world.\\n\");\n",
            "hello.c-\treturn 0;\n",
            "hello.c-\t/* char ?? */\n",
            "hello.c-}\n",
        )
    );
}

#[test]
fn gp04_header_is_match() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-p", "int", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_header_is_match");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.c:int main(int argc, const char **argv)\n",
            "hello.c:\tprintf(\"Hello world.\\n\");\n",
        )
    );
}

#[test]
fn gp04_line_number() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-n", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_line_number");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=3=int main(int argc, const char **argv)\nhello.c:6:\treturn 0;\n"
    );
}

#[test]
fn gp04_between_matches() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-p", "-e", "Hello", "-e", "dummy", "hello.ps1"],
        &repo,
    );
    assert_cli_success(&out, "gp04_between_matches");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.ps1:function dummy() {}\n",
            "hello.ps1=function hello() {\n",
            "hello.ps1:  echo \"Hello world.\"\n",
            "hello.ps1:  echo \"Hello again.\"\n",
            "hello.ps1:function dummy() {}\n",
        )
    );
}

#[test]
fn gp04_max_count_1() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-count",
            "1",
            "--show-function",
            "Hello",
            "hello.ps1",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_max_count_1");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.ps1=function hello() {\nhello.ps1:  echo \"Hello world.\"\n"
    );
}

#[test]
fn gp04_max_count_2() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-count",
            "2",
            "--show-function",
            "Hello",
            "hello.ps1",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_max_count_2");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.ps1=function hello() {\n",
            "hello.ps1:  echo \"Hello world.\"\n",
            "hello.ps1:  echo \"Hello again.\"\n",
        )
    );
}

#[test]
fn gp04_only_matching() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-o", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_only_matching");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello.c:return\n");
}

#[test]
fn gp04_header_match_fragments() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-o", "-p", "-e", "int", "-e", "int main", "--", "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_header_match_fragments");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c:int main\nhello.c:int\nhello.c:int\n"
    );
}

#[test]
fn gp04_commit_rev_driver() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp04_setup_custom_funcname(&repo);
    let out = run_libra_command(&["grep", "-p", "return", "HEAD", "--", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_commit_rev_driver");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD:hello.c=#include <stdio.h>\nHEAD:hello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_tree_object_default_rule() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp04_setup_custom_funcname(&repo);
    let out = run_libra_command(
        &["grep", "-p", "return", "HEAD^{tree}", "--", "hello.c"],
        &repo,
    );
    assert_cli_success(&out, "gp04_tree_object_default_rule");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD^{tree}:hello.c=int main(int argc, const char **argv)\nHEAD^{tree}:hello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_blob_rev_driver() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp04_setup_custom_funcname(&repo);
    let out = run_libra_command(&["grep", "-p", "return", "HEAD:hello.c"], &repo);
    assert_cli_success(&out, "gp04_blob_rev_driver");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD:hello.c=#include <stdio.h>\nHEAD:hello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_only_matching_header_fragments() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-o", "-p", "-e", "int", "--and", "-e", "Hello", "--", "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_only_matching_header_fragments");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=int\nhello.c=int\nhello.c:int\nhello.c:Hello\n"
    );
}

#[test]
fn gp04_only_matching_line_number() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-o", "-n", "-p", "-e", "int", "--and", "-e", "Hello", "--", "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_only_matching_line_number");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=3=int\nhello.c=3=int\nhello.c:5:int\nhello.c:5:Hello\n"
    );
}

#[test]
fn gp04_only_matching_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep", "-o", "--column", "-p", "-e", "int", "--and", "-e", "Hello", "--", "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp04_only_matching_column");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=1=int\nhello.c=10=int\nhello.c:4:int\nhello.c:10:Hello\n"
    );
}

#[test]
fn gp04_count() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-c", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_count");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello.c:1\n");
}

#[test]
fn gp04_rev_prefix() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-p", "return", "HEAD", "--", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_rev_prefix");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HEAD:hello.c=int main(int argc, const char **argv)\nHEAD:hello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_funcname_config() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp04_setup_custom_funcname(&repo);
    let out = run_libra_command(&["grep", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_funcname_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=#include <stdio.h>\nhello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_xfuncname_config() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp04_setup_custom_xfuncname(&repo);
    let out = run_libra_command(&["grep", "-p", "echo", "hello.ps1"], &repo);
    assert_cli_success(&out, "gp04_xfuncname_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.ps1=function hello() {\n",
            "hello.ps1:  echo \"Hello world.\"\n",
            "hello.ps1:  echo \"Hello again.\"\n",
        )
    );
}

#[test]
fn gp04_default_rule_comments() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-p", "-e", "#", "hello.ps1"], &repo);
    assert_cli_success(&out, "gp04_default_rule_comments");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "hello.ps1:# No-op.\n",
            "hello.ps1=function dummy() {}\n",
            "hello.ps1:# Say hello.\n",
            "hello.ps1=function hello() {\n",
            "hello.ps1:} # hello\n",
            "hello.ps1:# Still a no-op.\n",
        )
    );
}

#[test]
fn gp04_no_index() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-index", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_no_index");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=int main(int argc, const char **argv)\nhello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_json_function_entry() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--json", "grep", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_json_function_entry");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["matches"][0],
        serde_json::json!({
            "path": "hello.c",
            "line_number": 3,
            "line": "int main(int argc, const char **argv)",
            "is_function": true
        })
    );
}

#[test]
fn gp04_json_total_excludes_function() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--json", "grep", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_json_total_excludes_function");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["total_matches"], serde_json::json!(1));
}

#[test]
fn gp04_exclusion_then_positive() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join(".gitattributes"), "hello.c diff=custom\n").expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(
            &["config", "diff.custom.xfuncname", "!^int\n^[a-z#]"],
            &repo,
        ),
        "config multiline xfuncname",
    );
    let out = run_libra_command(&["grep", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_exclusion_then_positive");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=#include <stdio.h>\nhello.c:\treturn 0;\n"
    );
}

#[test]
fn gp04_cached_index_attr() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    fs::write(repo.join(".gitattributes"), "hello.c diff=custom\n").expect("write .gitattributes");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], &repo),
        "add .gitattributes",
    );
    fs::remove_file(repo.join(".gitattributes")).expect("remove worktree .gitattributes");
    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.funcname", "^#"], &repo),
        "config diff.custom.funcname",
    );
    let out = run_libra_command(&["grep", "--cached", "-p", "return", "hello.c"], &repo);
    assert_cli_success(&out, "gp04_cached_index_attr");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello.c=#include <stdio.h>\nhello.c:\treturn 0;\n"
    );
}

grep_refusal_gates!(
    U gp04_negated_last__msg,
    gp04_negated_last__code,
    gp04_negated_last__exit,
    gp04_negated_last__stdout,
    gp04_negated_last__json,
    gp04_negated_last__machine_lines,
    gp04_negated_last__machine_json;
    code = "LBR-CLI-002",
    category = "cli",
    msg = "Last expression must not be negated: !foo",
    argv = &["grep", "-p", "return", "hello.c"],
    env = &[],
    setup = gp04_setup_negated_last
);

grep_refusal_gates!(
    U gp04_bad_funcname__msg,
    gp04_bad_funcname__code,
    gp04_bad_funcname__exit,
    gp04_bad_funcname__stdout,
    gp04_bad_funcname__json,
    gp04_bad_funcname__machine_lines,
    gp04_bad_funcname__machine_json;
    code = "LBR-CLI-002",
    category = "cli",
    msg = "Invalid regexp to look for hunk header: ^(",
    argv = &["grep", "-p", "return", "hello.c"],
    env = &[],
    setup = gp04_setup_bad_funcname
);

// ── GP-06: Color output (ADR-GP-08) ──────────────────────────────────

fn gp06_cfg(repo: &Path, key: &str, value: &str) {
    assert_cli_success(
        &run_libra_command(&["config", key, value], repo),
        &format!("config {key}={value}"),
    );
}

fn gp06_setup_bad_slot_value(repo: &Path) {
    gp06_cfg(repo, "color.grep.match", "bogus");
}

fn gp06_setup_bad_color_bool(repo: &Path) {
    gp06_cfg(repo, "color.grep", "bogus");
}

#[test]
fn gp06_line_column() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-n",
            "--column",
            "-e",
            "mmap",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_line_column");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mfile\x1b[m\x1b[36m:\x1b[m\x1b[32m1\x1b[m\x1b[36m:\x1b[m\x1b[32m5\x1b[m\x1b[36m:\x1b[mfoo \x1b[1;31mmmap\x1b[m bar"
    );
}

#[test]
fn gp06_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-C1",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[mfoo bar baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo \x1b[1;31monly\x1b[m\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mbar \x1b[1;31monly\x1b[m\n",
        )
    );
}

#[test]
fn gp06_invert_match_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-v",
            "-C1",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_invert_match_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo bar baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[mfoo \x1b[1;31monly\x1b[m\n",
        )
    );
}

#[test]
fn gp06_function() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["--color=always", "grep", "-n", "-p", "return", "hello.c"],
        &repo,
    );
    assert_cli_success(&out, "gp06_function");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mhello.c\x1b[m\x1b[36m=\x1b[m\x1b[32m3\x1b[m\x1b[36m=\x1b[mint main(int argc, const char **argv)\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m:\x1b[m\x1b[32m6\x1b[m\x1b[36m:\x1b[m\t\x1b[1;31mreturn\x1b[m 0;\n",
        )
    );
}

#[test]
fn gp06_null() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-z",
            "-n",
            "-e",
            "foo",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_null");
    assert_eq!(
        out.stdout,
        b"\x1b[35mand.txt\x1b[m\0\x1b[32m1\x1b[m\0\x1b[1;31mfoo\x1b[m bar baz\n\x1b[35mand.txt\x1b[m\0\x1b[32m2\x1b[m\0\x1b[1;31mfoo\x1b[m only\n"
    );
}

#[test]
fn gp06_count() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["--color=always", "grep", "-c", "-e", "foo", "--", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp06_count");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m2\n"
    );
}

#[test]
fn gp06_files() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["--color=always", "grep", "-l", "-e", "foo"], &repo);
    assert_cli_success(&out, "gp06_files");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\x1b[35mand.txt\x1b[m\n\x1b[35mfile\x1b[m\n"
    );
}

#[test]
fn gp06_rev_prefix() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["--color=always", "grep", "-e", "vvv", "HEAD", "--", "v"],
        &repo,
    );
    assert_cli_success(&out, "gp06_rev_prefix");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\x1b[35mHEAD:v\x1b[m\x1b[36m:\x1b[m\x1b[1;31mvvv\x1b[m\n"
    );
}

#[test]
fn gp06_heading_break() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "--heading",
            "--break",
            "-e",
            "vvv",
            "--",
            "v",
            "t/v",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_heading_break");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\x1b[35mt/v\x1b[m\n\x1b[1;31mvvv\x1b[m\n\n\x1b[35mv\x1b[m\n\x1b[1;31mvvv\x1b[m\n"
    );
}

#[test]
fn gp06_slot_config() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.filename", "yellow");
    gp06_cfg(&repo, "color.grep.linenumber", "blue");
    gp06_cfg(&repo, "color.grep.selected", "green");
    gp06_cfg(&repo, "color.grep.context", "red");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-n",
            "-C1",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_slot_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[33mand.txt\x1b[m\x1b[36m-\x1b[m\x1b[34m1\x1b[m\x1b[36m-\x1b[m\x1b[31mfoo bar baz\x1b[m\n",
            "\x1b[33mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[34m2\x1b[m\x1b[36m:\x1b[m\x1b[32mfoo \x1b[m\x1b[1;31monly\x1b[m\x1b[32m\x1b[m\n",
            "\x1b[33mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[34m3\x1b[m\x1b[36m:\x1b[m\x1b[32mbar \x1b[m\x1b[1;31monly\x1b[m\x1b[32m\x1b[m\n",
        )
    );
}

#[test]
fn gp06_rgb_and_attribute() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.matchSelected", "#ff0000");
    gp06_cfg(&repo, "color.grep.filename", "bold");
    let out = run_libra_command(
        &["--color=always", "grep", "-e", "foo", "--", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "gp06_rgb_and_attribute");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[1mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[38;2;255;0;0mfoo\x1b[m bar baz"
    );
}

#[test]
fn gp06_config_always() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep", "always");
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_config_always");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m bar baz"
    );
}

#[test]
fn gp06_ui_always() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.ui", "always");
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_ui_always");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m bar baz"
    );
}

#[test]
fn gp06_no_color_wins() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep", "always");
    let out = run_libra_command(&["--no-color", "grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_no_color_wins");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo bar baz\nand.txt:foo only\n"
    );
}

#[test]
fn gp06_color_flag_wins() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep", "never");
    let out = run_libra_command(&["--color", "grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_color_flag_wins");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m bar baz"
    );
}

#[test]
fn gp06_auto_piped_plain() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_auto_piped_plain");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo bar baz\nand.txt:foo only\n"
    );
}

#[test]
fn gp06_separator_config() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.separator", "red");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-C1",
            "-e",
            "^foo mmap bar$",
            "-e",
            "baz$",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_separator_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mfile\x1b[m\x1b[31m:\x1b[m\x1b[1;31mfoo mmap bar\x1b[m\n",
            "\x1b[35mfile\x1b[m\x1b[31m-\x1b[mfoo_mmap bar\n",
            "\x1b[31m--\x1b[m\n",
            "\x1b[35mfile\x1b[m\x1b[31m-\x1b[mfoo mmap bar_mmap\n",
            "\x1b[35mfile\x1b[m\x1b[31m:\x1b[mfoo_mmap bar mmap \x1b[1;31mbaz\x1b[m\n",
        )
    );
}

#[test]
fn gp06_match_alias() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.match", "yellow");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-C1",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_match_alias");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[mfoo bar baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo \x1b[33monly\x1b[m\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mbar \x1b[33monly\x1b[m\n",
        )
    );
}

#[test]
fn gp06_and_not_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.matchSelected", "green");
    gp06_cfg(&repo, "color.grep.matchContext", "blue");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-C1",
            "-e",
            "foo",
            "--and",
            "--not",
            "-e",
            "bar",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_and_not_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[m\x1b[34mfoo\x1b[m \x1b[34mbar\x1b[m baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[32mfoo\x1b[m only\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[m\x1b[34mbar\x1b[m only\n",
        )
    );
}

#[test]
fn gp06_overlap_longest() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-e",
            "foo",
            "-e",
            "foo mmap",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_overlap_longest");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mfile\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo mmap\x1b[m bar"
    );
}

#[test]
fn gp06_zero_width_first_no_highlight() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-e",
            "",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_zero_width_first_no_highlight");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo bar baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo only\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mbar only\n",
        )
    );
}

#[test]
fn gp06_zero_width_after_longer() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-e",
            "",
            "-e",
            "foo",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_zero_width_after_longer");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m bar baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m only\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mbar only\n",
        )
    );
}

#[test]
fn gp06_invert_and_highlight() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-v",
            "-e",
            "foo",
            "--and",
            "-e",
            "bar",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_invert_and_highlight");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m only\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mbar\x1b[m only\n",
        )
    );
}

#[test]
fn gp06_invert_not_highlight() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-v",
            "--not",
            "-e",
            "only",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_invert_not_highlight");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mfoo \x1b[1;31monly\x1b[m\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[mbar \x1b[1;31monly\x1b[m\n",
        )
    );
}

#[test]
fn gp06_function_slot_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.function", "yellow");
    gp06_cfg(&repo, "color.grep.matchSelected", "green");
    gp06_cfg(&repo, "color.grep.matchContext", "blue");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-p",
            "-C3",
            "-e",
            "int",
            "--and",
            "-e",
            "Hello",
            "hello.c",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_function_slot_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mhello.c\x1b[m\x1b[36m-\x1b[m\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m=\x1b[m\x1b[33m\x1b[m\x1b[34mint\x1b[m\x1b[33m main(\x1b[m\x1b[34mint\x1b[m\x1b[33m argc, const char **argv)\x1b[m\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m-\x1b[m{\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m:\x1b[m\tpr\x1b[32mint\x1b[mf(\"\x1b[32mHello\x1b[m world.\\n\");\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m-\x1b[m\treturn 0;\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m-\x1b[m\t/* char ?? */\n",
            "\x1b[35mhello.c\x1b[m\x1b[36m-\x1b[m}\n",
        )
    );
}

#[test]
fn gp06_function_slot_plain() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.function", "yellow");
    let out = run_libra_command(
        &["--color=always", "grep", "-p", "return", "hello.c"],
        &repo,
    );
    assert_cli_success(&out, "gp06_function_slot_plain");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "\x1b[35mhello.c\x1b[m\x1b[36m=\x1b[m\x1b[33mint main(int argc, const char **argv)\x1b[m"
    );
}

#[test]
fn gp06_bool_yes_accepted() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep", "yes");
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_bool_yes_accepted");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo bar baz\nand.txt:foo only\n"
    );
}

#[test]
fn gp06_bool_numeric_accepted() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep", "2");
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_bool_numeric_accepted");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo bar baz\nand.txt:foo only\n"
    );
}

#[test]
fn gp06_bool_off_accepted() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.ui", "off");
    let out = run_libra_command(&["grep", "-e", "foo", "--", "and.txt"], &repo);
    assert_cli_success(&out, "gp06_bool_off_accepted");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "and.txt:foo bar baz\nand.txt:foo only\n"
    );
}

#[test]
fn gp06_and_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp06_cfg(&repo, "color.grep.matchSelected", "green");
    gp06_cfg(&repo, "color.grep.matchContext", "blue");
    let out = run_libra_command(
        &[
            "--color=always",
            "grep",
            "-C1",
            "-e",
            "foo",
            "--and",
            "-e",
            "bar",
            "--",
            "and.txt",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp06_and_context");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        concat!(
            "\x1b[35mand.txt\x1b[m\x1b[36m:\x1b[m\x1b[32mfoo\x1b[m \x1b[32mbar\x1b[m baz\n",
            "\x1b[35mand.txt\x1b[m\x1b[36m-\x1b[m\x1b[34mfoo\x1b[m only\n",
        )
    );
}

grep_refusal_gates!(
    U128 gp06_bad_slot_value__msg,
         gp06_bad_slot_value__code,
         gp06_bad_slot_value__exit,
         gp06_bad_slot_value__stdout,
         gp06_bad_slot_value__json,
         gp06_bad_slot_value__machine_lines,
         gp06_bad_slot_value__machine_json;
    code = "LBR-CLI-002",
    category = "cli",
    msg = "invalid color value 'bogus' for 'color.grep.match'",
    argv = &["grep", "-e", "foo", "--", "and.txt"],
    env = &[],
    setup = gp06_setup_bad_slot_value
);

grep_refusal_gates!(
    U gp06_bad_color_bool__msg,
    gp06_bad_color_bool__code,
    gp06_bad_color_bool__exit,
    gp06_bad_color_bool__stdout,
    gp06_bad_color_bool__json,
    gp06_bad_color_bool__machine_lines,
    gp06_bad_color_bool__machine_json;
    code = "LBR-CLI-002",
    category = "cli",
    msg = "bad boolean config value 'bogus' for 'color.grep'",
    argv = &["grep", "-e", "foo", "--", "and.txt"],
    env = &[],
    setup = gp06_setup_bad_color_bool
);

#[test]
fn grep_config_invalid_extended_regexp_bool_fails_closed() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "hello world\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(&run_libra_command(&["commit", "-m", "init"], p), "commit");
    assert_cli_success(
        &run_libra_command(&["config", "grep.extendedRegexp", "notabool"], p),
        "set bad bool",
    );

    let out = run_libra_command(&["grep", "hello"], p);
    assert!(
        !out.status.success(),
        "malformed grep.extendedRegexp must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("bad boolean config value 'notabool' for 'grep.extendedRegexp'"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 in stderr: {stderr}"
    );
}

#[test]
fn grep_config_corrupt_store_propagates_read_error() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "hello world\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(&run_libra_command(&["commit", "-m", "init"], p), "commit");

    // First initialize a valid global config store via CLI so `config-format.json`
    // and the active backend's authoritative database file are created cleanly.
    let bad_home = tempfile::tempdir().unwrap();
    let cfg_dir = bad_home.path().join(".libra");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let global_db_path = cfg_dir.join("config.db");
    let env = [
        ("HOME", bad_home.path().to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db_path.to_str().unwrap()),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["config", "--global", "user.testkey", "ok"], p, &env),
        "init valid global config store",
    );

    // Corrupt ONLY the authoritative config database file (leaving
    // `config-format.json` intact) so the failure occurs inside the active
    // backend's config read for `grep.patternType` rather than format-file JSON parsing.
    let redb_path = cfg_dir.join("config.redb");
    if redb_path.exists() {
        std::fs::write(&redb_path, b"not-a-valid-redb-db").unwrap();
    } else {
        assert!(
            global_db_path.exists(),
            "expected global config store DB at {} or {}",
            redb_path.display(),
            global_db_path.display()
        );
        std::fs::write(&global_db_path, b"not-a-valid-sqlite-db").unwrap();
    }

    let out = run_libra_command_with_env(&["grep", "hello"], p, &env);
    assert!(
        !out.status.success(),
        "corrupt global config store must propagate error instead of falling back; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read config 'grep.patternType'"),
        "expected grep.patternType read failure in stderr: {stderr}"
    );
    assert!(
        stderr.contains("LBR-IO-001"),
        "expected LBR-IO-001 in stderr: {stderr}"
    );
}

const GP07_ALL_FILE_LINES: &str = concat!(
    "file:foo mmap bar\n",
    "file:foo_mmap bar\n",
    "file:foo_mmap bar mmap\n",
    "file:foo mmap bar_mmap\n",
    "file:foo_mmap bar mmap baz\n",
);

#[test]
fn gp07_negative_long() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--max-count", "-1", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp07_negative_long");
    assert_eq!(out.stdout, GP07_ALL_FILE_LINES.as_bytes());
}

#[test]
fn gp07_negative_equals() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--max-count=-1", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp07_negative_equals");
    assert_eq!(out.stdout, GP07_ALL_FILE_LINES.as_bytes());
}

#[test]
fn gp07_negative_short() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "-m", "-1", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp07_negative_short");
    assert_eq!(out.stdout, GP07_ALL_FILE_LINES.as_bytes());
}

#[test]
fn gp07_positive_limit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--max-count", "3", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "gp07_positive_limit");
    assert_eq!(
        out.stdout,
        b"file:foo mmap bar\nfile:foo_mmap bar\nfile:foo_mmap bar mmap\n"
    );
}

#[test]
fn gp07_context_after_limit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-count",
            "1",
            "--context",
            "1",
            "foo_mmap",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp07_context_after_limit");
    assert_eq!(
        out.stdout,
        b"file-foo mmap bar\nfile:foo_mmap bar\nfile-foo_mmap bar mmap\n"
    );
}

#[test]
fn gp07_after_context_shows_later_matches() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "-A3", "--max-count", "1", "foo_mmap", "--", "file"],
        &repo,
    );
    assert_cli_success(&out, "gp07_after_context_shows_later_matches");
    assert_eq!(
        out.stdout,
        concat!(
            "file:foo_mmap bar\n",
            "file-foo_mmap bar mmap\n",
            "file-foo mmap bar_mmap\n",
            "file-foo_mmap bar mmap baz\n",
        )
        .as_bytes()
    );
}

#[test]
fn gp07_multi_file_context() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-count",
            "1",
            "-A1",
            "-e",
            "o",
            "--",
            "hello.*",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp07_multi_file_context");
    assert_eq!(
        out.stdout,
        concat!(
            "hello.c:#include <stdio.h>\n",
            "hello.c-\n",
            "--\n",
            "hello.ps1:# No-op.\n",
            "hello.ps1-function dummy() {}\n",
        )
        .as_bytes()
    );
}

#[test]
fn gp07_zero_limit_exit() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--max-count", "0", "mmap", "--", "file"], &repo);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected exit code 1 for --max-count 0; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

// =========================================================================
// GP-08: --max-depth aliases (--recursive/--no-recursive) and wildcard pathspecs
// =========================================================================

fn gp08_add_bracket_dir_files(repo: &Path) {
    fs::create_dir_all(repo.join("d[1]/x")).expect("create d[1]/x");
    fs::write(repo.join("d[1]/v"), "vvv\n").expect("write d[1]/v");
    fs::write(repo.join("d[1]/x/v"), "vvv\n").expect("write d[1]/x/v");
    let add = run_libra_command(&["add", ":(literal)d[1]/v", ":(literal)d[1]/x/v"], repo);
    assert_cli_success(&add, "libra add d[1] files");
}

#[test]
fn gp08_recursive() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--recursive", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "gp08_recursive");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\nv:1:vvv\n");
}

#[test]
fn gp08_no_recursive() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(&["grep", "--no-recursive", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "gp08_no_recursive");
    assert_eq!(out.stdout, b"v:1:vvv\n");
}

#[test]
fn gp08_recursive_after_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--max-depth", "0", "--recursive", "-n", "-e", "vvv"],
        &repo,
    );
    assert_cli_success(&out, "gp08_recursive_after_depth");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\nv:1:vvv\n");
}

#[test]
fn gp08_depth_after_recursive() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--recursive", "--max-depth", "0", "-n", "-e", "vvv"],
        &repo,
    );
    assert_cli_success(&out, "gp08_depth_after_recursive");
    assert_eq!(out.stdout, b"v:1:vvv\n");
}

#[test]
fn gp08_wildcard_ignores_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--max-depth", "0", "-n", "-e", "vvv", "--", "*"],
        &repo,
    );
    assert_cli_success(&out, "gp08_wildcard_ignores_depth");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\nv:1:vvv\n");
}

#[test]
fn gp08_dir_wildcard_ignores_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &["grep", "--max-depth", "0", "-n", "-e", "vvv", "--", "t/*"],
        &repo,
    );
    assert_cli_success(&out, "gp08_dir_wildcard_ignores_depth");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\n");
}

#[test]
fn gp08_depth_dot_and_dir() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            ".",
            "t",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_depth_dot_and_dir");
    assert_eq!(out.stdout, b"t/v:1:vvv\nv:1:vvv\n");
}

#[test]
fn gp08_no_recursive_rev() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--no-recursive",
            "-n",
            "-e",
            "vvv",
            "HEAD",
            "--",
            "t",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_no_recursive_rev");
    assert_eq!(out.stdout, b"HEAD:t/v:1:vvv\n");
}

#[test]
fn gp08_mixed_literal_and_wildcard() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            "t",
            "v*",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_mixed_literal_and_wildcard");
    assert_eq!(out.stdout, b"t/v:1:vvv\nv:1:vvv\n");
}

#[test]
fn gp08_exclude_wildcard_keeps_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    let out = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            ":(exclude)t/a/*",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_exclude_wildcard_keeps_depth");
    assert_eq!(out.stdout, b"v:1:vvv\n");
}

#[test]
fn gp08_literal_metachar_keeps_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp08_add_bracket_dir_files(&repo);
    let out = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            ":(literal)d[1]",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_literal_metachar_keeps_depth");
    assert_eq!(out.stdout, b"d[1]/v:1:vvv\n");
}

#[test]
fn gp08_global_literal_keeps_depth() {
    let root = tempdir().unwrap();
    let repo = grep_fx(root.path());
    gp08_add_bracket_dir_files(&repo);
    let out = run_libra_command(
        &[
            "--literal-pathspecs",
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            "d[1]",
        ],
        &repo,
    );
    assert_cli_success(&out, "gp08_global_literal_keeps_depth");
    assert_eq!(out.stdout, b"d[1]/v:1:vvv\n");
}

// =========================================================================
// GP-09 -> REL-GR-02 (GR-02/GR-29/GR-26): -O / --open-files-in-pager
// Non-worktree modes fail with LBR-CLI-002 / exit 128; worktree and --no-index
// dispatch matched paths to the resolved pager (superseding the GP-09
// LBR-UNSUPPORTED-001 stub).
// =========================================================================

grep_refusal_gates!(
    U128 gp09_cached__msg, gp09_cached__code, gp09_cached__exit,
      gp09_cached__stdout, gp09_cached__json, gp09_cached__machine_lines,
      gp09_cached__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--open-files-in-pager only works on the worktree",
    argv = &["grep", "--cached", "-O", "mmap"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp09_rev__msg, gp09_rev__code, gp09_rev__exit,
      gp09_rev__stdout, gp09_rev__json, gp09_rev__machine_lines,
      gp09_rev__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--open-files-in-pager only works on the worktree",
    argv = &["grep", "-O", "mmap", "HEAD"],
    env = &[],
    setup = gp_noop_setup
);

grep_refusal_gates!(
    U128 gp09_tree__msg, gp09_tree__code, gp09_tree__exit,
      gp09_tree__stdout, gp09_tree__json, gp09_tree__machine_lines,
      gp09_tree__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--open-files-in-pager only works on the worktree",
    argv = &["grep", "--tree", "HEAD", "-O", "mmap"],
    env = &[],
    setup = gp_noop_setup
);

// =========================================================================
// GP-10 / GAW-01: gitlink entries and --recurse-submodules (ADR-GP-11 -> #535)
// =========================================================================

fn gp10_setup_fxs(repo: &Path) {
    let upd = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,1111111111111111111111111111111111111111,sm",
        ],
        repo,
    );
    assert_cli_success(&upd, "update-index add gitlink sm");
    let commit = run_libra_command(&["commit", "-m", "sm"], repo);
    assert_cli_success(&commit, "commit gitlink sm");
    fs::create_dir_all(repo.join("sm")).expect("create sm dir");
    fs::write(repo.join("sm/inner"), "text\n").expect("write sm/inner");
}

fn gp10_setup_fxs_populated(repo: &Path) {
    let sm = repo.join("sm");
    fs::create_dir_all(&sm).expect("create sm dir");
    super::init_repo_via_cli(&sm);
    super::configure_identity_via_cli(&sm);
    fs::write(sm.join("inner"), "text\n").expect("write sm/inner");
    assert_cli_success(&run_libra_command(&["add", "inner"], &sm), "add sm/inner");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init sm", "--no-verify"], &sm),
        "commit sm",
    );
    let sm_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sm).stdout)
        .trim()
        .to_string();
    let cacheinfo = format!("160000,{sm_oid},sm");
    let upd = run_libra_command(&["update-index", "--add", "--cacheinfo", &cacheinfo], repo);
    assert_cli_success(&upd, "update-index add populated gitlink sm");
    let commit = run_libra_command(&["commit", "-m", "sm", "--no-verify"], repo);
    assert_cli_success(&commit, "commit gitlink sm");
}

#[test]
fn gp10_worktree_skip_stdout() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "text"], &repo);
    assert_cli_success(&out, "grep text");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_worktree_skip_stderr() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "text"], &repo);
    assert_cli_success(&out, "grep text");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn gp10_cached_skip() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "--cached", "text"], &repo);
    assert_cli_success(&out, "grep --cached text");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_rev_skip() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "text", "HEAD"], &repo);
    assert_cli_success(&out, "grep text HEAD");
    assert_eq!(out.stdout, b"HEAD:text.txt:text\n");
}

#[test]
fn gp10_recurse_unpopulated() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "--recurse-submodules", "text"], &repo);
    assert_cli_success(&out, "grep --recurse-submodules text");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_recurse_no_index_ignored() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "--no-index",
            "-e",
            "text",
            "--",
            "text.txt",
        ],
        &repo,
    );
    assert_cli_success(
        &out,
        "grep --recurse-submodules --no-index -e text -- text.txt",
    );
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_last_flag_wins() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs_populated(&repo);
    let out = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "--no-recurse-submodules",
            "text",
        ],
        &repo,
    );
    assert_cli_success(
        &out,
        "grep --recurse-submodules --no-recurse-submodules text",
    );
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_rev_skip_stderr() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "text", "HEAD"], &repo);
    assert_cli_success(&out, "grep text HEAD");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn gp10_tree_skip() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "--tree", "HEAD", "text"], &repo);
    assert_cli_success(&out, "grep --tree HEAD text");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_tree_skip_stderr() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs(&repo);
    let out = run_libra_command(&["grep", "--tree", "HEAD", "text"], &repo);
    assert_cli_success(&out, "grep --tree HEAD text");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn gp10_populated_out_of_scope() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs_populated(&repo);
    let out = run_libra_command(
        &["grep", "--recurse-submodules", "text", "--", "text.txt"],
        &repo,
    );
    assert_cli_success(&out, "grep --recurse-submodules text -- text.txt");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

#[test]
fn gp10_populated_excluded() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs_populated(&repo);
    let out = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "text",
            "--",
            ".",
            ":(exclude)sm",
        ],
        &repo,
    );
    assert_cli_success(&out, "grep --recurse-submodules text -- . :(exclude)sm");
    assert_eq!(out.stdout, b"text.txt:text\n");
}

grep_refusal_gates!(
    U gp10_untracked__msg, gp10_untracked__code, gp10_untracked__exit,
      gp10_untracked__stdout, gp10_untracked__json, gp10_untracked__machine_lines,
      gp10_untracked__machine_json;
    code = "LBR-CLI-002", category = "cli",
    msg = "--untracked not supported with --recurse-submodules",
    argv = &["grep", "--recurse-submodules", "--untracked", "text"],
    env = &[],
    setup = gp10_setup_fxs
);

#[test]
fn gp10_populated_searches_worktree_cached_rev_tree_and_pathspecs() {
    let root = tempdir().expect("tempdir");
    let repo = grep_fx(root.path());
    gp10_setup_fxs_populated(&repo);

    // Worktree search includes populated submodule `sm/inner`.
    let wt = run_libra_command(&["grep", "--recurse-submodules", "text"], &repo);
    assert_cli_success(&wt, "grep --recurse-submodules text");
    assert_eq!(wt.stdout, b"sm/inner:text\ntext.txt:text\n");

    // `--cached` search includes populated submodule `sm/inner`.
    let cached = run_libra_command(&["grep", "--recurse-submodules", "--cached", "text"], &repo);
    assert_cli_success(&cached, "grep --recurse-submodules --cached text");
    assert_eq!(cached.stdout, b"sm/inner:text\ntext.txt:text\n");

    // Positional `<rev>` search prefixes with `HEAD:sm/inner`.
    let rev = run_libra_command(&["grep", "--recurse-submodules", "text", "HEAD"], &repo);
    assert_cli_success(&rev, "grep --recurse-submodules text HEAD");
    assert_eq!(rev.stdout, b"HEAD:sm/inner:text\nHEAD:text.txt:text\n");

    // `--tree HEAD` search includes `sm/inner`.
    let tree = run_libra_command(
        &["grep", "--recurse-submodules", "--tree", "HEAD", "text"],
        &repo,
    );
    assert_cli_success(&tree, "grep --recurse-submodules --tree HEAD text");
    assert_eq!(tree.stdout, b"sm/inner:text\ntext.txt:text\n");

    // Explicit pathspecs targeting inside the submodule (`sm/inner` and `sm/*`).
    let inner = run_libra_command(
        &["grep", "--recurse-submodules", "text", "--", "sm/inner"],
        &repo,
    );
    assert_cli_success(&inner, "grep --recurse-submodules text -- sm/inner");
    assert_eq!(inner.stdout, b"sm/inner:text\n");

    let glob = run_libra_command(
        &["grep", "--recurse-submodules", "text", "--", "sm/*"],
        &repo,
    );
    assert_cli_success(&glob, "grep --recurse-submodules text -- sm/*");
    assert_eq!(glob.stdout, b"sm/inner:text\n");
}

#[test]
fn lf08c_icase_max_depth() {
    let repo = tempdir().expect("create lf08c grep tempdir");
    let root = repo.path();
    super::init_repo_via_cli(root);
    super::configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo/Sub/Deep")).expect("mkdir fOo/Sub/Deep");
    fs::create_dir_all(root.join("foo/Sub/Deep")).expect("mkdir foo/Sub/Deep");
    for rel in [
        "fOo/top.txt",
        "fOo/Sub/lvl0.txt",
        "fOo/Sub/Deep/lvl1.txt",
        "foo/top.txt",
        "foo/Sub/lvl0.txt",
        "foo/Sub/Deep/lvl1.txt",
    ] {
        fs::write(root.join(rel), "needle\n").expect("write fixture file");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    let sub = root.join("fOo");
    let deep_sub = root.join("fOo/Sub");

    // 1. --max-depth 0 from fOo with :(icase)sub matches only fOo/Sub/lvl0.txt.
    let d0 = run_libra_command(
        &["grep", "--max-depth", "0", "needle", "--", ":(icase)sub"],
        &sub,
    );
    assert_cli_success(&d0, "grep --max-depth 0 :(icase)sub from fOo");
    let d0_lines: Vec<&str> = std::str::from_utf8(&d0.stdout)
        .expect("utf8 d0")
        .lines()
        .collect();
    assert_eq!(d0_lines, vec!["Sub/lvl0.txt:needle"]);

    // 2. --max-depth 1 from fOo with :(icase)sub includes Sub/Deep/lvl1.txt, excludes foo/*.
    let d1 = run_libra_command(
        &["grep", "--max-depth", "1", "needle", "--", ":(icase)sub"],
        &sub,
    );
    assert_cli_success(&d1, "grep --max-depth 1 :(icase)sub from fOo");
    let mut d1_lines: Vec<&str> = std::str::from_utf8(&d1.stdout)
        .expect("utf8 d1")
        .lines()
        .collect();
    d1_lines.sort();
    assert_eq!(
        d1_lines,
        vec!["Sub/Deep/lvl1.txt:needle", "Sub/lvl0.txt:needle"]
    );

    // 3. :(icase,top)foo/sub with --max-depth 0 matches both casings at depth 0 only.
    let top = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "needle",
            "--",
            ":(icase,top)foo/sub",
        ],
        &sub,
    );
    assert_cli_success(&top, "grep --max-depth 0 :(icase,top)foo/sub");
    let mut top_lines: Vec<&str> = std::str::from_utf8(&top.stdout)
        .expect("utf8 top")
        .lines()
        .collect();
    top_lines.sort();
    assert_eq!(
        top_lines,
        vec!["../foo/Sub/lvl0.txt:needle", "Sub/lvl0.txt:needle"]
    );

    // 4. Partial parent pop :(icase)../sub from fOo/Sub keeps literal fOo prefix.
    let pop = run_libra_command(
        &["grep", "--max-depth", "0", "needle", "--", ":(icase)../sub"],
        &deep_sub,
    );
    assert_cli_success(&pop, "grep --max-depth 0 :(icase)../sub from fOo/Sub");
    let pop_lines: Vec<&str> = std::str::from_utf8(&pop.stdout)
        .expect("utf8 pop")
        .lines()
        .collect();
    assert_eq!(pop_lines, vec!["lvl0.txt:needle"]);
}

// =========================================================================
// plan-20261117-grep Phase 1 VER gates (GR-00, GR-01, GR-02, GR-29, GR-26,
// GR-03, GR-21, GR-27)
// =========================================================================

#[cfg(unix)]
fn gr_write_exec_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create script parent dir");
    }
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn gr_isolated_home_env(home_root: &Path) -> Vec<(&'static str, String)> {
    let config_home = home_root.join(".config");
    let libra_home = home_root.join(".libra");
    fs::create_dir_all(&config_home).expect("create isolated config_home");
    fs::create_dir_all(&libra_home).expect("create isolated libra_home");
    vec![
        ("HOME", home_root.display().to_string()),
        ("USERPROFILE", home_root.display().to_string()),
        ("XDG_CONFIG_HOME", config_home.display().to_string()),
        (
            "LIBRA_CONFIG_GLOBAL_DB",
            libra_home.join("config.db").display().to_string(),
        ),
        (
            "LIBRA_CONFIG_SYSTEM_DB",
            libra_home.join("system-config.db").display().to_string(),
        ),
    ]
}

fn gr_run_with_isolated_env(
    args: &[&str],
    cwd: &Path,
    home_root: &Path,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let owned = gr_isolated_home_env(home_root);
    let mut env_refs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    env_refs.extend_from_slice(extra);
    run_libra_command_with_env(args, cwd, &env_refs)
}

#[test]
fn positional_rev_and_prefix() {
    // Fixture F00: commit C1 (a.txt, sub/b.txt, file) + lightweight tag v1,
    // then C2 updating a.txt to "hello three\n".
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("sub")).expect("mkdir sub");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a.txt"), "hello one\n").expect("write a.txt");
    fs::write(repo.join("sub/b.txt"), "hello two\nbye\n").expect("write sub/b.txt");
    fs::write(
        repo.join("file"),
        "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
    )
    .expect("write file");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit C1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], &repo), "tag v1");

    fs::write(repo.join("a.txt"), "hello three\n").expect("update a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit C2",
    );

    // AC1: `libra grep hello v1` searches v1 with `v1:` prefix (worktree C2 text absent).
    let out = run_libra_command(&["grep", "hello", "v1"], &repo);
    assert_cli_success(&out, "GR-00 AC1");
    assert_eq!(out.stdout, b"v1:a.txt:hello one\nv1:sub/b.txt:hello two\n");

    // AC2 (reconciled with shipped GP-01 ADR-GP-02): `--tree v1 hello` searches the same
    // commit tree without the `<rev>:` prefix, preserving Libra's unprefixed `--tree` contract.
    let out = run_libra_command(&["grep", "--tree", "v1", "hello"], &repo);
    assert_cli_success(&out, "GR-00 AC2");
    assert_eq!(out.stdout, b"a.txt:hello one\nsub/b.txt:hello two\n");

    // AC3: `-n --column --invert-match -w -e baz HEAD -- file` orders `<rev>:<path>:<line>:<col>:`.
    let out = run_libra_command(
        &[
            "grep",
            "-n",
            "--column",
            "--invert-match",
            "-w",
            "-e",
            "baz",
            "HEAD",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-00 AC3");
    assert_eq!(
        out.stdout,
        b"HEAD:file:1:1:foo mmap bar\nHEAD:file:2:1:foo_mmap bar\nHEAD:file:3:1:foo_mmap bar mmap\nHEAD:file:4:1:foo mmap bar_mmap\n"
    );

    // AC4: `-n -e mmap HEAD -- file`.
    let out = run_libra_command(&["grep", "-n", "-e", "mmap", "HEAD", "--", "file"], &repo);
    assert_cli_success(&out, "GR-00 AC4");
    assert_eq!(
        out.stdout,
        b"HEAD:file:1:foo mmap bar\nHEAD:file:2:foo_mmap bar\nHEAD:file:3:foo_mmap bar mmap\nHEAD:file:4:foo mmap bar_mmap\nHEAD:file:5:foo_mmap bar mmap baz\n"
    );

    // AC5: worktree `-e mmap -- file` keeps bare `<path>:` prefix.
    let out = run_libra_command(&["grep", "-e", "mmap", "--", "file"], &repo);
    assert_cli_success(&out, "GR-00 AC5");
    assert_eq!(
        out.stdout,
        b"file:foo mmap bar\nfile:foo_mmap bar\nfile:foo_mmap bar mmap\nfile:foo mmap bar_mmap\nfile:foo_mmap bar mmap baz\n"
    );

    // AC6: `-e mmap HEAD` treats `HEAD` as revision with `HEAD:` prefix.
    let out = run_libra_command(&["grep", "-e", "mmap", "HEAD"], &repo);
    assert_cli_success(&out, "GR-00 AC6");
    assert_eq!(
        out.stdout,
        b"HEAD:file:foo mmap bar\nHEAD:file:foo_mmap bar\nHEAD:file:foo_mmap bar mmap\nHEAD:file:foo mmap bar_mmap\nHEAD:file:foo_mmap bar mmap baz\n"
    );

    // AC7: multiple positional revisions preserve order and per-rev prefix.
    let out = run_libra_command(&["grep", "hello", "v1", "HEAD"], &repo);
    assert_cli_success(&out, "GR-00 AC7");
    assert_eq!(
        out.stdout,
        b"v1:a.txt:hello one\nv1:sub/b.txt:hello two\nHEAD:a.txt:hello three\nHEAD:sub/b.txt:hello two\n"
    );

    // AC8: `--column --invert-match -w -e baz HEAD -- file`.
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "--invert-match",
            "-w",
            "-e",
            "baz",
            "HEAD",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-00 AC8");
    assert_eq!(
        out.stdout,
        b"HEAD:file:1:foo mmap bar\nHEAD:file:1:foo_mmap bar\nHEAD:file:1:foo_mmap bar mmap\nHEAD:file:1:foo mmap bar_mmap\n"
    );
}

#[test]
fn cached_excludes_intent_to_add() {
    // Fixture F01 (#918): committed file1/file2, intent-to-add `intend-to-add`, staged `s.txt`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("file1"), "one\n").expect("write file1");
    fs::write(repo.join("file2"), "two\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], &repo),
        "add initial",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit initial",
    );

    fs::write(repo.join("intend-to-add"), "intend to add this\n").expect("write intend-to-add");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "intend-to-add"], &repo),
        "add -N intend-to-add",
    );

    fs::write(repo.join("s.txt"), "one\n").expect("write s.txt");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], &repo), "add s.txt");

    // AC1: `libra grep -L --cached one` lists only `file2` (excludes `intend-to-add`).
    let out = run_libra_command(&["grep", "-L", "--cached", "one"], &repo);
    assert_cli_success(&out, "GR-01 AC1");
    assert_eq!(out.stdout, b"file2\n");

    // AC2: worktree `libra grep intend` still searches on-disk `intend-to-add`.
    let out = run_libra_command(&["grep", "intend"], &repo);
    assert_cli_success(&out, "GR-01 AC2");
    assert_eq!(out.stdout, b"intend-to-add:intend to add this\n");

    // AC3: `libra grep -L --cached nonexistent_string` equals tracked staged files minus i-t-a.
    let out = run_libra_command(&["grep", "-L", "--cached", "nonexistent_string"], &repo);
    assert_cli_success(&out, "GR-01 AC3");
    assert_eq!(out.stdout, b"file1\nfile2\ns.txt\n");

    // AC4: `--cached one` matches committed `file1` and staged non-i-t-a `s.txt`.
    let out = run_libra_command(&["grep", "--cached", "one"], &repo);
    assert_cli_success(&out, "GR-01 AC4");
    assert_eq!(out.stdout, b"file1:one\ns.txt:one\n");

    // AC5: `--untracked intend` still searches `intend-to-add`.
    let out = run_libra_command(&["grep", "--untracked", "intend"], &repo);
    assert_cli_success(&out, "GR-01 AC5");
    assert_eq!(out.stdout, b"intend-to-add:intend to add this\n");

    // AC6: `--cached intend` does not read i-t-a worktree content (exit 1, empty stdout).
    let out = run_libra_command(&["grep", "--cached", "intend"], &repo);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn open_files_in_pager() {
    // Fixture F02: external temp root T with stub T/bin/rec, repo R, non-repo T/n, and repo R2.
    let t = tempdir().expect("tempdir T");
    let home = t.path().join("home");
    let args_file = t.path().join("args");
    let rec = t.path().join("bin/rec");
    gr_write_exec_script(
        &rec,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            args_file.display()
        ),
    );

    let r = t.path().join("repo");
    fs::create_dir_all(r.join("sub")).expect("mkdir R/sub");
    super::init_repo_via_cli(&r);
    super::configure_identity_via_cli(&r);
    fs::write(r.join("a.txt"), "hit\n").expect("write a.txt");
    fs::write(r.join("sub/s.txt"), "hit\n").expect("write sub/s.txt");
    fs::write(r.join("none.txt"), "nothing\n").expect("write none.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &r), "add R");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &r),
        "commit R",
    );

    let non_repo = t.path().join("n");
    fs::create_dir_all(non_repo.join("sub")).expect("mkdir T/n/sub");
    fs::write(non_repo.join("x.txt"), "hit\n").expect("write x.txt");
    fs::write(non_repo.join("sub/y.txt"), "hit\n").expect("write sub/y.txt");

    let r2 = t.path().join("repo2");
    fs::create_dir_all(&r2).expect("mkdir R2");
    super::init_repo_via_cli(&r2);
    super::configure_identity_via_cli(&r2);
    for special in [
        "sp ace.txt",
        "q\"uote.txt",
        "$(touch PWNED).txt",
        "semi;colon.txt",
        "-lead.txt",
    ] {
        fs::write(r2.join(special), "hit\n").expect("write special file");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &r2), "add R2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &r2),
        "commit R2",
    );

    // AC1 & AC3: `--open-files-in-pager=<pager> hit` passes matched paths and leaves stdout empty.
    let _ = fs::remove_file(&args_file);
    let long_flag = format!("--open-files-in-pager={}", rec.display());
    let out = gr_run_with_isolated_env(&["grep", &long_flag, "hit"], &r, &home, &[]);
    assert_cli_success(&out, "GR-02 AC1");
    assert!(out.stdout.is_empty(), "GR-02 AC3: expected empty stdout");
    assert_eq!(
        fs::read(&args_file).expect("read T/args AC1"),
        b"a.txt\nsub/s.txt\n"
    );

    // AC2: `-O<cmd> hit` (attached value) passes matched paths.
    let _ = fs::remove_file(&args_file);
    let short_flag = format!("-O{}", rec.display());
    let out = gr_run_with_isolated_env(&["grep", &short_flag, "hit"], &r, &home, &[]);
    assert_cli_success(&out, "GR-02 AC2");
    assert_eq!(
        fs::read(&args_file).expect("read T/args AC2"),
        b"a.txt\nsub/s.txt\n"
    );

    // AC4: `-O<cmd> --no-index hit` in non-repo directory T/n.
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(
        &["grep", &short_flag, "--no-index", "hit"],
        &non_repo,
        &home,
        &[],
    );
    assert_cli_success(&out, "GR-02 AC4");
    assert_eq!(
        fs::read(&args_file).expect("read T/args AC4"),
        b"sub/y.txt\nx.txt\n"
    );

    // AC5 & AC6: no match does not launch pager and exits 1.
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(&["grep", &short_flag, "zzz"], &r, &home, &[]);
    assert_eq!(out.status.code(), Some(1), "GR-02 AC6");
    assert!(!args_file.exists(), "GR-02 AC5: pager must not be launched");

    // AC7: pager string is evaluated by shell (supports args and redirection).
    let _ = fs::remove_file(&args_file);
    let shell_pager = format!("-Oprintf \"<%s>\\n\" > {}", args_file.display());
    let out = gr_run_with_isolated_env(&["grep", &shell_pager, "hit"], &r, &home, &[]);
    assert_cli_success(&out, "GR-02 AC7");
    assert_eq!(
        fs::read(&args_file).expect("read T/args AC7"),
        b"<a.txt>\n<sub/s.txt>\n"
    );

    // AC8: special filenames are passed verbatim as separate positional args (no injection/split).
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(&["grep", &short_flag, "hit"], &r2, &home, &[]);
    assert_cli_success(&out, "GR-02 AC8");
    assert_eq!(
        fs::read(&args_file).expect("read T/args AC8"),
        b"$(touch PWNED).txt\n-lead.txt\nq\"uote.txt\nsemi;colon.txt\nsp ace.txt\n"
    );
    assert!(
        !r2.join("PWNED").exists(),
        "command substitution in filename must never execute"
    );
}

#[cfg(unix)]
#[test]
fn open_files_in_pager_priority() {
    // Fixture F29: executable stubs gp, cp, pp, less under T/bin, repo R, non-repo T/n.
    let t = tempdir().expect("tempdir T");
    let home = t.path().join("home");
    let bin_dir = t.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir T/bin");
    for name in ["gp", "cp", "pp", "less"] {
        let out_path = t.path().join(format!("{name}.out"));
        gr_write_exec_script(
            &bin_dir.join(name),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"{name}\" \"$@\" > \"{}\"\n",
                out_path.display()
            ),
        );
    }

    let r = t.path().join("repo");
    fs::create_dir_all(r.join("sub")).expect("mkdir R/sub");
    super::init_repo_via_cli(&r);
    super::configure_identity_via_cli(&r);
    fs::write(r.join("a.txt"), "hit\n").expect("write a.txt");
    fs::write(r.join("sub/s.txt"), "hit\n").expect("write sub/s.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &r), "add R");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &r),
        "commit R",
    );

    let non_repo = t.path().join("n");
    fs::create_dir_all(non_repo.join("sub")).expect("mkdir T/n/sub");
    fs::write(non_repo.join("x.txt"), "hit\n").expect("write x.txt");
    fs::write(non_repo.join("sub/y.txt"), "hit\n").expect("write sub/y.txt");

    let clear_outs = || {
        for name in ["gp", "cp", "pp", "less"] {
            let _ = fs::remove_file(t.path().join(format!("{name}.out")));
        }
    };
    let custom_path = format!("{}:/usr/bin:/bin", bin_dir.display());

    // Configure `core.pager = cp` in repo R.
    assert_cli_success(
        &gr_run_with_isolated_env(&["config", "set", "core.pager", "cp"], &r, &home, &[]),
        "config set core.pager cp",
    );

    // AC1: GIT_PAGER wins over core.pager and PAGER.
    clear_outs();
    let out = gr_run_with_isolated_env(
        &["grep", "-O", "hit"],
        &r,
        &home,
        &[("PATH", &custom_path), ("GIT_PAGER", "gp"), ("PAGER", "pp")],
    );
    assert_cli_success(&out, "GR-29 AC1");
    assert_eq!(
        fs::read_to_string(t.path().join("gp.out")).expect("read gp.out"),
        "gp\na.txt\nsub/s.txt\n"
    );
    assert!(!t.path().join("cp.out").exists());
    assert!(!t.path().join("pp.out").exists());
    assert!(!t.path().join("less.out").exists());

    // AC2: Without GIT_PAGER, core.pager wins over PAGER.
    clear_outs();
    let out = gr_run_with_isolated_env(
        &["grep", "-O", "hit"],
        &r,
        &home,
        &[("PATH", &custom_path), ("PAGER", "pp")],
    );
    assert_cli_success(&out, "GR-29 AC2");
    assert_eq!(
        fs::read_to_string(t.path().join("cp.out")).expect("read cp.out"),
        "cp\na.txt\nsub/s.txt\n"
    );
    assert!(!t.path().join("gp.out").exists());
    assert!(!t.path().join("pp.out").exists());
    assert!(!t.path().join("less.out").exists());

    // Unset core.pager for AC3/AC4.
    assert_cli_success(
        &gr_run_with_isolated_env(&["config", "unset", "core.pager"], &r, &home, &[]),
        "config unset core.pager",
    );

    // AC3: Without GIT_PAGER and core.pager, PAGER is used.
    clear_outs();
    let out = gr_run_with_isolated_env(
        &["grep", "-O", "hit"],
        &r,
        &home,
        &[("PATH", &custom_path), ("PAGER", "pp")],
    );
    assert_cli_success(&out, "GR-29 AC3");
    assert_eq!(
        fs::read_to_string(t.path().join("pp.out")).expect("read pp.out"),
        "pp\na.txt\nsub/s.txt\n"
    );
    assert!(!t.path().join("gp.out").exists());
    assert!(!t.path().join("cp.out").exists());
    assert!(!t.path().join("less.out").exists());

    // AC4: With all three unset, falls back to `less`.
    clear_outs();
    let out =
        gr_run_with_isolated_env(&["grep", "-O", "hit"], &r, &home, &[("PATH", &custom_path)]);
    assert_cli_success(&out, "GR-29 AC4");
    let less_out = fs::read_to_string(t.path().join("less.out")).expect("read less.out");
    let less_lines: Vec<&str> = less_out.lines().collect();
    assert!(less_lines.contains(&"a.txt"), "less.out:\n{less_out}");
    assert!(less_lines.contains(&"sub/s.txt"), "less.out:\n{less_out}");
    assert!(!t.path().join("gp.out").exists());
    assert!(!t.path().join("cp.out").exists());
    assert!(!t.path().join("pp.out").exists());

    // AC5: LIBRA_PAGER=never does not affect `-O` pager selection.
    clear_outs();
    let out = gr_run_with_isolated_env(
        &["grep", "-O", "hit"],
        &r,
        &home,
        &[
            ("PATH", &custom_path),
            ("LIBRA_PAGER", "never"),
            ("GIT_PAGER", "gp"),
        ],
    );
    assert_cli_success(&out, "GR-29 AC5");
    assert_eq!(
        fs::read_to_string(t.path().join("gp.out")).expect("read gp.out AC5"),
        "gp\na.txt\nsub/s.txt\n"
    );

    // AC6: Long option without `=` (`--open-files-in-pager hit`) treats `hit` as pattern.
    clear_outs();
    let out = gr_run_with_isolated_env(
        &["grep", "--open-files-in-pager", "hit"],
        &r,
        &home,
        &[("PATH", &custom_path), ("GIT_PAGER", "gp")],
    );
    assert_cli_success(&out, "GR-29 AC6");
    assert_eq!(
        fs::read_to_string(t.path().join("gp.out")).expect("read gp.out AC6"),
        "gp\na.txt\nsub/s.txt\n"
    );

    // AC7 & AC8: Non-repo `--no-index -O hit` with shell GIT_PAGER dispatches paths and leaves stdout empty.
    let pager_args = t.path().join("pager-args");
    let _ = fs::remove_file(&pager_args);
    let git_pager_cmd = format!("printf \"%s\\n\" >{}", pager_args.display());
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "-O", "hit"],
        &non_repo,
        &home,
        &[("GIT_PAGER", &git_pager_cmd)],
    );
    assert_cli_success(&out, "GR-29 AC7");
    assert!(out.stdout.is_empty(), "GR-29 AC8: expected empty stdout");
    assert_eq!(
        fs::read(&pager_args).expect("read T/pager-args"),
        b"sub/y.txt\nx.txt\n"
    );
}

#[cfg(unix)]
#[test]
fn open_files_in_pager_worktree_only() {
    // Fixture F26: stub T/bin/rec and repo R with committed a.txt and sub/s.txt.
    let t = tempdir().expect("tempdir T");
    let home = t.path().join("home");
    let args_file = t.path().join("args");
    let rec = t.path().join("bin/rec");
    gr_write_exec_script(
        &rec,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
            args_file.display()
        ),
    );

    let r = t.path().join("repo");
    fs::create_dir_all(r.join("sub")).expect("mkdir R/sub");
    super::init_repo_via_cli(&r);
    super::configure_identity_via_cli(&r);
    fs::write(r.join("a.txt"), "hit\n").expect("write a.txt");
    fs::write(r.join("sub/s.txt"), "hit\n").expect("write sub/s.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &r), "add R");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &r),
        "commit R",
    );

    let rec_str = rec.display().to_string();
    let short_flag = format!("-O{}", rec.display());

    // AC1, AC2, AC3: `--cached -O hit` exits 128 with worktree-only diagnostic, empty stdout, no pager spawn.
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(
        &["grep", "--cached", "-O", "hit"],
        &r,
        &home,
        &[("GIT_PAGER", &rec_str)],
    );
    assert_eq!(out.status.code(), Some(128), "GR-26 AC1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--open-files-in-pager only works on the worktree"),
        "GR-26 AC2 stderr:\n{stderr}"
    );
    assert!(
        !args_file.exists(),
        "GR-26 AC3: pager must not spawn for --cached"
    );
    assert!(out.stdout.is_empty(), "GR-26 AC3: expected empty stdout");

    // AC4, AC5, AC6: `-O<cmd> hit HEAD` exits 128 with worktree-only diagnostic, no pager spawn.
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(&["grep", &short_flag, "hit", "HEAD"], &r, &home, &[]);
    assert_eq!(out.status.code(), Some(128), "GR-26 AC4");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--open-files-in-pager only works on the worktree"),
        "GR-26 AC5 stderr:\n{stderr}"
    );
    assert!(
        !args_file.exists(),
        "GR-26 AC6: pager must not spawn for positional <rev>"
    );

    // AC7, AC8: `-O<cmd> --tree HEAD hit` exits 128, no pager spawn.
    let _ = fs::remove_file(&args_file);
    let out = gr_run_with_isolated_env(
        &["grep", &short_flag, "--tree", "HEAD", "hit"],
        &r,
        &home,
        &[],
    );
    assert_eq!(out.status.code(), Some(128), "GR-26 AC7");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--open-files-in-pager only works on the worktree"),
        "GR-26 AC7 stderr:\n{stderr}"
    );
    assert!(
        !args_file.exists(),
        "GR-26 AC8: pager must not spawn for --tree"
    );
}

#[test]
fn binary_nul_output_and_flags() {
    // Fixture F03 (#920): binary files including exact NUL offsets 7999 and 8000.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a"), b"binary\0file\0m[*]c\0*\0\n").expect("write a");
    fs::write(repo.join("bin.dat"), b"foo\0bar\nfoo line2\n").expect("write bin.dat");
    fs::write(repo.join("t.txt"), b"text\n").expect("write t.txt");
    fs::write(repo.join("nomatch.bin"), b"zzz\0\n").expect("write nomatch.bin");

    let mut edge = Vec::with_capacity(8001);
    for _ in 0..79 {
        edge.extend_from_slice(&[b'x'; 99]);
        edge.push(b'\n');
    }
    edge.extend_from_slice(&[b'x'; 96]);
    edge.extend_from_slice(b"foo\0\n");
    assert_eq!(edge[7999], 0);
    assert!(!edge[..7999].contains(&0));
    fs::write(repo.join("edge.dat"), &edge).expect("write edge.dat");

    let mut late = Vec::with_capacity(8005);
    for _ in 0..80 {
        late.extend_from_slice(&[b'x'; 99]);
        late.push(b'\n');
    }
    late.extend_from_slice(b"\0foo\n");
    assert!(!late[..8000].contains(&0));
    assert_eq!(late[8000], 0);
    fs::write(repo.join("late.dat"), &late).expect("write late.dat");

    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F03");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F03",
    );

    // AC1 & AC2: `libra grep ina a` prints `Binary file a matches\n` with empty stderr.
    let out = run_libra_command(&["grep", "ina", "a"], &repo);
    assert_cli_success(&out, "GR-03 AC1");
    assert_eq!(out.stdout, b"Binary file a matches\n");
    assert!(
        out.stderr.is_empty(),
        "GR-03 AC2 stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC3 & AC4: `-I foo bin.dat` produces empty stdout and exits 1.
    let out = run_libra_command(&["grep", "-I", "foo", "bin.dat"], &repo);
    assert!(out.stdout.is_empty(), "GR-03 AC3");
    assert_eq!(out.status.code(), Some(1), "GR-03 AC4");

    // AC5: `-a foo bin.dat` searches as text preserving raw NUL bytes.
    let out = run_libra_command(&["grep", "-a", "foo", "bin.dat"], &repo);
    assert_cli_success(&out, "GR-03 AC5");
    assert_eq!(out.stdout, b"bin.dat:foo\0bar\nbin.dat:foo line2\n");

    // AC6: NUL at byte offset 7999 is treated as binary.
    let out = run_libra_command(&["grep", "foo", "edge.dat"], &repo);
    assert_cli_success(&out, "GR-03 AC6");
    assert_eq!(out.stdout, b"Binary file edge.dat matches\n");

    // AC7: NUL at byte offset 8000 is treated as text.
    let out = run_libra_command(&["grep", "foo", "late.dat"], &repo);
    assert_cli_success(&out, "GR-03 AC7");
    assert_eq!(out.stdout, b"late.dat:\0foo\n");

    // AC8: non-matching binary file produces no output (exit 1).
    let out = run_libra_command(&["grep", "foo", "nomatch.bin"], &repo);
    assert!(out.stdout.is_empty(), "GR-03 AC8");
    assert_eq!(out.status.code(), Some(1), "GR-03 AC8 exit");
}

#[test]
fn binary_detection_and_attributes() {
    // Fixture F21 (#920 part 2/3): `.gitattributes` `diff`/`binary` and `--cached` precedence.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("nd.txt"), b"foo text\n").expect("write nd.txt");
    fs::write(repo.join("bm.txt"), b"foo text\n").expect("write bm.txt");
    fs::write(repo.join("dz.bin"), b"foo\0x\n").expect("write dz.bin");
    fs::write(repo.join("raw.bin"), b"foo\0y\n").expect("write raw.bin");
    fs::write(repo.join("b2.bin"), b"foo\0z\n").expect("write b2.bin");
    fs::write(repo.join("t"), b"text\n").expect("write t");
    fs::write(
        repo.join(".gitattributes"),
        b"nd.txt -diff\nbm.txt binary\ndz.bin diff\nb2.bin binary diff\n",
    )
    .expect("write .gitattributes");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F21");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F21",
    );

    // AC1: `b2.bin binary diff` searches as text despite NUL.
    let out = run_libra_command(&["grep", "foo", "b2.bin"], &repo);
    assert_cli_success(&out, "GR-21 AC1");
    assert_eq!(out.stdout, b"b2.bin:foo\0z\n");

    // AC2: `nd.txt -diff` is treated as binary.
    let out = run_libra_command(&["grep", "foo", "nd.txt"], &repo);
    assert_cli_success(&out, "GR-21 AC2");
    assert_eq!(out.stdout, b"Binary file nd.txt matches\n");

    // AC3: `bm.txt binary` is treated as binary.
    let out = run_libra_command(&["grep", "foo", "bm.txt"], &repo);
    assert_cli_success(&out, "GR-21 AC3");
    assert_eq!(out.stdout, b"Binary file bm.txt matches\n");

    // AC4: `dz.bin diff` is searched as text despite NUL.
    let out = run_libra_command(&["grep", "foo", "dz.bin"], &repo);
    assert_cli_success(&out, "GR-21 AC4");
    assert_eq!(out.stdout, b"dz.bin:foo\0x\n");

    // AC5: unstaged worktree `.gitattributes` overrides index for `--cached`.
    fs::write(repo.join(".gitattributes"), b"raw.bin diff\n").expect("update .gitattributes");
    let out = run_libra_command(&["grep", "--cached", "foo"], &repo);
    assert_cli_success(&out, "GR-21 AC5");
    assert_eq!(
        out.stdout,
        b"Binary file b2.bin matches\nbm.txt:foo text\nBinary file dz.bin matches\nnd.txt:foo text\nraw.bin:foo\0y\n"
    );

    // AC6: removing worktree `.gitattributes` causes `--cached` to fall back to index rules.
    fs::remove_file(repo.join(".gitattributes")).expect("remove .gitattributes");
    let out = run_libra_command(&["grep", "--cached", "foo"], &repo);
    assert_cli_success(&out, "GR-21 AC6");
    assert_eq!(
        out.stdout,
        b"b2.bin:foo\0z\nBinary file bm.txt matches\ndz.bin:foo\0x\nBinary file nd.txt matches\nBinary file raw.bin matches\n"
    );

    // AC7 & AC8: unstaged `t -diff` applies to both `--cached text t` and worktree `text t`.
    fs::write(repo.join(".gitattributes"), b"t -diff\n").expect("write t -diff");
    let out = run_libra_command(&["grep", "--cached", "text", "t"], &repo);
    assert_cli_success(&out, "GR-21 AC7");
    assert_eq!(out.stdout, b"Binary file t matches\n");

    let out = run_libra_command(&["grep", "text", "t"], &repo);
    assert_cli_success(&out, "GR-21 AC8");
    assert_eq!(out.stdout, b"Binary file t matches\n");
}

#[test]
fn gitattributes_rev_checkin_precedence() {
    // Fixture F27 (#920 part 3/3): `<rev>` uses worktree `.gitattributes` only (no index/rev fallback).
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("nd.txt"), b"foo text\n").expect("write nd.txt");
    fs::write(repo.join("bm.txt"), b"foo text\n").expect("write bm.txt");
    fs::write(repo.join("dz.bin"), b"foo\0x\n").expect("write dz.bin");
    fs::write(repo.join("raw.bin"), b"foo\0y\n").expect("write raw.bin");
    fs::write(
        repo.join(".gitattributes"),
        b"nd.txt -diff\nbm.txt binary\ndz.bin diff\n",
    )
    .expect("write .gitattributes");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F27");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F27",
    );

    // AC1: `libra grep foo HEAD` applies worktree `.gitattributes`.
    let out = run_libra_command(&["grep", "foo", "HEAD"], &repo);
    assert_cli_success(&out, "GR-27 AC1");
    assert_eq!(
        out.stdout,
        b"Binary file HEAD:bm.txt matches\nHEAD:dz.bin:foo\0x\nBinary file HEAD:nd.txt matches\nBinary file HEAD:raw.bin matches\n"
    );

    // AC6: `libra grep foo HEAD -- nd.txt` applies worktree `.gitattributes` with pathspec.
    let out = run_libra_command(&["grep", "foo", "HEAD", "--", "nd.txt"], &repo);
    assert_cli_success(&out, "GR-27 AC6");
    assert_eq!(out.stdout, b"Binary file HEAD:nd.txt matches\n");

    // AC2: worktree `.gitattributes` overrides index and HEAD `.gitattributes`.
    fs::write(repo.join(".gitattributes"), b"raw.bin diff\n").expect("update .gitattributes");
    let out = run_libra_command(&["grep", "foo", "HEAD"], &repo);
    assert_cli_success(&out, "GR-27 AC2");
    assert_eq!(
        out.stdout,
        b"HEAD:bm.txt:foo text\nBinary file HEAD:dz.bin matches\nHEAD:nd.txt:foo text\nHEAD:raw.bin:foo\0y\n"
    );

    // AC3: deleting worktree `.gitattributes` does NOT fall back to index `.gitattributes`.
    fs::remove_file(repo.join(".gitattributes")).expect("remove .gitattributes");
    let expected_no_attr = b"HEAD:bm.txt:foo text\nBinary file HEAD:dz.bin matches\nHEAD:nd.txt:foo text\nBinary file HEAD:raw.bin matches\n";
    let out = run_libra_command(&["grep", "foo", "HEAD"], &repo);
    assert_cli_success(&out, "GR-27 AC3");
    assert_eq!(out.stdout, expected_no_attr);

    // AC4 & AC5: removing `.gitattributes` from index too does NOT read `HEAD:.gitattributes`
    // and falls back to NUL detection.
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", ".gitattributes"], &repo),
        "rm --cached .gitattributes",
    );
    let out = run_libra_command(&["grep", "foo", "HEAD"], &repo);
    assert_cli_success(&out, "GR-27 AC4/AC5");
    assert_eq!(out.stdout, expected_no_attr);
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(stdout_str.contains("Binary file HEAD:dz.bin matches"));
    assert!(stdout_str.contains("Binary file HEAD:raw.bin matches"));
}

// =========================================================================
// plan-20261117-grep REL-GR-01 & Phase 2/3 VER gates (19 cards -> 27/27)
// =========================================================================

#[test]
fn missing_worktree_entry_silent() {
    // Fixture F04 (GR-04 / #921): missing tracked files are silently skipped in worktree mode,
    // while non-NotFound errors (e.g., EACCES) still warn on stderr.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a.txt"), "foo a\n").expect("write a.txt");
    fs::write(repo.join("gone.txt"), "foo b\n").expect("write gone.txt");
    fs::write(repo.join("locked.txt"), "foo c\n").expect("write locked.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F04");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F04",
    );

    // Delete `gone.txt` from worktree without `libra rm`.
    fs::remove_file(repo.join("gone.txt")).expect("remove gone.txt");

    // Stage `cache-this` (not committed) then delete from worktree.
    fs::write(repo.join("cache-this"), "only in the index\n").expect("write cache-this");
    assert_cli_success(
        &run_libra_command(&["add", "cache-this"], &repo),
        "add cache-this",
    );
    fs::remove_file(repo.join("cache-this")).expect("remove cache-this");

    // AC1: `libra grep foo` prints surviving files and empty stderr.
    let out = run_libra_command(&["grep", "foo"], &repo);
    assert_cli_success(&out, "GR-04 AC1");
    assert_eq!(out.stdout, b"a.txt:foo a\nlocked.txt:foo c\n");
    assert!(
        out.stderr.is_empty(),
        "expected empty stderr for missing worktree file, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC3: `--json=compact` has empty `data.warnings` array.
    let out = run_libra_command(&["--json=compact", "grep", "foo"], &repo);
    assert_cli_success(&out, "GR-04 AC3");
    let json = parse_json_stdout(&out);
    let warnings = json["data"]["warnings"]
        .as_array()
        .expect("expected data.warnings array");
    assert!(
        warnings.is_empty(),
        "expected empty warnings, got {warnings:?}"
    );

    // AC4 & AC5: `--quiet "only in the index"` exits 1 with empty stderr.
    let out = run_libra_command(&["grep", "--quiet", "only in the index"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-04 AC4");
    assert!(
        out.stderr.is_empty(),
        "GR-04 AC5 stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC6: `--quiet --cached "only in the index"` exits 0.
    let out = run_libra_command(&["grep", "--quiet", "--cached", "only in the index"], &repo);
    assert_eq!(out.status.code(), Some(0), "GR-04 AC6");

    // AC7: `--quiet "only in the index" HEAD` exits 1 (not committed).
    let out = run_libra_command(&["grep", "--quiet", "only in the index", "HEAD"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-04 AC7");

    // AC8: non-quiet `libra grep "only in the index"` has empty stderr.
    let out = run_libra_command(&["grep", "only in the index"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-04 AC8 exit");
    assert!(
        out.stderr.is_empty(),
        "GR-04 AC8 stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC2: non-NotFound permission error emits diagnostic containing `locked.txt`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: geteuid has no preconditions.
        let is_root = unsafe { libc::geteuid() == 0 };
        if !is_root {
            struct ChmodRestore(PathBuf);
            impl Drop for ChmodRestore {
                fn drop(&mut self) {
                    let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
                }
            }
            let locked = repo.join("locked.txt");
            let _restore = ChmodRestore(locked.clone());
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");
            let out = run_libra_command(&["grep", "foo"], &repo);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("locked.txt"),
                "GR-04 AC2 expected locked.txt in stderr, got: {stderr}"
            );
        }
    }
}

#[test]
fn no_index_untracked_reject_revs() {
    // Fixture F05 (GR-05 / #922): `--no-index` / `--untracked` reject revs before `--` (exit 128)
    // and missing unseparated paths (exit 128).
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("f.txt"), "o1\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F05");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F05",
    );

    // AC1 & AC2: `libra grep --no-index o main --` -> exit 128, `cannot be used with revs`.
    let out = run_libra_command(&["grep", "--no-index", "o", "main", "--"], &repo);
    assert_eq!(out.status.code(), Some(128), "GR-05 AC1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot be used with revs"),
        "GR-05 AC2 stderr: {stderr}"
    );

    // GAW-10 (#922): `libra grep --untracked o main --` (valid rev before `--`) -> exit 128, `cannot be used with revs`.
    let out = run_libra_command(&["grep", "--untracked", "o", "main", "--"], &repo);
    assert_eq!(out.status.code(), Some(128), "GAW-10 untracked main --");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot be used with revs"),
        "GAW-10 untracked main -- stderr: {stderr}"
    );

    // AC3 & AC4: `libra grep --untracked o zzz --` -> exit 128, `cannot be used with revs`.
    let out = run_libra_command(&["grep", "--untracked", "o", "zzz", "--"], &repo);
    assert_eq!(out.status.code(), Some(128), "GR-05 AC3");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot be used with revs"),
        "GR-05 AC4 stderr: {stderr}"
    );

    // GAW-10 (#922): `libra grep --no-index o zzz --` -> exit 128, `cannot be used with revs`.
    let out = run_libra_command(&["grep", "--no-index", "o", "zzz", "--"], &repo);
    assert_eq!(out.status.code(), Some(128), "GAW-10 no-index zzz --");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot be used with revs"),
        "GAW-10 no-index zzz -- stderr: {stderr}"
    );

    // AC5 & GAW-10: worktree file `main` searched as path without `--` under both `--no-index`
    // and `--untracked` even when branch `main` also exists (matches Git 2.56.0).
    fs::write(repo.join("main"), "o in main file\n").expect("write main");
    let out = run_libra_command(&["grep", "--no-index", "o", "main"], &repo);
    assert_cli_success(&out, "GR-05 AC5");
    assert_eq!(out.stdout, b"main:o in main file\n");

    let out = run_libra_command(&["grep", "--untracked", "o", "main"], &repo);
    assert_cli_success(&out, "GAW-10 untracked main file+branch");
    assert_eq!(out.stdout, b"main:o in main file\n");

    // AC6 & AC7 (GAW-10): missing file `main` without `--` exits 128 with
    // `no such path in the working tree` under both `--untracked` and `--no-index`
    // (matches Git 2.56.0).
    fs::remove_file(repo.join("main")).expect("remove main");
    let out = run_libra_command(&["grep", "--untracked", "o", "main"], &repo);
    assert_eq!(out.status.code(), Some(128), "GR-05 AC6");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("main: no such path in the working tree"),
        "GR-05 AC7 stderr: {stderr}"
    );

    let out = run_libra_command(&["grep", "--no-index", "o", "main"], &repo);
    assert_eq!(out.status.code(), Some(128), "GAW-10 no-index missing main");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("main: no such path in the working tree"),
        "GAW-10 no-index missing main stderr: {stderr}"
    );

    let out = run_libra_command(&["grep", "--untracked", "o", "zzz"], &repo);
    assert_eq!(out.status.code(), Some(128), "GAW-10 untracked missing zzz");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("zzz: no such path in the working tree"),
        "GAW-10 untracked missing zzz stderr: {stderr}"
    );

    // AC8: `libra grep --no-index o -- f.txt` searches `f.txt`.
    let out = run_libra_command(&["grep", "--no-index", "o", "--", "f.txt"], &repo);
    assert_cli_success(&out, "GR-05 AC8");
    assert_eq!(out.stdout, b"f.txt:o1\n");
}

#[test]
fn no_index_outside_tree_rejected() {
    // Fixture F06 (GR-06 / #923 part 1/2): outside-repo `--no-index` rejects `../tig`, `..`, `../non`.
    let outer = tempdir().expect("tempdir");
    let home = outer.path().join("iso-home");
    let non_git = outer.path().join("non/git");
    let non_tig = outer.path().join("non/tig");
    fs::create_dir_all(non_git.join("sub")).expect("mkdir non/git/sub");
    fs::create_dir_all(&non_tig).expect("mkdir non/tig");
    fs::write(non_git.join("sub/file"), "search\n").expect("write sub/file");
    fs::write(non_git.join("in.txt"), "search\n").expect("write in.txt");
    fs::write(non_tig.join("x"), "search\n").expect("write tig/x");
    fs::write(outer.path().join("non/outside.txt"), "search\n").expect("write outside.txt");

    // AC1, AC3, AC8: `../tig` exists outside cwd -> exit 128, exact message, empty stdout.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "search", "../tig"],
        &non_git,
        &home,
        &[],
    );
    assert_eq!(out.status.code(), Some(128), "GR-06 AC1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("'../tig' is outside the directory tree"),
        "GR-06 AC3 stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "GR-06 AC8 (../tig) stdout must be empty"
    );

    // AC2, AC4, AC8: `..` -> exit 128, exact message, empty stdout.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "search", ".."],
        &non_git,
        &home,
        &[],
    );
    assert_eq!(out.status.code(), Some(128), "GR-06 AC2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("'..' is outside the directory tree"),
        "GR-06 AC4 stderr: {stderr}"
    );
    assert!(out.stdout.is_empty(), "GR-06 AC8 (..) stdout must be empty");

    // AC5, AC6: missing `../non` -> exit 128, `no such path in the working tree`.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "search", "../non"],
        &non_git,
        &home,
        &[],
    );
    assert_eq!(out.status.code(), Some(128), "GR-06 AC5");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no such path in the working tree"),
        "GR-06 AC6 stderr: {stderr}"
    );

    // AC7: in-tree subpath `sub/file` matches normally.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "search", "sub/file"],
        &non_git,
        &home,
        &[],
    );
    assert_cli_success(&out, "GR-06 AC7");
    assert_eq!(out.stdout, b"sub/file:search\n");
}

#[cfg(unix)]
#[test]
fn no_index_symlink_no_follow_and_toctou() {
    use std::{
        ffi::CString,
        io::Read,
        os::unix::fs::symlink,
        time::{Duration, Instant},
    };

    // Fixture F24 (GR-24 / #923 part 2/2): outside symlinks, FIFOs, and oversized files.
    let outer = tempdir().expect("tempdir");
    let home = outer.path().join("iso-home");
    let t = outer.path().join("t");
    let n1 = t.join("n1");
    let n2 = t.join("n2");
    let n3 = t.join("n3");
    let n4 = t.join("n4");
    for dir in [&n1, &n2, &n3, &n4] {
        fs::create_dir_all(dir).expect("mkdir");
    }

    fs::write(t.join("secret.txt"), "search secret\n").expect("write secret.txt");
    let make_fifo = |p: &Path| {
        let c = CString::new(p.as_os_str().as_encoded_bytes()).expect("cstring");
        // SAFETY: valid NUL-terminated path passed to mkfifo.
        let rc = unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
        assert_eq!(
            rc,
            0,
            "mkfifo({}) failed: {}",
            p.display(),
            std::io::Error::last_os_error()
        );
    };
    make_fifo(&t.join("fifo"));

    // n1: only symlink to outside secret.txt
    symlink("../secret.txt", n1.join("lnk")).expect("symlink n1/lnk");

    // n2: in-tree match + symlink to outside secret.txt
    fs::write(n2.join("in.txt"), "search in\n").expect("write n2/in.txt");
    symlink("../secret.txt", n2.join("lnk")).expect("symlink n2/lnk");

    // n4: symlink to outside fifo + in-tree fifo
    symlink("../fifo", n4.join("lnk")).expect("symlink n4/lnk");
    make_fifo(&n4.join("pipe"));

    // n3: file larger than MAX_FILE_SIZE (512 KiB + 1 byte)
    let mut big = b"search\n".to_vec();
    big.resize(512 * 1024 + 1, b'a');
    fs::write(n3.join("big.txt"), &big).expect("write n3/big.txt");

    let run_with_deadline = |args: &[&str], cwd: &Path| -> (Option<i32>, Vec<u8>, Vec<u8>) {
        let owned = gr_isolated_home_env(&home);
        let env_refs: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut child = super::spawn_libra_command_with_env(args, cwd, &env_refs);
        let mut stdout_pipe = child.stdout.take().expect("stdout pipe");
        let mut stderr_pipe = child.stderr.take().expect("stderr pipe");
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            match child.try_wait().expect("try_wait") {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("libra {args:?} in {} timed out after 30s", cwd.display());
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        let stdout = out_thread.join().expect("join stdout");
        let stderr = err_thread.join().expect("join stderr");
        (status.code(), stdout, stderr)
    };

    // AC1: n1 has only outside symlink -> exit 1.
    let (code, stdout, _stderr) = run_with_deadline(&["grep", "--no-index", "search"], &n1);
    assert_eq!(code, Some(1), "GR-24 AC1");
    assert!(stdout.is_empty(), "GR-24 AC1 stdout must be empty");

    // AC2: n2 matches only in.txt, never outside symlink.
    let (code, stdout, _stderr) = run_with_deadline(&["grep", "--no-index", "search"], &n2);
    assert_eq!(code, Some(0), "GR-24 AC2");
    assert_eq!(stdout, b"in.txt:search in\n");

    // AC4: n4 does not block on outside symlink FIFO or in-tree FIFO, exits 1 before deadline.
    let (code, stdout, _stderr) = run_with_deadline(&["grep", "--no-index", "search"], &n4);
    assert_eq!(code, Some(1), "GR-24 AC4");
    assert!(stdout.is_empty(), "GR-24 AC4 stdout must be empty");

    // AC5: n3 big.txt (> MAX_FILE_SIZE) does not enter matches.
    let (_code, stdout, _stderr) = run_with_deadline(&["grep", "--no-index", "search"], &n3);
    assert!(
        !String::from_utf8_lossy(&stdout).contains("big.txt"),
        "GR-24 AC5 expected big.txt excluded from matches, got: {}",
        String::from_utf8_lossy(&stdout)
    );
}

#[test]
fn show_function() {
    // Fixture F07 (GR-07 / #924 part 1/2): `-p`/`--show-function` and `-W`/`--function-context`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(
        repo.join("code.c"),
        "int main(void)\n{\n  return foo;\n}\nint other(void)\n{\n  bar();\n}\n",
    )
    .expect("write code.c");
    fs::write(
        repo.join("hello.c"),
        "#include <assert.h>\n#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n\n",
    )
    .expect("write hello.c");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F07");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F07",
    );

    // AC1: `libra grep -p -e int hello.c`
    let expected_ac1 =
        b"hello.c:int main(int argc, const char **argv)\nhello.c:\tprintf(\"Hello world.\\n\");\n";
    let out = run_libra_command(&["grep", "-p", "-e", "int", "hello.c"], &repo);
    assert_cli_success(&out, "GR-07 AC1");
    assert_eq!(out.stdout, expected_ac1);

    // AC2: `libra grep -p -n foo code.c`
    let out = run_libra_command(&["grep", "-p", "-n", "foo", "code.c"], &repo);
    assert_cli_success(&out, "GR-07 AC2");
    assert_eq!(
        out.stdout,
        b"code.c=1=int main(void)\ncode.c:3:  return foo;\n"
    );

    // AC3: `libra grep -p main code.c`
    let out = run_libra_command(&["grep", "-p", "main", "code.c"], &repo);
    assert_cli_success(&out, "GR-07 AC3");
    assert_eq!(out.stdout, b"code.c:int main(void)\n");

    // AC4: `libra grep -p -n -A1 foo code.c`
    let out = run_libra_command(&["grep", "-p", "-n", "-A1", "foo", "code.c"], &repo);
    assert_cli_success(&out, "GR-07 AC4");
    assert_eq!(
        out.stdout,
        b"code.c=1=int main(void)\n--\ncode.c:3:  return foo;\ncode.c-4-}\n"
    );

    // AC5: `libra grep --show-function -e int hello.c` == AC1
    let out = run_libra_command(&["grep", "--show-function", "-e", "int", "hello.c"], &repo);
    assert_cli_success(&out, "GR-07 AC5");
    assert_eq!(out.stdout, expected_ac1);

    // AC6: `libra grep -p -n -B2 foo code.c`
    let out = run_libra_command(&["grep", "-p", "-n", "-B2", "foo", "code.c"], &repo);
    assert_cli_success(&out, "GR-07 AC6");
    assert_eq!(
        out.stdout,
        b"code.c=1=int main(void)\ncode.c-2-{\ncode.c:3:  return foo;\n"
    );

    // AC7: `libra grep -W -e int hello.c`
    let expected_ac7 = concat!(
        "hello.c:int main(int argc, const char **argv)\n",
        "hello.c-{\n",
        "hello.c:\tprintf(\"Hello world.\\n\");\n",
        "hello.c-\treturn 0;\n",
        "hello.c-\t/* char ?? */\n",
        "hello.c-}\n",
    );
    let out = run_libra_command(&["grep", "-W", "-e", "int", "hello.c"], &repo);
    assert_cli_success(&out, "GR-07 AC7");
    assert_eq!(out.stdout, expected_ac7.as_bytes());

    // AC8: `libra grep --function-context -e int hello.c` == AC7
    let out = run_libra_command(
        &["grep", "--function-context", "-e", "int", "hello.c"],
        &repo,
    );
    assert_cli_success(&out, "GR-07 AC8");
    assert_eq!(out.stdout, expected_ac7.as_bytes());
}

#[test]
fn and_with_e_patterns() {
    // Fixture F08 (GR-08 / #924 part 2/2): `--and` + `-e` with value-taking flags & `--no-index`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    let non_repo = root.path().join("nonrepo");
    let home = root.path().join("iso-home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&non_repo).expect("mkdir nonrepo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    let and_content = "foo bar baz\nfoo only\nbar only\n";
    let hello_content = "#include <assert.h>\n#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n\n";
    fs::write(repo.join("and.txt"), and_content).expect("write and.txt");
    fs::write(repo.join("1"), "1 alone\nfoo bar baz\nfoo only\n").expect("write 1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F08");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F08",
    );

    fs::write(non_repo.join("and.txt"), and_content).expect("write nonrepo/and.txt");
    fs::write(non_repo.join("hello.c"), hello_content).expect("write nonrepo/hello.c");

    // AC1: `libra grep -e foo --and -e bar and.txt`
    let out = run_libra_command(
        &["grep", "-e", "foo", "--and", "-e", "bar", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "GR-08 AC1");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\n");

    // AC2: `libra grep -n -e foo --and -e bar and.txt`
    let out = run_libra_command(
        &["grep", "-n", "-e", "foo", "--and", "-e", "bar", "and.txt"],
        &repo,
    );
    assert_cli_success(&out, "GR-08 AC2");
    assert_eq!(out.stdout, b"and.txt:1:foo bar baz\n");

    // AC3: `libra grep -A 1 -e foo --and -e bar 1`
    let out = run_libra_command(
        &["grep", "-A", "1", "-e", "foo", "--and", "-e", "bar", "1"],
        &repo,
    );
    assert_cli_success(&out, "GR-08 AC3");
    assert_eq!(out.stdout, b"1:foo bar baz\n1-foo only\n");

    // AC4: `libra grep --no-index -e foo --and -e bar and.txt` outside repo
    let out = gr_run_with_isolated_env(
        &[
            "grep",
            "--no-index",
            "-e",
            "foo",
            "--and",
            "-e",
            "bar",
            "and.txt",
        ],
        &non_repo,
        &home,
        &[],
    );
    assert_cli_success(&out, "GR-08 AC4");
    assert_eq!(out.stdout, b"and.txt:foo bar baz\n");

    // AC5: `libra grep -m 1 -e foo --and -e bar 1`
    let out = run_libra_command(
        &["grep", "-m", "1", "-e", "foo", "--and", "-e", "bar", "1"],
        &repo,
    );
    assert_cli_success(&out, "GR-08 AC5");
    assert_eq!(out.stdout, b"1:foo bar baz\n");

    // AC6 (GAW-11 / #924): leading `--and` rejected with Git 2.56.0 exit code 128,
    // `--and not preceded by pattern expression`, LBR-CLI-002, and empty stdout.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "--and", "-e", "bar", "and.txt"],
        &non_repo,
        &home,
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "GR-08 AC6 expected exit 128, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "GR-08 AC6 stdout must be empty");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--and not preceded by pattern expression"),
        "GR-08 AC6 stderr: {stderr}"
    );
    assert!(stderr.contains("LBR-CLI-002"), "GR-08 AC6 stderr: {stderr}");

    // GAW-11 step 2: positional leading `--and` also exits 128 like Git 2.56.0.
    let out = gr_run_with_isolated_env(
        &["grep", "--no-index", "--and", "bar", "and.txt"],
        &non_repo,
        &home,
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "GAW-11 positional --and expected exit 128, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "GAW-11 positional --and stdout must be empty"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--and not preceded by pattern expression"),
        "GAW-11 positional --and stderr: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-002"),
        "GAW-11 positional --and stderr: {stderr}"
    );

    // AC7: `libra grep --no-index -p -C3 -e int --and -e Hello hello.c`
    let out = gr_run_with_isolated_env(
        &[
            "grep",
            "--no-index",
            "-p",
            "-C3",
            "-e",
            "int",
            "--and",
            "-e",
            "Hello",
            "hello.c",
        ],
        &non_repo,
        &home,
        &[],
    );
    assert_cli_success(&out, "GR-08 AC7");
    assert_eq!(
        out.stdout,
        concat!(
            "hello.c-\n",
            "hello.c=int main(int argc, const char **argv)\n",
            "hello.c-{\n",
            "hello.c:\tprintf(\"Hello world.\\n\");\n",
            "hello.c-\treturn 0;\n",
            "hello.c-\t/* char ?? */\n",
            "hello.c-}\n",
        )
        .as_bytes()
    );
}

#[test]
fn column_reports_actual_byte_offset() {
    // Fixture F11 (GR-11 / #927): `--column` reports 1-based byte offsets, `-b` preserved,
    // and JSON omits `byte_offset` when `-b` is not passed.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(
        repo.join("file"),
        "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
    )
    .expect("write file");
    fs::write(
        repo.join("f.txt"),
        b"foo pat bar\npat at start\nxx pat pat\n\xc3\xa9 pat\n",
    )
    .expect("write f.txt");
    fs::write(repo.join("o.txt"), "ab pat\n").expect("write o.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F11");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F11",
    );

    // AC1: `libra grep --column -e mmap file`
    let out = run_libra_command(&["grep", "--column", "-e", "mmap", "file"], &repo);
    assert_cli_success(&out, "GR-11 AC1");
    assert_eq!(
        out.stdout,
        concat!(
            "file:5:foo mmap bar\n",
            "file:5:foo_mmap bar\n",
            "file:5:foo_mmap bar mmap\n",
            "file:5:foo mmap bar_mmap\n",
            "file:5:foo_mmap bar mmap baz\n",
        )
        .as_bytes()
    );

    // AC2: `libra grep --column -n -e mmap file`
    let out = run_libra_command(&["grep", "--column", "-n", "-e", "mmap", "file"], &repo);
    assert_cli_success(&out, "GR-11 AC2");
    assert_eq!(
        out.stdout,
        concat!(
            "file:1:5:foo mmap bar\n",
            "file:2:5:foo_mmap bar\n",
            "file:3:5:foo_mmap bar mmap\n",
            "file:4:5:foo mmap bar_mmap\n",
            "file:5:5:foo_mmap bar mmap baz\n",
        )
        .as_bytes()
    );

    // AC3: `libra grep --column --invert-match -w -e baz -- file`
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "--invert-match",
            "-w",
            "-e",
            "baz",
            "--",
            "file",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-11 AC3");
    assert_eq!(
        out.stdout,
        concat!(
            "file:1:foo mmap bar\n",
            "file:1:foo_mmap bar\n",
            "file:1:foo_mmap bar mmap\n",
            "file:1:foo mmap bar_mmap\n",
        )
        .as_bytes()
    );

    // AC4: `libra grep --column pat f.txt` (including multi-byte UTF-8 `é`)
    let out = run_libra_command(&["grep", "--column", "pat", "f.txt"], &repo);
    assert_cli_success(&out, "GR-11 AC4");
    assert_eq!(
        out.stdout,
        "f.txt:5:foo pat bar\nf.txt:1:pat at start\nf.txt:4:xx pat pat\nf.txt:4:é pat\n".as_bytes()
    );

    // AC5: `libra grep --column -o pat o.txt`
    let out = run_libra_command(&["grep", "--column", "-o", "pat", "o.txt"], &repo);
    assert_cli_success(&out, "GR-11 AC5");
    assert_eq!(out.stdout, b"o.txt:4:pat\n");

    // AC6: `libra grep -b pat f.txt`
    let out = run_libra_command(&["grep", "-b", "pat", "f.txt"], &repo);
    assert_cli_success(&out, "GR-11 AC6");
    assert_eq!(
        out.stdout,
        "f.txt:1:4:foo pat bar\nf.txt:2:0:pat at start\nf.txt:3:3:xx pat pat\nf.txt:4:3:é pat\n"
            .as_bytes()
    );

    // AC7: `libra grep -o -b pat f.txt`
    let out = run_libra_command(&["grep", "-o", "-b", "pat", "f.txt"], &repo);
    assert_cli_success(&out, "GR-11 AC7");
    assert_eq!(
        out.stdout,
        b"f.txt:1:4:pat\nf.txt:2:0:pat\nf.txt:3:3:pat\nf.txt:3:7:pat\nf.txt:4:3:pat\n"
    );

    // AC8: JSON with `--column` (without `-b`) omits `byte_offset`.
    let out = run_libra_command(
        &["--json=compact", "grep", "--column", "pat", "f.txt"],
        &repo,
    );
    assert_cli_success(&out, "GR-11 AC8");
    let json = parse_json_stdout(&out);
    let matches = json["data"]["matches"]
        .as_array()
        .expect("expected data.matches array");
    assert_eq!(matches.len(), 4);
    for (idx, item) in matches.iter().enumerate() {
        assert_eq!(item["path"], "f.txt");
        assert_eq!(item["line_number"], idx + 1);
        assert!(
            item.get("byte_offset").is_none(),
            "GR-11 AC8 expected no byte_offset key, got {item}"
        );
    }
}

#[test]
fn repeated_and_grouped_not() {
    // Fixture F10 (GR-10 / #926): repeated `--not`, `--and`, `--or`, grouping, and `--column -v`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("zz.txt"), "Hello world\n").expect("write zz.txt");
    fs::write(
        repo.join("hello_world"),
        "Hello world\nHeLLo world\nHello_world\nHeLLo_world\n",
    )
    .expect("write hello_world");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F10");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F10",
    );

    // AC1: `libra grep -e ll --or --not -e _ hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC1");
    assert_eq!(
        out.stdout,
        b"hello_world:Hello world\nhello_world:HeLLo world\nhello_world:Hello_world\n"
    );

    // AC2: `libra grep --invert-match -e ll --or --not -e _ hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "--invert-match",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC2");
    assert_eq!(out.stdout, b"hello_world:HeLLo_world\n");

    // AC3: `libra grep --invert-match --not -e _ --and --not -e ll hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "--invert-match",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC3");
    assert_eq!(
        out.stdout,
        b"hello_world:Hello world\nhello_world:Hello_world\nhello_world:HeLLo_world\n"
    );

    // AC4: `libra grep --column --invert-match -e ll --or --not -e _ -- hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "--invert-match",
            "-e",
            "ll",
            "--or",
            "--not",
            "-e",
            "_",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC4");
    assert_eq!(out.stdout, b"hello_world:6:HeLLo_world\n");

    // AC5: `libra grep --column --invert-match --not -e _ --and --not -e ll -- hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "--column",
            "--invert-match",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC5");
    assert_eq!(
        out.stdout,
        b"hello_world:3:Hello world\nhello_world:3:Hello_world\nhello_world:6:HeLLo_world\n"
    );

    // AC6: `libra grep -e o --and --not -e _ --and --not -e ll -- hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "-e",
            "o",
            "--and",
            "--not",
            "-e",
            "_",
            "--and",
            "--not",
            "-e",
            "ll",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC6");
    assert_eq!(out.stdout, b"hello_world:HeLLo world\n");

    // AC7: `libra grep -e 'lo w' --or -e 'Lo_' --or -e zzz -- hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "-e",
            "lo w",
            "--or",
            "-e",
            "Lo_",
            "--or",
            "-e",
            "zzz",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC7");
    assert_eq!(
        out.stdout,
        b"hello_world:Hello world\nhello_world:HeLLo_world\n"
    );

    // AC8: `libra grep --not ( -e ll --or -e _ ) -- hello_world`
    let out = run_libra_command(
        &[
            "grep",
            "--not",
            "(",
            "-e",
            "ll",
            "--or",
            "-e",
            "_",
            ")",
            "--",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-10 AC8");
    assert_eq!(out.stdout, b"hello_world:HeLLo world\n");
}

#[test]
fn recursive_and_no_recursive() {
    // Fixture F12 (GR-12 / #928): `--recursive` / `--no-recursive` / `--max-depth` last-one-wins.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("t/a")).expect("mkdir t/a");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("v"), "vvv\n").expect("write v");
    fs::write(repo.join("t/v"), "vvv\n").expect("write t/v");
    fs::write(repo.join("t/a/v"), "vvv\n").expect("write t/a/v");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F12");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F12",
    );

    let all_three = b"t/a/v:1:vvv\nt/v:1:vvv\nv:1:vvv\n";
    let depth_one = b"t/v:1:vvv\nv:1:vvv\n";
    let top_only = b"v:1:vvv\n";

    // AC1: `--no-recursive -n -e vvv`
    let out = run_libra_command(&["grep", "--no-recursive", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "GR-12 AC1");
    assert_eq!(out.stdout, top_only);

    // AC2: `--max-depth -1 -n -e vvv` (must not treat `-1` as `-C 1`)
    let out = run_libra_command(&["grep", "--max-depth", "-1", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "GR-12 AC2");
    assert_eq!(out.stdout, all_three);

    // AC3: `-n --recursive --max-depth 1 -e vvv`
    let out = run_libra_command(
        &["grep", "-n", "--recursive", "--max-depth", "1", "-e", "vvv"],
        &repo,
    );
    assert_cli_success(&out, "GR-12 AC3");
    assert_eq!(out.stdout, depth_one);

    // AC4: `-n --max-depth 1 --recursive -e vvv`
    let out = run_libra_command(
        &["grep", "-n", "--max-depth", "1", "--recursive", "-e", "vvv"],
        &repo,
    );
    assert_cli_success(&out, "GR-12 AC4");
    assert_eq!(out.stdout, all_three);

    // AC5: `-n --no-recursive --max-depth 1 -e vvv`
    let out = run_libra_command(
        &[
            "grep",
            "-n",
            "--no-recursive",
            "--max-depth",
            "1",
            "-e",
            "vvv",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-12 AC5");
    assert_eq!(out.stdout, depth_one);

    // AC6: `-n --max-depth 1 --no-recursive -e vvv`
    let out = run_libra_command(
        &[
            "grep",
            "-n",
            "--max-depth",
            "1",
            "--no-recursive",
            "-e",
            "vvv",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-12 AC6");
    assert_eq!(out.stdout, top_only);

    // AC7: `--recursive -n -e vvv`
    let out = run_libra_command(&["grep", "--recursive", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "GR-12 AC7");
    assert_eq!(out.stdout, all_three);

    // AC8: `--max-depth 0 -n -e vvv`
    let out = run_libra_command(&["grep", "--max-depth", "0", "-n", "-e", "vvv"], &repo);
    assert_cli_success(&out, "GR-12 AC8");
    assert_eq!(out.stdout, top_only);
}

#[test]
fn pathspec_disambiguation() {
    // Fixture F13 (GR-13 / #929): pathspec filtering, globs, missing `-- nonexistent`, and per-spec `--max-depth`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("t/a")).expect("mkdir t/a");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("v"), "vvv\n").expect("write v");
    fs::write(repo.join("t/v"), "vvv\n").expect("write t/v");
    fs::write(repo.join("t/a/v"), "vvv\n").expect("write t/a/v");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F13");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F13",
    );

    // AC1: `-n -e vvv -- v`
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "v"], &repo);
    assert_cli_success(&out, "GR-13 AC1");
    assert_eq!(out.stdout, b"v:1:vvv\n");

    // AC2: `-n -e vvv -- t/*`
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "t/*"], &repo);
    assert_cli_success(&out, "GR-13 AC2");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\n");

    // AC3: `-n -e vvv -- nonexistent` -> exit 1, empty stdout
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "nonexistent"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-13 AC3");
    assert!(out.stdout.is_empty(), "GR-13 AC3 stdout must be empty");

    // AC4: `--max-depth 0 -n -e vvv -- . t`
    let out = run_libra_command(
        &[
            "grep",
            "--max-depth",
            "0",
            "-n",
            "-e",
            "vvv",
            "--",
            ".",
            "t",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-13 AC4");
    assert_eq!(out.stdout, b"t/v:1:vvv\nv:1:vvv\n");

    // AC5: `-e vvv t` (without `--`)
    let out = run_libra_command(&["grep", "-e", "vvv", "t"], &repo);
    assert_cli_success(&out, "GR-13 AC5");
    assert_eq!(out.stdout, b"t/a/v:vvv\nt/v:vvv\n");

    // AC6: `-n -e vvv -- t`
    let out = run_libra_command(&["grep", "-n", "-e", "vvv", "--", "t"], &repo);
    assert_cli_success(&out, "GR-13 AC6");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\n");

    // AC7: `--max-depth 0 -n -e vvv -- *`
    let out = run_libra_command(
        &["grep", "--max-depth", "0", "-n", "-e", "vvv", "--", "*"],
        &repo,
    );
    assert_cli_success(&out, "GR-13 AC7");
    assert_eq!(out.stdout, b"t/a/v:1:vvv\nt/v:1:vvv\nv:1:vvv\n");

    // AC8: `--max-depth 0 -n -e vvv -- t`
    let out = run_libra_command(
        &["grep", "--max-depth", "0", "-n", "-e", "vvv", "--", "t"],
        &repo,
    );
    assert_cli_success(&out, "GR-13 AC8");
    assert_eq!(out.stdout, b"t/v:1:vvv\n");
}

#[test]
fn pattern_type_precedence_and_bre() {
    // Fixture F14 (GR-14 / #930): `-F`/`-E`/`-G` last-one-wins, BRE literal `+`, and `grep.patternType=basic`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("ab"), "a+b*c\na+bc\nabc\n").expect("write ab");
    fs::write(repo.join("g.txt"), "abab\nabb\nab\n").expect("write g.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F14");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F14",
    );

    // AC1: `-G "a+b*c" ab` -> BRE literal `+`
    let out = run_libra_command(&["grep", "-G", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC1");
    assert_eq!(out.stdout, b"ab:a+bc\n");

    // AC2: `-F -E "a+b*c" ab` -> ERE wins
    let out = run_libra_command(&["grep", "-F", "-E", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC2");
    assert_eq!(out.stdout, b"ab:abc\n");

    // AC3: `-F -E -G "a+b*c" ab` -> BRE wins
    let out = run_libra_command(&["grep", "-F", "-E", "-G", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC3");
    assert_eq!(out.stdout, b"ab:a+bc\n");

    // AC4: `-E -F "a+b*c" ab` -> fixed wins
    let out = run_libra_command(&["grep", "-E", "-F", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC4");
    assert_eq!(out.stdout, b"ab:a+b*c\n");

    // AC5: `-E -F -G "a+b*c" ab` -> BRE wins
    let out = run_libra_command(&["grep", "-E", "-F", "-G", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC5");
    assert_eq!(out.stdout, b"ab:a+bc\n");

    // AC6: `-F -G -E "a+b*c" ab` -> ERE wins
    let out = run_libra_command(&["grep", "-F", "-G", "-E", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC6");
    assert_eq!(out.stdout, b"ab:abc\n");

    // AC7: `-G -E -F "a+b*c" ab` -> fixed wins
    let out = run_libra_command(&["grep", "-G", "-E", "-F", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC7");
    assert_eq!(out.stdout, b"ab:a+b*c\n");

    // AC8: `grep.patternType=basic` config default
    assert_cli_success(
        &run_libra_command(&["config", "set", "grep.patternType", "basic"], &repo),
        "set grep.patternType=basic",
    );
    let out = run_libra_command(&["grep", "a+b*c", "ab"], &repo);
    assert_cli_success(&out, "GR-14 AC8");
    assert_eq!(out.stdout, b"ab:a+bc\n");
}

#[test]
fn perl_precedence_and_bracket_escapes() {
    // Fixture F15 (GR-15 / #931): POSIX BRE/ERE bracket `[\d]`/`[\w]` literal sets + `-P` precedence.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(
        repo.join("b.txt"),
        "123\nd\n\\\nw\nabc\n---\nab\nx(?<=a)b\n",
    )
    .expect("write b.txt");
    fs::write(repo.join("d0"), "d\n0\n").expect("write d0");
    fs::write(repo.join("d1"), "d\n0\n_\n").expect("write d1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F15");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F15",
    );

    // AC1: `-G '[\d]' b.txt` -> literal `\` and `d`
    let out = run_libra_command(&["grep", "-G", r"[\d]", "b.txt"], &repo);
    assert_cli_success(&out, "GR-15 AC1");
    assert_eq!(out.stdout, b"b.txt:d\nb.txt:\\\n");

    // AC2: `-E '[\d]' d0 d1` -> `d0:d\nd1:d\n`
    let out = run_libra_command(&["grep", "-E", r"[\d]", "d0", "d1"], &repo);
    assert_cli_success(&out, "GR-15 AC2");
    assert_eq!(out.stdout, b"d0:d\nd1:d\n");

    // AC3: `-G '[\w]' b.txt` -> literal `\` and `w`
    let out = run_libra_command(&["grep", "-G", r"[\w]", "b.txt"], &repo);
    assert_cli_success(&out, "GR-15 AC3");
    assert_eq!(out.stdout, b"b.txt:\\\nb.txt:w\n");

    // AC4: `-E '[\w]' b.txt` -> literal `\` and `w`
    let out = run_libra_command(&["grep", "-E", r"[\w]", "b.txt"], &repo);
    assert_cli_success(&out, "GR-15 AC4");
    assert_eq!(out.stdout, b"b.txt:\\\nb.txt:w\n");

    // AC5: `-P -F '(?<=a)b' b.txt` -> `-F` wins
    let out = run_libra_command(&["grep", "-P", "-F", "(?<=a)b", "b.txt"], &repo);
    assert_cli_success(&out, "GR-15 AC5");
    assert_eq!(out.stdout, b"b.txt:x(?<=a)b\n");

    // AC6: `-G -F -P -E '[\d]' d0` -> `-E` wins
    let out = run_libra_command(&["grep", "-G", "-F", "-P", "-E", r"[\d]", "d0"], &repo);
    assert_cli_success(&out, "GR-15 AC6");
    assert_eq!(out.stdout, b"d0:d\n");

    // AC7: `-P '[\d]' b.txt` -> PCRE digit match
    let out = run_libra_command(&["grep", "-P", r"[\d]", "b.txt"], &repo);
    assert_cli_success(&out, "GR-15 AC7");
    assert_eq!(out.stdout, b"b.txt:123\n");

    // AC8: `-E '[\w]' d0 d1` -> exit 1, empty stdout
    let out = run_libra_command(&["grep", "-E", r"[\w]", "d0", "d1"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-15 AC8");
    assert!(out.stdout.is_empty(), "GR-15 AC8 stdout must be empty");
}

#[test]
fn rev_search_quoted_paths() {
    // Fixture F16 (GR-16 / #932): `<rev>` with spaces/quotes in paths, C-quoting, and `-z`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join("t")).expect("mkdir repo/t");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a b"), "unusual\nhello\n").expect("write a b");
    fs::write(repo.join("c.txt"), "unusual\nhello\n").expect("write c.txt");
    #[cfg(unix)]
    {
        fs::write(repo.join("\"q\" p"), "unusual\n").expect("write \"q\" p");
        fs::write(repo.join("t/n \"q\""), "unusual\n").expect("write t/n \"q\"");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F16");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F16",
    );

    // AC1: `libra grep hello HEAD` matches `a b` and `c.txt`.
    let out = run_libra_command(&["grep", "hello", "HEAD"], &repo);
    assert_cli_success(&out, "GR-16 AC1");
    assert_eq!(out.stdout, b"HEAD:a b:hello\nHEAD:c.txt:hello\n");

    // AC8: `libra grep hello HEAD -- .`
    let out = run_libra_command(&["grep", "hello", "HEAD", "--", "."], &repo);
    assert_cli_success(&out, "GR-16 AC8");
    assert_eq!(out.stdout, b"HEAD:a b:hello\nHEAD:c.txt:hello\n");

    #[cfg(unix)]
    {
        // AC2 & AC3: `libra grep unusual HEAD` C-quotes paths while keeping `HEAD:` outside quotes.
        let expected_ac3 = concat!(
            "HEAD:\"\\\"q\\\" p\":unusual\n",
            "HEAD:a b:unusual\n",
            "HEAD:c.txt:unusual\n",
            "HEAD:\"t/n \\\"q\\\"\":unusual\n",
        );
        let out = run_libra_command(&["grep", "unusual", "HEAD"], &repo);
        assert_cli_success(&out, "GR-16 AC2/AC3");
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout_str
                .lines()
                .any(|l| l.starts_with("HEAD:\"\\\"q\\\" p\"")),
            "GR-16 AC2 missing quoted path line in:\n{stdout_str}"
        );
        assert_eq!(out.stdout, expected_ac3.as_bytes());

        // AC4: `libra grep -z unusual HEAD` uses raw unquoted paths + NUL separators.
        let out = run_libra_command(&["grep", "-z", "unusual", "HEAD"], &repo);
        assert_cli_success(&out, "GR-16 AC4");
        assert_eq!(
            out.stdout,
            b"HEAD:\"q\" p\0unusual\nHEAD:a b\0unusual\nHEAD:c.txt\0unusual\nHEAD:t/n \"q\"\0unusual\n"
        );

        // AC5: worktree `libra grep -z unusual` uses raw unquoted paths + NUL separators.
        let out = run_libra_command(&["grep", "-z", "unusual"], &repo);
        assert_cli_success(&out, "GR-16 AC5");
        assert_eq!(
            out.stdout,
            b"\"q\" p\0unusual\na b\0unusual\nc.txt\0unusual\nt/n \"q\"\0unusual\n"
        );

        // AC6: `libra grep unusual HEAD -- .` matches AC3 verbatim.
        let out = run_libra_command(&["grep", "unusual", "HEAD", "--", "."], &repo);
        assert_cli_success(&out, "GR-16 AC6");
        assert_eq!(out.stdout, expected_ac3.as_bytes());

        // AC7: in subdirectory `t`, `libra grep unusual HEAD` outputs subdirectory-relative path.
        let out = run_libra_command(&["grep", "unusual", "HEAD"], &repo.join("t"));
        assert_cli_success(&out, "GR-16 AC7");
        assert_eq!(out.stdout, b"HEAD:\"n \\\"q\\\"\":unusual\n");
    }
}

#[test]
fn short_h_no_filename() {
    // Fixture F17 (GR-17 / #933 + #920 AC3): `-h`/`--no-filename`, `-H`/`--with-filename`, `--heading`, `--help`, `-ah`.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    let binary_a = b"binary\0file\0m[*]c\0*\xc3\xa6\0\xc3\xb0\n";
    fs::write(repo.join("a.txt"), "foo 1\nbar\nfoo 2\n").expect("write a.txt");
    fs::write(repo.join("b.txt"), "foo 3\n").expect("write b.txt");
    fs::write(repo.join("a"), binary_a).expect("write a");
    fs::write(repo.join("ab"), "a+b*c\na+bc\nabc\n").expect("write ab");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F17");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F17",
    );

    // AC1: `libra grep -h -e b ab`
    let out = run_libra_command(&["grep", "-h", "-e", "b", "ab"], &repo);
    assert_cli_success(&out, "GR-17 AC1");
    assert_eq!(out.stdout, b"a+b*c\na+bc\nabc\n");

    // AC2: `libra grep --no-filename foo HEAD`
    let out = run_libra_command(&["grep", "--no-filename", "foo", "HEAD"], &repo);
    assert_cli_success(&out, "GR-17 AC2");
    assert_eq!(out.stdout, b"foo 1\nfoo 2\nfoo 3\n");

    // AC3: `libra grep --count -h -e b -- ab`
    let out = run_libra_command(&["grep", "--count", "-h", "-e", "b", "--", "ab"], &repo);
    assert_cli_success(&out, "GR-17 AC3");
    assert_eq!(out.stdout, b"3\n");

    // AC4: `libra grep --no-filename --with-filename foo`
    let out = run_libra_command(&["grep", "--no-filename", "--with-filename", "foo"], &repo);
    assert_cli_success(&out, "GR-17 AC4");
    assert_eq!(out.stdout, b"a.txt:foo 1\na.txt:foo 2\nb.txt:foo 3\n");

    // AC5: `libra grep -H -h foo`
    let out = run_libra_command(&["grep", "-H", "-h", "foo"], &repo);
    assert_cli_success(&out, "GR-17 AC5");
    assert_eq!(out.stdout, b"foo 1\nfoo 2\nfoo 3\n");

    // AC6: `libra grep -h --heading foo`
    let out = run_libra_command(&["grep", "-h", "--heading", "foo"], &repo);
    assert_cli_success(&out, "GR-17 AC6");
    assert_eq!(out.stdout, b"a.txt\nfoo 1\nfoo 2\nb.txt\nfoo 3\n");

    // AC7: `libra grep --help` exits 0 with `Usage: libra grep` and `--no-filename`.
    let out = run_libra_command(&["grep", "--help"], &repo);
    assert_eq!(out.status.code(), Some(0), "GR-17 AC7");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("Usage: libra grep") && help.contains("--no-filename"),
        "GR-17 AC7 help output:\n{help}"
    );

    // AC8: `libra grep -ah ina a` outputs raw bytes of `a` with no filename prefix.
    let out = run_libra_command(&["grep", "-ah", "ina", "a"], &repo);
    assert_cli_success(&out, "GR-17 AC8");
    assert_eq!(out.stdout, binary_a);
}

#[test]
fn color_grep_switch() {
    // Fixture F18 (GR-18 / #934 part 1/3): global `--color` and `color.grep`/`color.ui` cascade.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("b.txt"), "foo 3\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F18");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F18",
    );

    let colored = b"\x1b[35mb.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m 3\n";
    let plain = b"b.txt:foo 3\n";

    let clear_color_cfg = |repo: &Path| {
        let _ = run_libra_command(&["config", "unset", "color.grep"], repo);
        let _ = run_libra_command(&["config", "unset", "color.ui"], repo);
    };

    // AC1: `--color=always` in non-TTY pipe
    clear_color_cfg(&repo);
    let out = run_libra_command(&["grep", "--color=always", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC1");
    assert_eq!(out.stdout, colored);

    // AC3: `color.grep=always` without `--color`
    clear_color_cfg(&repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.grep", "always"], &repo),
        "set color.grep=always",
    );
    let out = run_libra_command(&["grep", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC3");
    assert_eq!(out.stdout, colored);

    // AC4: `color.ui=always` when `color.grep` unset
    clear_color_cfg(&repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.ui", "always"], &repo),
        "set color.ui=always",
    );
    let out = run_libra_command(&["grep", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC4");
    assert_eq!(out.stdout, colored);

    // AC5: `color.grep=never` overrides `color.ui=always`
    clear_color_cfg(&repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.ui", "always"], &repo),
        "set color.ui=always",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.grep", "never"], &repo),
        "set color.grep=never",
    );
    let out = run_libra_command(&["grep", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC5");
    assert_eq!(out.stdout, plain);

    // AC6: `--color=never` overrides `color.grep=always`
    clear_color_cfg(&repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.grep", "always"], &repo),
        "set color.grep=always",
    );
    let out = run_libra_command(&["grep", "--color=never", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC6");
    assert_eq!(out.stdout, plain);

    // AC7: bare `--color` overrides `color.grep=never`
    clear_color_cfg(&repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "color.grep", "never"], &repo),
        "set color.grep=never",
    );
    let out = run_libra_command(&["grep", "--color", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC7");
    assert_eq!(out.stdout, colored);

    // AC8: `--color=auto` in non-TTY pipe emits plain text when config unset
    clear_color_cfg(&repo);
    let out = run_libra_command(&["grep", "--color=auto", "foo", "b.txt"], &repo);
    assert_cli_success(&out, "GR-18 AC8");
    assert_eq!(out.stdout, plain);
}

#[cfg(unix)]
#[test]
fn color_grep_auto_tty() {
    use std::{
        io::Read,
        time::{Duration, Instant},
    };

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    // Fixture F18 (GR-18 AC2): `--color=auto` under a pseudo-TTY (`TERM=xterm`) emits Git default ANSI colors.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    let home = root.path().join("iso-home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    let config_home = home.join(".config");
    let libra_home = home.join(".libra");
    fs::create_dir_all(&config_home).expect("mkdir config_home");
    fs::create_dir_all(&libra_home).expect("mkdir libra_home");

    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("b.txt"), "foo 3\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F18 pty");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F18 pty",
    );

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_libra"));
    for arg in ["--no-pager", "grep", "--color=auto", "foo", "b.txt"] {
        cmd.arg(arg);
    }
    cmd.cwd(&repo);
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);
    cmd.env("XDG_CONFIG_HOME", &config_home);
    cmd.env("LIBRA_CONFIG_GLOBAL_DB", libra_home.join("config.db"));
    cmd.env(
        "LIBRA_CONFIG_SYSTEM_DB",
        libra_home.join("system-config.db"),
    );
    cmd.env("LANG", "C");
    cmd.env("LC_ALL", "C");
    cmd.env("LIBRA_TEST", "1");
    cmd.env("TERM", "xterm");

    let mut child = pair.slave.spawn_command(cmd).expect("spawn under pty");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let reader_thread = std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().expect("poll pty child") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                panic!("libra --no-pager grep --color=auto did not exit within 30s on PTY");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    drop(pair.master);
    let bytes = reader_thread.join().expect("join pty reader");

    assert!(
        status.success(),
        "GR-18 AC2 expected success exit on PTY, got {status:?}; output: {:?}",
        String::from_utf8_lossy(&bytes)
    );
    let expected = b"\x1b[35mb.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m 3\r\n";
    assert!(
        bytes.windows(expected.len()).any(|w| w == expected),
        "GR-18 AC2 expected Git default ANSI bytes {:?} in PTY output {:?}",
        String::from_utf8_lossy(expected),
        String::from_utf8_lossy(&bytes)
    );
}

#[test]
fn color_grep_core_slots() {
    // Fixture F22 (GR-22 / #934 part 2/3): `separator`, `filename`, `match`, `linenumber`, `context`, and invalid slot -> 128.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a.txt"), "foo 1\nbar\nfoo 2\n").expect("write a.txt");
    fs::write(repo.join("g.txt"), "foo\nx\ny\nz\nfoo\n").expect("write g.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F22");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F22",
    );

    let set_slot = |key: &str, val: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, val], &repo),
            &format!("set {key}={val}"),
        );
    };
    let unset_slot = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], &repo);
    };

    // AC1: `color.grep.separator=red` colors `:` separators.
    set_slot("color.grep.separator", "red");
    let out = run_libra_command(&["grep", "--color=always", "-n", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC1");
    assert_eq!(
        out.stdout,
        concat!(
            "\x1b[35ma.txt\x1b[m\x1b[31m:\x1b[m\x1b[32m1\x1b[m\x1b[31m:\x1b[m\x1b[1;31mfoo\x1b[m 1\n",
            "\x1b[35ma.txt\x1b[m\x1b[31m:\x1b[m\x1b[32m3\x1b[m\x1b[31m:\x1b[m\x1b[1;31mfoo\x1b[m 2\n",
        )
        .as_bytes()
    );

    // AC2: `color.grep.separator=red` colors `-` context separator.
    let out = run_libra_command(&["grep", "--color=always", "-A1", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC2");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(lines[1], b"\x1b[35ma.txt\x1b[m\x1b[31m-\x1b[mbar");

    // AC3: `color.grep.separator=red` colors `--` group separator.
    let out = run_libra_command(&["grep", "--color=always", "-A1", "foo", "g.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC3");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(lines[2], b"\x1b[31m--\x1b[m");
    unset_slot("color.grep.separator");

    // AC4: `color.grep.filename=yellow`
    set_slot("color.grep.filename", "yellow");
    let out = run_libra_command(&["grep", "--color=always", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC4");
    for line in out.stdout.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        assert!(
            line.starts_with(b"\x1b[33ma.txt\x1b[m\x1b[36m:\x1b[m"),
            "GR-22 AC4 unexpected line: {:?}",
            String::from_utf8_lossy(line)
        );
    }
    unset_slot("color.grep.filename");

    // AC5: `color.grep.match=green`
    set_slot("color.grep.match", "green");
    let out = run_libra_command(&["grep", "--color=always", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC5");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[0],
        b"\x1b[35ma.txt\x1b[m\x1b[36m:\x1b[m\x1b[32mfoo\x1b[m 1"
    );
    unset_slot("color.grep.match");

    // AC6: `color.grep.linenumber=blue`
    set_slot("color.grep.linenumber", "blue");
    let out = run_libra_command(&["grep", "--color=always", "-n", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC6");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[0],
        b"\x1b[35ma.txt\x1b[m\x1b[36m:\x1b[m\x1b[34m1\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m 1"
    );
    unset_slot("color.grep.linenumber");

    // AC7: `color.grep.context=magenta`
    set_slot("color.grep.context", "magenta");
    let out = run_libra_command(&["grep", "--color=always", "-A1", "foo", "a.txt"], &repo);
    assert_cli_success(&out, "GR-22 AC7");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[1],
        b"\x1b[35ma.txt\x1b[m\x1b[36m-\x1b[m\x1b[35mbar\x1b[m"
    );
    unset_slot("color.grep.context");

    // AC8: invalid `color.grep.match=notacolor` exits 128 with LBR-CLI-002 even under `--color=never`.
    set_slot("color.grep.match", "notacolor");
    let out = run_libra_command(&["grep", "--color=never", "foo", "a.txt"], &repo);
    assert_eq!(out.status.code(), Some(128), "GR-22 AC8 exit code");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "GR-22 AC8 stderr: {stderr}");
    unset_slot("color.grep.match");
}

#[test]
fn color_grep_extended_slots() {
    // Fixture F23 (GR-23 / #934 part 3/3 + #924 AC4): `function`, `selected`, `matchContext`, `matchSelected`,
    // and upstream `t7810` color tests.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    let home = root.path().join("iso-home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(
        repo.join("code.c"),
        "int main(void)\n{\n  foo bar;\n  bar only\n}\n",
    )
    .expect("write code.c");
    fs::write(
        repo.join("hello.c"),
        "#include <assert.h>\n#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n\n",
    )
    .expect("write hello.c");
    fs::write(
        repo.join("hello_world"),
        "Hello world\nHeLLo world\nHello_world\nHeLLo_world\n",
    )
    .expect("write hello_world");
    fs::write(
        repo.join("space"),
        concat!(
            "line without leading space1\n",
            " line with leading space1\n",
            " line with leading space2\n",
            " line with leading space3\n",
            "line without leading space2\n",
        ),
    )
    .expect("write space");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F23");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F23",
    );

    let all_slots = [
        "color.grep.context",
        "color.grep.filename",
        "color.grep.function",
        "color.grep.linenumber",
        "color.grep.match",
        "color.grep.matchContext",
        "color.grep.matchSelected",
        "color.grep.selected",
        "color.grep.separator",
    ];
    let clear_all = |repo: &Path| {
        for key in all_slots {
            let _ = run_libra_command(&["config", "unset", key], repo);
        }
    };
    let set_slot = |key: &str, val: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, val], &repo),
            &format!("set {key}={val}"),
        );
    };

    // AC1: `color.grep.function=blue`
    clear_all(&repo);
    set_slot("color.grep.function", "blue");
    let out = run_libra_command(&["grep", "--color=always", "-p", "foo", "code.c"], &repo);
    assert_cli_success(&out, "GR-23 AC1");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[0],
        b"\x1b[35mcode.c\x1b[m\x1b[36m=\x1b[m\x1b[34mint main(void)\x1b[m"
    );

    // AC2: `color.grep.selected=yellow`
    clear_all(&repo);
    set_slot("color.grep.selected", "yellow");
    let out = run_libra_command(&["grep", "--color=always", "foo", "code.c"], &repo);
    assert_cli_success(&out, "GR-23 AC2");
    assert_eq!(
        out.stdout,
        b"\x1b[35mcode.c\x1b[m\x1b[36m:\x1b[m\x1b[33m  \x1b[m\x1b[1;31mfoo\x1b[m\x1b[33m bar;\x1b[m\n"
    );

    // AC3: `color.grep.matchContext=cyan`
    clear_all(&repo);
    set_slot("color.grep.matchContext", "cyan");
    let out = run_libra_command(
        &["grep", "--color=always", "-v", "-C1", "foo", "code.c"],
        &repo,
    );
    assert_cli_success(&out, "GR-23 AC3");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[2],
        b"\x1b[35mcode.c\x1b[m\x1b[36m-\x1b[m  \x1b[36mfoo\x1b[m bar;"
    );

    // AC4: `color.grep.matchSelected=green`
    clear_all(&repo);
    set_slot("color.grep.matchSelected", "green");
    let out = run_libra_command(
        &["grep", "--color=always", "-e", "foo", "-e", "bar", "code.c"],
        &repo,
    );
    assert_cli_success(&out, "GR-23 AC4");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[0],
        b"\x1b[35mcode.c\x1b[m\x1b[36m:\x1b[m  \x1b[32mfoo\x1b[m \x1b[32mbar\x1b[m;"
    );

    // AC5: upstream `t7810:1781-1787` `grep --color -e A -e B with context`
    clear_all(&repo);
    for key in [
        "color.grep.context",
        "color.grep.filename",
        "color.grep.function",
        "color.grep.linenumber",
        "color.grep.matchContext",
        "color.grep.selected",
        "color.grep.separator",
    ] {
        set_slot(key, "normal");
    }
    set_slot("color.grep.matchSelected", "red");
    let out = run_libra_command(
        &[
            "grep",
            "--color=always",
            "-C2",
            "-e",
            "with ",
            "-e",
            "space2",
            "space",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-23 AC5");
    assert_eq!(
        out.stdout,
        concat!(
            "space-line without leading space1\n",
            "space: line \x1b[31mwith \x1b[mleading space1\n",
            "space: line \x1b[31mwith \x1b[mleading \x1b[31mspace2\x1b[m\n",
            "space: line \x1b[31mwith \x1b[mleading space3\n",
            "space:line without leading \x1b[31mspace2\x1b[m\n",
        )
        .as_bytes()
    );

    // AC6: `color.grep.match=green` sets both `matchSelected` and `matchContext`.
    clear_all(&repo);
    set_slot("color.grep.match", "green");
    let out = run_libra_command(
        &["grep", "--color=always", "-v", "-C1", "foo", "code.c"],
        &repo,
    );
    assert_cli_success(&out, "GR-23 AC6");
    let lines: Vec<&[u8]> = out.stdout.split(|&b| b == b'\n').collect();
    assert_eq!(
        lines[2],
        b"\x1b[35mcode.c\x1b[m\x1b[36m-\x1b[m  \x1b[32mfoo\x1b[m bar;"
    );

    // AC7: upstream `t7810:1675-1697` `grep --color, separator`
    clear_all(&repo);
    for key in [
        "color.grep.context",
        "color.grep.filename",
        "color.grep.function",
        "color.grep.linenumber",
        "color.grep.match",
        "color.grep.selected",
    ] {
        set_slot(key, "normal");
    }
    set_slot("color.grep.separator", "red");
    let out = run_libra_command(
        &[
            "grep",
            "--color=always",
            "-A1",
            "-e",
            "char",
            "-e",
            "lo_w",
            "hello.c",
            "hello_world",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-23 AC7");
    assert_eq!(
        out.stdout,
        concat!(
            "hello.c\x1b[31m:\x1b[mint main(int argc, const char **argv)\n",
            "hello.c\x1b[31m-\x1b[m{\n",
            "\x1b[31m--\x1b[m\n",
            "hello.c\x1b[31m:\x1b[m\t/* char ?? */\n",
            "hello.c\x1b[31m-\x1b[m}\n",
            "\x1b[31m--\x1b[m\n",
            "hello_world\x1b[31m:\x1b[mHello_world\n",
            "hello_world\x1b[31m-\x1b[mHeLLo_world\n",
        )
        .as_bytes()
    );

    // AC8: upstream `t7810:1850-1871` `grep --color -e A --and -e B -p with context`
    clear_all(&repo);
    for key in [
        "color.grep.context",
        "color.grep.filename",
        "color.grep.function",
        "color.grep.linenumber",
        "color.grep.matchContext",
        "color.grep.selected",
        "color.grep.separator",
    ] {
        set_slot(key, "normal");
    }
    set_slot("color.grep.matchSelected", "red");
    let out = gr_run_with_isolated_env(
        &[
            "grep",
            "--color=always",
            "-p",
            "-C3",
            "-e",
            "int",
            "--and",
            "-e",
            "Hello",
            "--no-index",
            "hello.c",
        ],
        &repo,
        &home,
        &[],
    );
    assert_cli_success(&out, "GR-23 AC8");
    assert_eq!(
        out.stdout,
        concat!(
            "hello.c-\n",
            "hello.c=int main(int argc, const char **argv)\n",
            "hello.c-{\n",
            "hello.c:\tpr\x1b[31mint\x1b[mf(\"\x1b[31mHello\x1b[m world.\\n\");\n",
            "hello.c-\treturn 0;\n",
            "hello.c-\t/* char ?? */\n",
            "hello.c-}\n",
        )
        .as_bytes()
    );
    clear_all(&repo);
}

#[test]
fn color_grep_explicit_auto_overrides_config() {
    // GAW-12 (#934): explicit `--color=auto` overrides `color.grep=always` and `color.ui=always`
    // in a non-TTY pipe, while omitted `--color` still honors config.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    let home = root.path().join("iso-home");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("b.txt"), "foo 3\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add GAW-12");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit GAW-12",
    );

    let colored = b"\x1b[35mb.txt\x1b[m\x1b[36m:\x1b[m\x1b[1;31mfoo\x1b[m 3\n";
    let plain = b"b.txt:foo 3\n";

    // `color.grep=always` + piped explicit `--color=auto` -> plain output (zero ANSI escapes).
    assert_cli_success(
        &gr_run_with_isolated_env(
            &["config", "set", "color.grep", "always"],
            &repo,
            &home,
            &[],
        ),
        "set color.grep=always",
    );
    let out =
        gr_run_with_isolated_env(&["grep", "--color=auto", "foo", "b.txt"], &repo, &home, &[]);
    assert_cli_success(&out, "GAW-12 AC1 grep --color=auto over color.grep=always");
    assert_eq!(out.stdout, plain);

    // Leading global `--color=auto` before subcommand behaves identically.
    let out =
        gr_run_with_isolated_env(&["--color=auto", "grep", "foo", "b.txt"], &repo, &home, &[]);
    assert_cli_success(
        &out,
        "GAW-12 AC1 leading --color=auto over color.grep=always",
    );
    assert_eq!(out.stdout, plain);

    // Omitted `--color` still honors `color.grep=always`.
    let out = gr_run_with_isolated_env(&["grep", "foo", "b.txt"], &repo, &home, &[]);
    assert_cli_success(&out, "GAW-12 AC2 omitted --color honors color.grep=always");
    assert_eq!(out.stdout, colored);

    // `color.ui=always` + piped explicit `--color=auto` -> plain output.
    assert_cli_success(
        &gr_run_with_isolated_env(&["config", "unset", "color.grep"], &repo, &home, &[]),
        "unset color.grep",
    );
    assert_cli_success(
        &gr_run_with_isolated_env(&["config", "set", "color.ui", "always"], &repo, &home, &[]),
        "set color.ui=always",
    );
    let out =
        gr_run_with_isolated_env(&["grep", "--color=auto", "foo", "b.txt"], &repo, &home, &[]);
    assert_cli_success(&out, "GAW-12 AC1 grep --color=auto over color.ui=always");
    assert_eq!(out.stdout, plain);

    // Omitted `--color` still honors `color.ui=always`.
    let out = gr_run_with_isolated_env(&["grep", "foo", "b.txt"], &repo, &home, &[]);
    assert_cli_success(&out, "GAW-12 AC2 omitted --color honors color.ui=always");
    assert_eq!(out.stdout, colored);
}

#[test]
fn color_grep_match_slot_declaration_order() {
    // GAW-12 (#934 AC3): `color.grep.match`, `color.grep.matchSelected`, and
    // `color.grep.matchContext` follow Git's declaration/cascade order across
    // local config and `-c` overrides on both SQLite and Redb.
    let setup_repo = |root: &Path, name: &str| -> (PathBuf, PathBuf) {
        let repo = root.join(name);
        let home = root.join(format!("{name}-home"));
        fs::create_dir_all(&repo).expect("mkdir repo");
        super::init_repo_via_cli(&repo);
        super::configure_identity_via_cli(&repo);
        fs::write(repo.join("ctx.txt"), "hit one\nplain two\n").expect("write ctx.txt");
        assert_cli_success(&run_libra_command(&["add", "."], &repo), "add ctx.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
            "commit ctx.txt",
        );
        for key in ["color.grep.filename", "color.grep.separator"] {
            assert_cli_success(
                &gr_run_with_isolated_env(&["config", "set", key, "normal"], &repo, &home, &[]),
                key,
            );
        }
        (repo, home)
    };

    let root = tempdir().expect("tempdir");

    // Case 1: `matchSelected=blue` declared BEFORE `match=green` -> `match` wins.
    let (repo1, home1) = setup_repo(root.path(), "r1");
    assert_cli_success(
        &gr_run_with_isolated_env(
            &["config", "set", "color.grep.matchSelected", "blue"],
            &repo1,
            &home1,
            &[],
        ),
        "set matchSelected blue",
    );
    assert_cli_success(
        &gr_run_with_isolated_env(
            &["config", "set", "color.grep.match", "green"],
            &repo1,
            &home1,
            &[],
        ),
        "set match green",
    );
    let out = gr_run_with_isolated_env(
        &["grep", "--color=always", "hit", "ctx.txt"],
        &repo1,
        &home1,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 match after matchSelected");
    assert_eq!(out.stdout, b"ctx.txt:\x1b[32mhit\x1b[m one\n");

    // Case 2: `match=green` declared BEFORE `matchSelected=blue` -> `matchSelected` wins on
    // selected lines while `matchContext` keeps `green`.
    let (repo2, home2) = setup_repo(root.path(), "r2");
    assert_cli_success(
        &gr_run_with_isolated_env(
            &["config", "set", "color.grep.match", "green"],
            &repo2,
            &home2,
            &[],
        ),
        "set match green",
    );
    assert_cli_success(
        &gr_run_with_isolated_env(
            &["config", "set", "color.grep.matchSelected", "blue"],
            &repo2,
            &home2,
            &[],
        ),
        "set matchSelected blue",
    );
    let out = gr_run_with_isolated_env(
        &["grep", "--color=always", "hit", "ctx.txt"],
        &repo2,
        &home2,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 matchSelected after match");
    assert_eq!(out.stdout, b"ctx.txt:\x1b[34mhit\x1b[m one\n");

    // Case 3: `-c color.grep.match=yellow` overrides local `color.grep.matchSelected=blue`.
    let out = gr_run_with_isolated_env(
        &[
            "-c",
            "color.grep.match=yellow",
            "grep",
            "--color=always",
            "hit",
            "ctx.txt",
        ],
        &repo2,
        &home2,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 -c match overrides local matchSelected");
    assert_eq!(out.stdout, b"ctx.txt:\x1b[33mhit\x1b[m one\n");

    // Case 4: Multiple `-c` overrides follow declaration order in both directions.
    let (repo3, home3) = setup_repo(root.path(), "r3");
    let out = gr_run_with_isolated_env(
        &[
            "-c",
            "color.grep.matchSelected=blue",
            "-c",
            "color.grep.match=green",
            "grep",
            "--color=always",
            "hit",
            "ctx.txt",
        ],
        &repo3,
        &home3,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 -c match after -c matchSelected");
    assert_eq!(out.stdout, b"ctx.txt:\x1b[32mhit\x1b[m one\n");

    let out = gr_run_with_isolated_env(
        &[
            "-c",
            "color.grep.match=green",
            "-c",
            "color.grep.matchSelected=blue",
            "grep",
            "--color=always",
            "hit",
            "ctx.txt",
        ],
        &repo3,
        &home3,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 -c matchSelected after -c match");
    assert_eq!(out.stdout, b"ctx.txt:\x1b[34mhit\x1b[m one\n");

    // Case 5: `-v -C1` verifies `matchContext` follows `match` vs `matchContext` declaration order.
    let out = gr_run_with_isolated_env(
        &[
            "-c",
            "color.grep.matchContext=cyan",
            "-c",
            "color.grep.match=green",
            "grep",
            "--color=always",
            "-v",
            "-C1",
            "hit",
            "ctx.txt",
        ],
        &repo3,
        &home3,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 -c match overrides -c matchContext");
    assert_eq!(
        out.stdout,
        b"ctx.txt-\x1b[32mhit\x1b[m one\nctx.txt:plain two\n"
    );

    let out = gr_run_with_isolated_env(
        &[
            "-c",
            "color.grep.match=green",
            "-c",
            "color.grep.matchContext=cyan",
            "grep",
            "--color=always",
            "-v",
            "-C1",
            "hit",
            "ctx.txt",
        ],
        &repo3,
        &home3,
        &[],
    );
    assert_cli_success(&out, "GAW-12 AC3 -c matchContext overrides -c match");
    assert_eq!(
        out.stdout,
        b"ctx.txt-\x1b[36mhit\x1b[m one\nctx.txt:plain two\n"
    );
}

#[test]
fn max_count_after_context() {
    // Fixture F19 (GR-19 / #939): `--max-count` preserves full `-A`/`-C` trailing context window.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("m.txt"), "x1\nfoo a\nfoo b\nc\nd\nfoo e\nz\n").expect("write m.txt");
    fs::write(repo.join("m2.txt"), "foo 1\nfoo 2\nfoo 3\nx\nfoo 4\n").expect("write m2.txt");
    fs::write(
        repo.join("file"),
        "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
    )
    .expect("write file");
    fs::write(
        repo.join("hello.c"),
        "#include <assert.h>\n#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n\n",
    )
    .expect("write hello.c");
    fs::write(repo.join("hello.ps1"), "# No-op.\nfunction dummy() {}\n").expect("write hello.ps1");
    fs::write(repo.join("mc"), "m1\nx\nm2\ny\nz\n").expect("write mc");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F19");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F19",
    );

    // AC1: `-m 1 -A 2 foo m.txt`
    let out = run_libra_command(&["grep", "-m", "1", "-A", "2", "foo", "m.txt"], &repo);
    assert_cli_success(&out, "GR-19 AC1");
    assert_eq!(out.stdout, b"m.txt:foo a\nm.txt-foo b\nm.txt-c\n");

    // AC2: `-A3 --max-count 1 -e '^m' mc`
    let out = run_libra_command(
        &["grep", "-A3", "--max-count", "1", "-e", "^m", "mc"],
        &repo,
    );
    assert_cli_success(&out, "GR-19 AC2");
    assert_eq!(out.stdout, b"mc:m1\nmc-x\nmc-m2\nmc-y\n");

    // AC3: `-A2 -m2 foo_mmap`
    let out = run_libra_command(&["grep", "-A2", "-m2", "foo_mmap"], &repo);
    assert_cli_success(&out, "GR-19 AC3");
    assert_eq!(
        out.stdout,
        concat!(
            "file:foo_mmap bar\n",
            "file:foo_mmap bar mmap\n",
            "file-foo mmap bar_mmap\n",
            "file-foo_mmap bar mmap baz\n",
        )
        .as_bytes()
    );

    // AC4: `-c -m 1 foo m.txt`
    let out = run_libra_command(&["grep", "-c", "-m", "1", "foo", "m.txt"], &repo);
    assert_cli_success(&out, "GR-19 AC4");
    assert_eq!(out.stdout, b"m.txt:1\n");

    // AC5: `--max-count 1 --context 1 foo_mmap`
    let out = run_libra_command(
        &["grep", "--max-count", "1", "--context", "1", "foo_mmap"],
        &repo,
    );
    assert_cli_success(&out, "GR-19 AC5");
    assert_eq!(
        out.stdout,
        concat!(
            "file-foo mmap bar\n",
            "file:foo_mmap bar\n",
            "file-foo_mmap bar mmap\n",
        )
        .as_bytes()
    );

    // AC6: `-m 2 -A 2 foo m2.txt`
    let out = run_libra_command(&["grep", "-m", "2", "-A", "2", "foo", "m2.txt"], &repo);
    assert_cli_success(&out, "GR-19 AC6");
    assert_eq!(
        out.stdout,
        b"m2.txt:foo 1\nm2.txt:foo 2\nm2.txt-foo 3\nm2.txt-x\n"
    );

    // AC7: `-A3 --max-count 1 foo_mmap`
    let out = run_libra_command(&["grep", "-A3", "--max-count", "1", "foo_mmap"], &repo);
    assert_cli_success(&out, "GR-19 AC7");
    assert_eq!(
        out.stdout,
        concat!(
            "file:foo_mmap bar\n",
            "file-foo_mmap bar mmap\n",
            "file-foo mmap bar_mmap\n",
            "file-foo_mmap bar mmap baz\n",
        )
        .as_bytes()
    );

    // AC8: `--max-count 1 --context 1 -e o -- hello.*`
    let out = run_libra_command(
        &[
            "grep",
            "--max-count",
            "1",
            "--context",
            "1",
            "-e",
            "o",
            "--",
            "hello.*",
        ],
        &repo,
    );
    assert_cli_success(&out, "GR-19 AC8");
    assert_eq!(
        out.stdout,
        concat!(
            "hello.c-#include <assert.h>\n",
            "hello.c:#include <stdio.h>\n",
            "hello.c-\n",
            "--\n",
            "hello.ps1:# No-op.\n",
            "hello.ps1-function dummy() {}\n",
        )
        .as_bytes()
    );
}

#[test]
fn max_count_negative_unlimited() {
    // Fixture F20 (GR-20 / #941): negative `--max-count` / `-m` values are unlimited and not numeric context.
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(
        repo.join("file"),
        "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
    )
    .expect("write file");
    fs::write(repo.join("m.txt"), "x1\nqq a\nqq b\nc\nd\nqq e\nz\n").expect("write m.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add F20");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit F20",
    );

    let all_five = concat!(
        "file:foo mmap bar\n",
        "file:foo_mmap bar\n",
        "file:foo_mmap bar mmap\n",
        "file:foo mmap bar_mmap\n",
        "file:foo_mmap bar mmap baz\n",
    )
    .as_bytes();

    // AC1: `--max-count -1 foo`
    let out = run_libra_command(&["grep", "--max-count", "-1", "foo"], &repo);
    assert_cli_success(&out, "GR-20 AC1");
    assert_eq!(out.stdout, all_five);

    // AC2: `-m -1 foo`
    let out = run_libra_command(&["grep", "-m", "-1", "foo"], &repo);
    assert_cli_success(&out, "GR-20 AC2");
    assert_eq!(out.stdout, all_five);

    // AC3: `--max-count=-1 foo`
    let out = run_libra_command(&["grep", "--max-count=-1", "foo"], &repo);
    assert_cli_success(&out, "GR-20 AC3");
    assert_eq!(out.stdout, all_five);

    // AC4: `-m -1 -n qq m.txt` must NOT emit `-C 1` context lines.
    let out = run_libra_command(&["grep", "-m", "-1", "-n", "qq", "m.txt"], &repo);
    assert_cli_success(&out, "GR-20 AC4");
    assert_eq!(out.stdout, b"m.txt:2:qq a\nm.txt:3:qq b\nm.txt:6:qq e\n");

    // AC5: `--max-count -1 zzz` -> exit 1
    let out = run_libra_command(&["grep", "--max-count", "-1", "zzz"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-20 AC5");

    // AC6: `--max-count 0 foo` -> exit 1, empty stdout
    let out = run_libra_command(&["grep", "--max-count", "0", "foo"], &repo);
    assert_eq!(out.status.code(), Some(1), "GR-20 AC6");
    assert!(out.stdout.is_empty(), "GR-20 AC6 stdout must be empty");

    // AC7: `-m -5 foo` -> unlimited
    let out = run_libra_command(&["grep", "-m", "-5", "foo"], &repo);
    assert_cli_success(&out, "GR-20 AC7");
    assert_eq!(out.stdout, all_five);

    // AC8: `--max-count 3 foo` -> first 3 lines only
    let out = run_libra_command(&["grep", "--max-count", "3", "foo"], &repo);
    assert_cli_success(&out, "GR-20 AC8");
    assert_eq!(
        out.stdout,
        b"file:foo mmap bar\nfile:foo_mmap bar\nfile:foo_mmap bar mmap\n"
    );
}

// ---------------------------------------------------------------------------
// PLM-05 (#540) + GAW-09 (#918): assume-unchanged (CE_VALID) + i-t-a grep tests
// ---------------------------------------------------------------------------

#[test]
fn plm05_tc1590_grep_cached_ce_valid_and_skip_worktree() {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("both.txt"), "indexed_needle\n").expect("write both.txt");
    assert_cli_success(&run_libra_command(&["add", "both.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit",
    );

    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "both.txt"], &repo),
        "mark assume-unchanged",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "both.txt"], &repo),
        "mark skip-worktree",
    );
    // Modify worktree so only the index blob matches `indexed_needle`.
    fs::write(repo.join("both.txt"), "worktree_only\n").expect("modify both.txt");

    let cached = run_libra_command(&["grep", "--cached", "indexed_needle"], &repo);
    assert_cli_success(&cached, "grep --cached on CE_VALID + SKIP_WORKTREE");
    assert_eq!(cached.stdout, b"both.txt:indexed_needle\n");
}

#[test]
fn plm05_tc1593_grep_assume_unchanged_skips_worktree() {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("a.txt"), "committed_token\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit",
    );

    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "a.txt"], &repo),
        "mark assume-unchanged",
    );
    fs::write(repo.join("a.txt"), "worktree_only_edit\n").expect("modify a.txt");

    // Worktree-only content must NOT be searched.
    let miss = run_libra_command(&["grep", "worktree_only_edit"], &repo);
    assert_eq!(
        miss.status.code(),
        Some(1),
        "grep must not read worktree edits for assume-unchanged entries"
    );
    assert!(miss.stdout.is_empty());

    // Index blob content IS found (even when worktree file is modified or removed).
    let hit = run_libra_command(&["grep", "committed_token"], &repo);
    assert_cli_success(&hit, "grep finds index blob for assume-unchanged");
    assert_eq!(hit.stdout, b"a.txt:committed_token\n");

    fs::remove_file(repo.join("a.txt")).expect("remove a.txt from worktree");
    let hit_deleted = run_libra_command(&["grep", "committed_token"], &repo);
    assert_cli_success(
        &hit_deleted,
        "grep finds index blob even when worktree deleted",
    );
    assert_eq!(hit_deleted.stdout, b"a.txt:committed_token\n");
}

#[test]
fn gaw09_grep_l_excludes_intent_to_add_and_assume_unchanged() {
    // Upstream t/t7810-grep.sh:
    // "grep does not report i-t-a and assume unchanged with -L"
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("tracked.txt"), "hello\n").expect("write tracked.txt");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &repo),
        "add tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo),
        "commit",
    );

    fs::write(repo.join("ita.txt"), "new content\n").expect("write ita.txt");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "ita.txt"], &repo),
        "add -N ita.txt",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "ita.txt"], &repo),
        "mark ita.txt assume-unchanged",
    );

    let wt_l = run_libra_command(&["grep", "-L", "nonexistent_string"], &repo);
    assert_cli_success(&wt_l, "grep -L without --cached");
    assert_eq!(
        wt_l.stdout, b"tracked.txt\n",
        "grep -L must exclude intent-to-add + assume-unchanged entries"
    );

    let cached_l = run_libra_command(&["grep", "-L", "--cached", "nonexistent_string"], &repo);
    assert_cli_success(&cached_l, "grep -L --cached");
    assert_eq!(
        cached_l.stdout, b"tracked.txt\n",
        "grep -L --cached must also exclude intent-to-add entries"
    );
}

/// LF-02 / PLM-06 AC4: shared nested-repository boundary walker regression test
/// in `grep --untracked` covering valid nested `.git` dir, empty nested `.git`,
/// nested `.git` gitfile, and nested `.libra` repo.
#[test]
fn plm06_lf02_grep_untracked_respects_nested_repository_boundaries() {
    let root_dir = tempdir().expect("tempdir");
    let repo = root_dir.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    fs::write(repo.join("tracked.txt"), "top_needle\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &repo),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo),
        "commit base",
    );
    fs::write(repo.join("untracked_top.txt"), "top_needle\n").unwrap();

    // 1. Valid nested `.git` directory repo.
    fs::create_dir_all(repo.join("nested_git/.git/objects")).unwrap();
    fs::create_dir_all(repo.join("nested_git/.git/refs")).unwrap();
    fs::write(repo.join("nested_git/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(repo.join("nested_git/secret.txt"), "top_needle\n").unwrap();

    // 2. Empty nested `.git` repo.
    fs::create_dir_all(repo.join("empty_git/.git/objects")).unwrap();
    fs::create_dir_all(repo.join("empty_git/.git/refs")).unwrap();
    fs::write(repo.join("empty_git/.git/HEAD"), "ref: refs/heads/main\n").unwrap();

    // 3. Nested `.git` gitfile.
    let ext_gitdir = root_dir.path().join("ext_gitdir");
    fs::create_dir_all(ext_gitdir.join("objects")).unwrap();
    fs::create_dir_all(ext_gitdir.join("refs")).unwrap();
    fs::write(ext_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(repo.join("nested_gitfile")).unwrap();
    fs::write(
        repo.join("nested_gitfile/.git"),
        format!("gitdir: {}\n", ext_gitdir.display()),
    )
    .unwrap();
    fs::write(repo.join("nested_gitfile/secret.txt"), "top_needle\n").unwrap();

    // 4. Nested `.libra` repo.
    let nested_libra = repo.join("nested_libra");
    fs::create_dir_all(&nested_libra).unwrap();
    super::init_repo_via_cli(&nested_libra);
    fs::write(nested_libra.join("secret.txt"), "top_needle\n").unwrap();

    let out = run_libra_command(&["grep", "--untracked", "top_needle"], &repo);
    assert_cli_success(&out, "grep --untracked top_needle");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort();
    assert_eq!(
        lines,
        vec!["tracked.txt:top_needle", "untracked_top.txt:top_needle",],
        "grep --untracked must not descend into nested .git/.libra repositories: {text}"
    );
}

// ============================================================================
// GAW-01 (#535): Real `grep --recurse-submodules`, pattern-type propagation,
// and `SKIP_WORKTREE` index-blob coverage
// ============================================================================

/// GAW-01 AC1/AC2/AC3 (`TC-1584`, `TC-1585`, `TC-1589`):
/// Real `.libra` submodule (SQLite & pure-Redb) testing worktree edits
/// without `--cached` (`TC-1584`), `--cached` ignoring worktree edits (`TC-1585`),
/// `SKIP_WORKTREE` entries searched via index blobs (`TC-1589`), and `<rev>` search.
#[test]
fn gaw01_recurse_submodules_worktree_cached_and_skip_worktree() {
    let root = tempdir().expect("tempdir");
    let super_repo = root.path().join("super");
    fs::create_dir_all(&super_repo).expect("mkdir super");
    super::init_repo_via_cli(&super_repo);
    super::configure_identity_via_cli(&super_repo);

    fs::write(super_repo.join("top.txt"), "shared_token top\n").expect("write top.txt");
    assert_cli_success(
        &run_libra_command(&["add", "top.txt"], &super_repo),
        "add top.txt",
    );

    // Create a populated `.libra` submodule inside `sub/`.
    let sub = super_repo.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    super::init_repo_via_cli(&sub);
    super::configure_identity_via_cli(&sub);
    fs::write(sub.join("a.txt"), "shared_token committed_sub\n").expect("write sub/a.txt");
    fs::write(sub.join("sparse.txt"), "skip_worktree_secret\n").expect("write sub/sparse.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "sparse.txt"], &sub),
        "add sub files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub init", "--no-verify"], &sub),
        "commit sub",
    );
    let sub_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub).stdout)
        .trim()
        .to_string();

    // Register gitlink in superproject and commit.
    let cacheinfo = format!("160000,{sub_oid},sub");
    assert_cli_success(
        &run_libra_command(
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
            &super_repo,
        ),
        "register gitlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_repo),
        "commit super",
    );

    // Mark sub/sparse.txt with SKIP_WORKTREE and delete it from disk (TC-1589).
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "sparse.txt"], &sub),
        "mark sub/sparse.txt skip-worktree",
    );
    fs::remove_file(sub.join("sparse.txt")).expect("remove sub/sparse.txt from disk");

    // Modify sub/a.txt in the working tree without staging (TC-1584 / TC-1585).
    fs::write(sub.join("a.txt"), "shared_token dirty_worktree_edit\n").expect("modify sub/a.txt");

    // TC-1584: without --cached considers submodule worktree modifications.
    let wt_hit = run_libra_command(
        &["grep", "--recurse-submodules", "dirty_worktree_edit"],
        &super_repo,
    );
    assert_cli_success(&wt_hit, "TC-1584 worktree edit found");
    assert_eq!(
        wt_hit.stdout,
        b"sub/a.txt:shared_token dirty_worktree_edit\n"
    );

    let wt_miss = run_libra_command(
        &["grep", "--recurse-submodules", "committed_sub"],
        &super_repo,
    );
    assert_eq!(
        wt_miss.status.code(),
        Some(1),
        "TC-1584 old text not in dirty worktree"
    );

    // TC-1585: with --cached ignores worktree modifications and searches index blobs.
    let cached_miss = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "--cached",
            "dirty_worktree_edit",
        ],
        &super_repo,
    );
    assert_eq!(
        cached_miss.status.code(),
        Some(1),
        "TC-1585 --cached must ignore uncommitted submodule worktree edits"
    );

    let cached_hit = run_libra_command(
        &["grep", "--recurse-submodules", "--cached", "committed_sub"],
        &super_repo,
    );
    assert_cli_success(
        &cached_hit,
        "TC-1585 --cached finds staged submodule content",
    );
    assert_eq!(cached_hit.stdout, b"sub/a.txt:shared_token committed_sub\n");

    // TC-1589: --recurse-submodules --cached searches SKIP_WORKTREE index blobs.
    let skip_cached = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "--cached",
            "skip_worktree_secret",
        ],
        &super_repo,
    );
    assert_cli_success(&skip_cached, "TC-1589 --cached finds SKIP_WORKTREE blob");
    assert_eq!(skip_cached.stdout, b"sub/sparse.txt:skip_worktree_secret\n");

    // Worktree grep also falls back to index blob for absent SKIP_WORKTREE entries.
    let skip_wt = run_libra_command(
        &["grep", "--recurse-submodules", "skip_worktree_secret"],
        &super_repo,
    );
    assert_cli_success(&skip_wt, "worktree grep falls back to SKIP_WORKTREE blob");
    assert_eq!(skip_wt.stdout, b"sub/sparse.txt:skip_worktree_secret\n");

    // Revision search (`HEAD`) prefixes with `HEAD:sub/...`.
    let rev_hit = run_libra_command(
        &["grep", "--recurse-submodules", "committed_sub", "HEAD"],
        &super_repo,
    );
    assert_cli_success(&rev_hit, "rev grep finds submodule committed blob");
    assert_eq!(
        rev_hit.stdout,
        b"HEAD:sub/a.txt:shared_token committed_sub\n"
    );
}

/// GAW-01 AC4 (`TC-1640`): pattern-type options (`-E`, `-F`, `-G`, `-P`),
/// `-i`, `-w`, `-v`, `-c`, `-l`, `-L`, `-n`, `--column`, and boolean
/// expressions propagate into populated submodules.
#[test]
fn gaw01_tc1640_recurse_submodules_propagates_pattern_types_and_flags() {
    let root = tempdir().expect("tempdir");
    let super_repo = root.path().join("super");
    fs::create_dir_all(&super_repo).expect("mkdir super");
    super::init_repo_via_cli(&super_repo);
    super::configure_identity_via_cli(&super_repo);
    fs::write(super_repo.join("root.txt"), "root line\n").expect("write root.txt");
    assert_cli_success(
        &run_libra_command(&["add", "root.txt"], &super_repo),
        "add root.txt",
    );

    let sub = super_repo.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    super::init_repo_via_cli(&sub);
    super::configure_identity_via_cli(&sub);
    fs::write(sub.join("pat.txt"), "(foo|bar)\nfoo\nFOO_BAR\nalpha beta\n")
        .expect("write sub/pat.txt");
    assert_cli_success(
        &run_libra_command(&["add", "pat.txt"], &sub),
        "add sub/pat.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub pat", "--no-verify"], &sub),
        "commit sub",
    );
    let sub_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub_oid},sub"),
            ],
            &super_repo,
        ),
        "add gitlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "super", "--no-verify"], &super_repo),
        "commit super",
    );

    // -E (ERE): alternation matches `foo` and `(foo|bar)`
    let ere = run_libra_command(
        &["grep", "--recurse-submodules", "-E", "^(foo|baz)$"],
        &super_repo,
    );
    assert_cli_success(&ere, "TC-1640 -E in submodule");
    assert_eq!(ere.stdout, b"sub/pat.txt:foo\n");

    // -F (fixed strings): literal `(foo|bar)` matches only line 1
    let fixed = run_libra_command(
        &["grep", "--recurse-submodules", "-F", "(foo|bar)"],
        &super_repo,
    );
    assert_cli_success(&fixed, "TC-1640 -F in submodule");
    assert_eq!(fixed.stdout, b"sub/pat.txt:(foo|bar)\n");

    // -G (BRE): `\(foo\)` matches `foo`
    let bre = run_libra_command(
        &["grep", "--recurse-submodules", "-G", "^\\(foo\\)$"],
        &super_repo,
    );
    assert_cli_success(&bre, "TC-1640 -G in submodule");
    assert_eq!(bre.stdout, b"sub/pat.txt:foo\n");

    // -P (PCRE): lookahead matches `alpha` only when followed by ` beta`
    let pcre = run_libra_command(
        &["grep", "--recurse-submodules", "-P", "alpha(?= beta)"],
        &super_repo,
    );
    assert_cli_success(&pcre, "TC-1640 -P in submodule");
    assert_eq!(pcre.stdout, b"sub/pat.txt:alpha beta\n");

    // -n --column -i -w + boolean --and
    let flags = run_libra_command(
        &[
            "grep",
            "--recurse-submodules",
            "-n",
            "--column",
            "-i",
            "-w",
            "-e",
            "alpha",
            "--and",
            "-e",
            "BETA",
        ],
        &super_repo,
    );
    assert_cli_success(&flags, "TC-1640 flags + boolean expr in submodule");
    assert_eq!(flags.stdout, b"sub/pat.txt:4:1:alpha beta\n");

    // -c and -L
    let count = run_libra_command(
        &["grep", "--recurse-submodules", "-c", "alpha"],
        &super_repo,
    );
    assert_cli_success(&count, "-c in submodule");
    assert_eq!(count.stdout, b"sub/pat.txt:1\n");

    let without = run_libra_command(
        &["grep", "--recurse-submodules", "-L", "alpha"],
        &super_repo,
    );
    assert_cli_success(&without, "-L across super + submodule");
    assert_eq!(without.stdout, b"root.txt\n");
}

/// GAW-01 AC1: nested submodules (`sub/nested/deep.txt`), `.git` submodules,
/// and absorbed `gitdir:` pointer submodules all search cleanly.
#[test]
fn gaw01_recurse_submodules_nested_and_git_submodules() {
    let root = tempdir().expect("tempdir");
    let super_repo = root.path().join("super");
    fs::create_dir_all(&super_repo).expect("mkdir super");
    super::init_repo_via_cli(&super_repo);
    super::configure_identity_via_cli(&super_repo);
    fs::write(super_repo.join("top.txt"), "top\n").expect("write top");
    assert_cli_success(
        &run_libra_command(&["add", "top.txt"], &super_repo),
        "add top",
    );

    // 1. Two-level nested `.libra` submodule: `sub/nested/deep.txt`
    let sub = super_repo.join("sub");
    fs::create_dir_all(&sub).expect("mkdir sub");
    super::init_repo_via_cli(&sub);
    super::configure_identity_via_cli(&sub);
    let nested = sub.join("nested");
    fs::create_dir_all(&nested).expect("mkdir nested");
    super::init_repo_via_cli(&nested);
    super::configure_identity_via_cli(&nested);
    fs::write(nested.join("deep.txt"), "deep_needle\n").expect("write deep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "deep.txt"], &nested),
        "add deep.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested init", "--no-verify"], &nested),
        "commit nested",
    );
    let nested_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &nested).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{nested_oid},nested"),
            ],
            &sub,
        ),
        "register nested gitlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub with nested", "--no-verify"], &sub),
        "commit sub",
    );
    let sub_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub_oid},sub"),
            ],
            &super_repo,
        ),
        "register sub gitlink",
    );

    // 2. Real `.git` submodule alongside `.libra` submodule (created via `git`).
    let git_sub = super_repo.join("gitsub");
    fs::create_dir_all(&git_sub).expect("mkdir gitsub");
    let git_init = std::process::Command::new("git")
        .current_dir(&git_sub)
        .args(["init", "-q"])
        .output()
        .expect("git init gitsub");
    assert!(git_init.status.success(), "git init gitsub");
    let _ = std::process::Command::new("git")
        .current_dir(&git_sub)
        .args(["config", "user.name", "Test"])
        .output();
    let _ = std::process::Command::new("git")
        .current_dir(&git_sub)
        .args(["config", "user.email", "test@example.com"])
        .output();
    fs::write(git_sub.join("g.txt"), "deep_needle from git\n").expect("write g.txt");
    assert!(
        std::process::Command::new("git")
            .current_dir(&git_sub)
            .args(["add", "g.txt"])
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .current_dir(&git_sub)
            .args(["commit", "-q", "-m", "init gitsub"])
            .status()
            .expect("git commit")
            .success()
    );
    let git_oid = String::from_utf8_lossy(
        &std::process::Command::new("git")
            .current_dir(&git_sub)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("git rev-parse")
            .stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{git_oid},gitsub"),
            ],
            &super_repo,
        ),
        "register gitsub gitlink",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "super with nested and git", "--no-verify"],
            &super_repo,
        ),
        "commit super",
    );

    // Worktree, --cached, and HEAD revision modes all find BOTH nested `.libra`
    // and `.git` submodule matches!
    let wt = run_libra_command(
        &["grep", "--recurse-submodules", "deep_needle"],
        &super_repo,
    );
    assert_cli_success(&wt, "nested + git worktree grep");
    assert_eq!(
        wt.stdout,
        b"gitsub/g.txt:deep_needle from git\nsub/nested/deep.txt:deep_needle\n"
    );

    let cached = run_libra_command(
        &["grep", "--recurse-submodules", "--cached", "deep_needle"],
        &super_repo,
    );
    assert_cli_success(&cached, "nested + git --cached grep");
    assert_eq!(
        cached.stdout,
        b"gitsub/g.txt:deep_needle from git\nsub/nested/deep.txt:deep_needle\n"
    );

    let rev = run_libra_command(
        &["grep", "--recurse-submodules", "deep_needle", "HEAD"],
        &super_repo,
    );
    assert_cli_success(&rev, "nested + git HEAD grep");
    assert_eq!(
        rev.stdout,
        b"HEAD:gitsub/g.txt:deep_needle from git\nHEAD:sub/nested/deep.txt:deep_needle\n"
    );
}

/// GAW-01 security guard: symlinked submodule paths fail closed without
/// following outside the repository working tree.
#[cfg(unix)]
#[test]
fn gaw01_recurse_submodules_rejects_symlink_traversal() {
    let root = tempdir().expect("tempdir");
    let outside = root.path().join("outside-sub");
    fs::create_dir_all(&outside).expect("mkdir outside");
    super::init_repo_via_cli(&outside);
    super::configure_identity_via_cli(&outside);
    fs::write(outside.join("secret.txt"), "leaked_secret\n").expect("write secret.txt");
    assert_cli_success(
        &run_libra_command(&["add", "secret.txt"], &outside),
        "add secret",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "secret", "--no-verify"], &outside),
        "commit secret",
    );
    let out_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &outside).stdout)
            .trim()
            .to_string();

    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("a.txt"), "safe\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a.txt");
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{out_oid},evil_sub"),
            ],
            &repo,
        ),
        "add gitlink evil_sub",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add evil_sub", "--no-verify"], &repo),
        "commit",
    );
    std::os::unix::fs::symlink(&outside, repo.join("evil_sub")).expect("symlink evil_sub");

    let out = run_libra_command(&["grep", "--recurse-submodules", "leaked_secret"], &repo);
    assert!(
        !out.status.success(),
        "symlinked submodule must fail closed, stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stdout.is_empty(),
        "symlinked submodule must never leak file contents"
    );
}
