//! Tests diff command across commits, stage, and working tree with algorithm and pathspec options.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, io::Write};

use clap::Parser;
use libra::{
    command::diff::{self, DiffArgs},
    utils::{output::OutputConfig, pager::LIBRA_PAGER_ENV},
};

use super::*;

#[test]
fn test_diff_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["diff"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_diff_json_output_includes_file_stats() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["--json", "diff"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "diff");
    assert_eq!(json["data"]["files_changed"], 1);
    assert_eq!(json["data"]["files"][0]["path"], "tracked.txt");
    assert!(json["data"]["files"][0]["hunks"].as_array().is_some());
}

#[test]
fn test_diff_two_dot_range_positional() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("a.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("a.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // `diff A..B` (positional two-dot range) should diff the two commits.
    let out = run_libra_command(&["diff", &format!("{c1}..{c2}")], p);
    assert_cli_success(&out, "diff A..B");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("a.txt"),
        "diff A..B should mention a.txt: {stdout}"
    );
    assert!(
        stdout.contains("one") && stdout.contains("two"),
        "diff A..B should show the one->two change: {stdout}"
    );
}

#[test]
fn test_diff_machine_output_is_single_line_json() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["--machine", "diff"], repo.path());
    assert_cli_success(&output, "machine diff");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine output should be exactly one non-empty line, got: {stdout}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(non_empty_lines[0]).expect("machine output should be valid JSON");
    assert_eq!(parsed["command"], "diff");
    assert_eq!(parsed["data"]["files_changed"], 1);
}

#[test]
fn test_diff_reports_tracked_files_inside_ignored_directories() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join(".libraignore"), "target/\n").unwrap();
    fs::create_dir_all(repo.path().join("target")).unwrap();
    fs::write(repo.path().join("target/tracked.txt"), "tracked\n").unwrap();

    let add = run_libra_command(
        &["add", "-f", ".libraignore", "target/tracked.txt"],
        repo.path(),
    );
    assert_cli_success(&add, "force-add tracked file under ignored directory");
    let commit = run_libra_command(
        &[
            "commit",
            "-m",
            "track ignored directory file",
            "--no-verify",
        ],
        repo.path(),
    );
    assert_cli_success(&commit, "commit ignored directory fixture");

    fs::write(repo.path().join("target/tracked.txt"), "tracked\nupdated\n").unwrap();
    fs::write(repo.path().join("target/untracked.txt"), "ignored\n").unwrap();

    let output = run_libra_command(&["diff", "--name-only"], repo.path());
    assert_cli_success(&output, "diff ignored directory tracked file");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "target/tracked.txt"
    );
}

#[test]
fn test_diff_human_scan_progress_is_deferred_and_tty_gated() {
    // Issue #466: the `Scanning working tree ...` hint is a liveness cue, not
    // startup noise. A fast (~30 ms) scan must print nothing — even on a TTY
    // under auto/text — and redirected stderr (CI/`2>&1`) must never receive
    // it, matching git's output conventions.
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    // Default auto mode with stderr captured (the run_libra_command pipe is
    // not a TTY): the line must not appear at all.
    let output = run_libra_command(&["diff", "--name-only"], repo.path());
    assert_cli_success(&output, "auto redirected worktree diff");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Scanning working tree"),
        "auto mode with redirected stderr must stay silent, got: {stderr}"
    );

    // Explicit --progress=text is TTY-worthy but still quiet-period deferred:
    // a fast scan finishes before the hint would ever be shown.
    let output = run_libra_command(&["--progress=text", "diff", "--name-only"], repo.path());
    assert_cli_success(&output, "text progress worktree diff");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Scanning working tree"),
        "fast scans must not emit the liveness hint (2s quiet period), got: {stderr}"
    );
}

/// Issue #466 regression: the worktree scan runs on the blocking pool when
/// the liveness hint is enabled (explicit `--progress=text`), and the hash
/// kind lives in a git-internal THREAD-LOCAL seeded on the main thread. The
/// pool thread must re-seed it, or SHA-256 repositories re-hash every
/// stat-miss file with SHA-1 and a touched-but-identical file is spuriously
/// reported modified. Deleting the re-seed in `race_scan_with_hint`'s
/// spawn_blocking closure makes this test fail.
#[test]
fn test_diff_sha256_stat_miss_on_blocking_scan_reports_clean() {
    let repo = tempfile::tempdir().unwrap();
    let init = run_libra_command(&["init", "--object-format", "sha256"], repo.path());
    assert_cli_success(&init, "init sha256 repo");

    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("tracked.txt"), "tracked\n").unwrap();
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add tracked file");
    let commit = run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path());
    assert_cli_success(&commit, "initial commit");

    // Force a stat miss: same bytes, fresh mtime (the index stat fast-path
    // misses, so the scan must re-hash the content on the pool thread).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let original = fs::read(repo.path().join("tracked.txt")).unwrap();
    fs::write(repo.path().join("tracked.txt"), original).unwrap();

    let output = run_libra_command(&["--progress=text", "diff", "--name-only"], repo.path());
    assert_cli_success(&output, "sha256 diff via blocking scan");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "touched-but-identical file must not be reported modified: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Scanning working tree"),
        "fast scan must stay silent: {stderr}"
    );
}

#[test]
fn test_diff_progress_none_suppresses_scan_progress() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["--progress=none", "diff", "--name-only"], repo.path());
    assert_cli_success(&output, "diff with progress disabled");

    assert!(
        output.stderr.is_empty(),
        "explicit --progress=none should suppress scan progress, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_diff_non_default_algorithm_executes() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["diff", "--algorithm", "patience"], repo.path());
    assert_cli_success(&output, "diff --algorithm patience");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("diff --git"),
        "non-default algorithm should emit a patch: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_diff_empty_output_does_not_initialize_pager() {
    if cfg!(windows) {
        return;
    }

    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let missing_bin_dir = tempdir().unwrap();
    let _path = test::ScopedEnvVar::set("PATH", missing_bin_dir.path());
    let _git_pager = test::ScopedEnvVar::unset("GIT_PAGER");
    let _env_pager = test::ScopedEnvVar::unset("PAGER");
    let _pager = test::ScopedEnvVar::set(LIBRA_PAGER_ENV, "always");

    let args = DiffArgs::try_parse_from(["libra"]).unwrap();
    let result = diff::execute_safe(args, &OutputConfig::default()).await;
    assert!(
        result.is_ok(),
        "empty diff should not initialize pager: {result:?}"
    );
}

#[test]
fn test_diff_name_only_and_name_status_flags_render_cli_output() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let name_only = run_libra_command(&["diff", "--name-only"], repo.path());
    assert_cli_success(&name_only, "diff --name-only");
    assert_eq!(
        String::from_utf8_lossy(&name_only.stdout).trim(),
        "tracked.txt"
    );

    let name_status = run_libra_command(&["diff", "--name-status"], repo.path());
    assert_cli_success(&name_status, "diff --name-status");
    assert_eq!(
        String::from_utf8_lossy(&name_status.stdout).trim(),
        "M\ttracked.txt"
    );
}

#[test]
fn test_diff_numstat_and_stat_flags_render_cli_output() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let numstat = run_libra_command(&["diff", "--numstat"], repo.path());
    assert_cli_success(&numstat, "diff --numstat");
    assert_eq!(
        String::from_utf8_lossy(&numstat.stdout).trim(),
        "1\t0\ttracked.txt"
    );

    let stat = run_libra_command(&["diff", "--stat"], repo.path());
    assert_cli_success(&stat, "diff --stat");
    let stat_stdout = String::from_utf8_lossy(&stat.stdout);
    assert!(
        stat_stdout.contains("tracked.txt | 1 +"),
        "expected per-file stat line, got: {stat_stdout}"
    );
    assert!(
        stat_stdout.contains("1 file changed, 1 insertion(+)")
            && !stat_stdout.contains("0 deletions(-)"),
        "expected stat summary, got: {stat_stdout}"
    );
}

#[test]
fn test_diff_quiet_uses_exit_code_to_signal_changes() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["--quiet", "diff"], repo.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_diff_quiet_with_output_file_still_returns_exit_code_1() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();
    let output_file = repo.path().join("captured.diff");
    let output_path = output_file.to_str().unwrap();

    let output = run_libra_command(&["--quiet", "diff", "--output", output_path], repo.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let written = fs::read_to_string(&output_file).unwrap();
    assert!(
        written.contains("diff --git"),
        "expected diff output file to be written, got: {written}"
    );
}

#[test]
fn test_diff_json_ignores_output_file_flag() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();
    let output_file = repo.path().join("ignored.diff");
    let output_path = output_file.to_str().unwrap();

    let output = run_libra_command(&["--json", "diff", "--output", output_path], repo.path());
    assert_cli_success(&output, "json diff with output flag");
    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "diff");
    assert!(
        !output_file.exists(),
        "--output should be ignored in JSON mode, but {:?} was created",
        output_file
    );
}

#[test]
fn test_diff_status_detection_ignores_patch_body_text() {
    let repo = create_committed_repo_via_cli();
    fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nnew file mode 100644\ndeleted file mode 100644\n",
    )
    .unwrap();

    let name_status = run_libra_command(&["diff", "--name-status"], repo.path());
    assert_cli_success(&name_status, "diff --name-status");
    assert_eq!(
        String::from_utf8_lossy(&name_status.stdout).trim(),
        "M\ttracked.txt"
    );

    let json = run_libra_command(&["--json", "diff"], repo.path());
    assert_cli_success(&json, "diff --json");
    let json = parse_json_stdout(&json);
    assert_eq!(json["data"]["files"][0]["path"], "tracked.txt");
    assert_eq!(json["data"]["files"][0]["status"], "modified");
}

#[test]
fn test_diff_stats_count_hunk_lines_that_start_with_header_prefixes() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\n---gone\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add_output, "add tracked.txt");
    let commit_output =
        run_libra_command(&["commit", "-m", "seed header-like content"], repo.path());
    assert_cli_success(&commit_output, "commit seed header-like content");

    fs::write(repo.path().join("tracked.txt"), "+++added\n").unwrap();

    let numstat = run_libra_command(&["diff", "--numstat"], repo.path());
    assert_cli_success(&numstat, "diff --numstat");
    assert_eq!(
        String::from_utf8_lossy(&numstat.stdout).trim(),
        "1\t2\ttracked.txt"
    );

    let stat = run_libra_command(&["diff", "--stat"], repo.path());
    assert_cli_success(&stat, "diff --stat");
    let stat_stdout = String::from_utf8_lossy(&stat.stdout);
    assert!(
        stat_stdout.contains("tracked.txt | 3 +--"),
        "expected stat output to count header-like hunk lines, got: {stat_stdout}"
    );
    assert!(
        stat_stdout.contains("1 file changed, 1 insertion(+), 2 deletions(-)"),
        "expected stat summary to count header-like hunk lines, got: {stat_stdout}"
    );

    let json = run_libra_command(&["--json", "diff"], repo.path());
    assert_cli_success(&json, "diff --json");
    let json = parse_json_stdout(&json);
    assert_eq!(json["data"]["files"][0]["insertions"], 1);
    assert_eq!(json["data"]["files"][0]["deletions"], 2);
    assert_eq!(json["data"]["total_insertions"], 1);
    assert_eq!(json["data"]["total_deletions"], 2);
}

#[test]
fn test_diff_added_and_deleted_files_use_dev_null_headers() {
    let repo = create_committed_repo_via_cli();

    // Since P1-03 the default diff matches Git: untracked files are NOT part
    // of it. A staged new file shows the /dev/null old header via --staged.
    fs::write(repo.path().join("added.txt"), "added\n").unwrap();
    let untracked = run_libra_command(&["diff"], repo.path());
    assert_cli_success(&untracked, "diff with untracked file");
    let untracked_stdout = String::from_utf8_lossy(&untracked.stdout);
    assert!(
        !untracked_stdout.contains("added.txt"),
        "untracked files must not appear in the default diff, got: {untracked_stdout}"
    );

    let add = run_libra_command(&["add", "added.txt"], repo.path());
    assert_cli_success(&add, "stage added file");
    let added = run_libra_command(&["diff", "--staged"], repo.path());
    assert_cli_success(&added, "diff staged added file");
    let added_stdout = String::from_utf8_lossy(&added.stdout);
    assert!(
        added_stdout.contains("--- /dev/null"),
        "expected staged added file diff to use /dev/null old header, got: {added_stdout}"
    );
    assert!(
        added_stdout.contains("+++ b/added.txt"),
        "expected staged added file diff to use b/ path in new header, got: {added_stdout}"
    );

    fs::remove_file(repo.path().join("tracked.txt")).unwrap();
    let deleted = run_libra_command(&["diff"], repo.path());
    assert_cli_success(&deleted, "diff deleted file");
    let deleted_stdout = String::from_utf8_lossy(&deleted.stdout);
    assert!(
        deleted_stdout.contains("--- a/tracked.txt"),
        "expected deleted file diff to use a/ path in old header, got: {deleted_stdout}"
    );
    assert!(
        deleted_stdout.contains("+++ /dev/null"),
        "expected deleted file diff to use /dev/null new header, got: {deleted_stdout}"
    );
}

/// Helper function to create a file with content.
fn create_file(path: &str, content: &str) {
    let mut file = fs::File::create(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

/// Helper function to modify a file with new content.
fn modify_file(path: &str, content: &str) {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff command immediately after libra init (empty repository scenario).
/// This tests the edge case where there are no commits and no staged changes.
async fn test_diff_after_init() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = ChangeDirGuard::new(test_dir.path());

    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--output", output_str]);
    diff::execute(args).await;

    // Since P1-03 the default diff matches Git: untracked files are NOT part
    // of it, and an empty repository diffs empty.
    let content = fs::read_to_string(&output_file).unwrap_or_default();
    assert!(
        content.trim().is_empty(),
        "an empty repository's default diff must be empty (untracked files \
         excluded since P1-03), got: {content}"
    );

    // Once staged, the file appears with the /dev/null old header via --staged.
    fs::write(test_dir.path().join("staged.txt"), "staged\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("staged.txt")],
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
    let staged_file = output_dir.path().join("diff_staged_output.txt");
    let staged_str = staged_file.to_str().unwrap();
    let staged_args = DiffArgs::parse_from(["diff", "--staged", "--output", staged_str]);
    diff::execute(staged_args).await;
    let staged_content = fs::read_to_string(&staged_file).unwrap_or_default();
    assert!(
        staged_content.contains("diff --git a/staged.txt b/staged.txt"),
        "staged file must be visible in diff --staged, got: {staged_content}"
    );
    assert!(
        staged_content.contains("+staged"),
        "staged content expected in diff --staged, got: {staged_content}"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests the basic diff functionality between working directory and HEAD.
async fn test_basic_diff() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    create_file("file1.txt", "Initial content\nLine 2\nLine 3\n");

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

    // Create initial commit
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Modify the file
    modify_file("file1.txt", "Modified content\nLine 2\nLine 3 changed\n");

    // Run diff command with output to file to avoid pager
    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--algorithm", "histogram", "--output", output_str]);
    diff::execute(args).await;

    let content = fs::read_to_string(&output_file).unwrap();
    assert!(
        content.contains("diff --git"),
        "Output should contain diff header"
    );
    assert!(
        content.contains("-Initial content"),
        "Output should show removed line"
    );
    assert!(
        content.contains("+Modified content"),
        "Output should show added line"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff with staged changes
async fn test_diff_staged() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and add it to index
    create_file("file1.txt", "Initial content\nLine 2\nLine 3\n");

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

    // Create initial commit
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Modify the file and stage it
    modify_file("file1.txt", "Modified content\nLine 2\nLine 3 changed\n");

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

    // Modify the file again (so working dir differs from staged)
    modify_file(
        "file1.txt",
        "Modified content again\nLine 2\nLine 3 changed again\n",
    );

    // Run diff command with --staged flag, output to file to avoid pager
    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();
    let args = DiffArgs::parse_from([
        "diff",
        "--staged",
        "--algorithm",
        "histogram",
        "--output",
        output_str,
    ]);
    diff::execute(args).await;

    let content = fs::read_to_string(&output_file).unwrap();
    assert!(
        content.contains("diff --git"),
        "Staged diff should contain diff header"
    );
    assert!(
        content.contains("-Initial content"),
        "Staged diff should show removed line"
    );
    assert!(
        content.contains("+Modified content"),
        "Staged diff should show added line"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff between two specific commits
async fn test_diff_between_commits() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and make initial commit
    create_file("file1.txt", "Initial content\nLine 2\nLine 3\n");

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

    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Get the first commit hash
    let first_commit = Head::current_commit().await.unwrap();

    // Modify file and create a second commit
    modify_file("file1.txt", "Modified content\nLine 2\nLine 3 changed\n");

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

    commit::execute(CommitArgs {
        message: Some("Second commit".to_string()),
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

    // Get the second commit hash
    let second_commit = Head::current_commit().await.unwrap();

    // Run diff command comparing the two commits, output to file to avoid pager
    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();
    let args = DiffArgs::parse_from([
        "diff",
        "--old",
        &first_commit.to_string(),
        "--new",
        &second_commit.to_string(),
        "--algorithm",
        "histogram",
        "--output",
        output_str,
    ]);
    diff::execute(args).await;

    let content = fs::read_to_string(&output_file).unwrap();
    assert!(
        content.contains("diff --git"),
        "Commit diff should contain diff header"
    );
    assert!(
        content.contains("-Initial content"),
        "Commit diff should show removed line"
    );
    assert!(
        content.contains("+Modified content"),
        "Commit diff should show added line"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff with specific file path
async fn test_diff_with_pathspec() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create multiple files and commit them
    create_file("file1.txt", "File 1 content\nLine 2\nLine 3\n");
    create_file("file2.txt", "File 2 content\nLine 2\nLine 3\n");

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

    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Modify both files
    modify_file("file1.txt", "File 1 modified\nLine 2\nLine 3 changed\n");
    modify_file("file2.txt", "File 2 modified\nLine 2\nLine 3 changed\n");

    // Run diff command with specific file path, output to file to avoid pager
    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();
    let args = DiffArgs::parse_from([
        "diff",
        "--algorithm",
        "histogram",
        "--output",
        output_str,
        "file1.txt",
    ]);
    diff::execute(args).await;

    let content = fs::read_to_string(&output_file).unwrap();
    assert!(
        content.contains("diff --git"),
        "Pathspec diff should contain diff header"
    );
    assert!(
        content.contains("file1.txt"),
        "Pathspec diff should reference file1.txt"
    );
    // file2.txt should NOT appear in the output since we filtered by pathspec
    assert!(
        !content.contains("file2.txt"),
        "Pathspec diff should not contain file2.txt"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff with output to a file
async fn test_diff_output_to_file() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file and commit it
    create_file("file1.txt", "Initial content\nLine 2\nLine 3\n");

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

    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Modify the file
    modify_file("file1.txt", "Modified content\nLine 2\nLine 3 changed\n");

    // Output file path outside the repo
    let output_file = output_dir.path().join("diff_output.txt");
    let output_str = output_file.to_str().unwrap();

    // Run diff command with output to file
    let args = DiffArgs::parse_from(["diff", "--algorithm", "histogram", "--output", output_str]);
    diff::execute(args).await;

    // Verify the output file exists
    assert!(
        fs::metadata(&output_file).is_ok(),
        "Output file should exist"
    );

    // Read the file content to make sure it contains diff output
    let content = fs::read_to_string(&output_file).unwrap();
    assert!(
        content.contains("diff --git"),
        "Output should contain diff header"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests diff with different algorithms
async fn test_diff_algorithms() {
    let test_dir = tempdir().unwrap();
    let output_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file with some content to make a non-trivial diff
    create_file(
        "file1.txt",
        "#include <stdio.h>\n\nvoid alpha() {\n    int i = 0;\n    one();\n    return;\n}\n\nvoid drop_me() {\n    int i = 0;\n    two();\n    return;\n}\n",
    );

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

    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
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

    // Make complex changes to test different algorithms
    modify_file(
        "file1.txt",
        "#include <stdio.h>\n\nvoid beta() {\n    int i = 0;\n    three();\n    return;\n}\n\nvoid alpha() {\n    int i = 0;\n    four();\n    return;\n}\n",
    );

    // Every named backend must execute, and the readability-oriented Patience
    // backend must not silently reuse Myers on this reordered-function fixture.
    let myers_file = output_dir.path().join("myers_diff.txt");
    let myers_str = myers_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--algorithm", "myers", "--output", myers_str]);
    diff::execute_safe(args, &OutputConfig::default())
        .await
        .expect("Myers backend should execute");

    let myers_min_file = output_dir.path().join("myersMinimal_diff.txt");
    let myers_min_str = myers_min_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--minimal", "--output", myers_min_str]);
    diff::execute_safe(args, &OutputConfig::default())
        .await
        .expect("minimal Myers backend should execute");

    let patience_file = output_dir.path().join("patience_diff.txt");
    let patience_str = patience_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--patience", "--output", patience_str]);
    diff::execute_safe(args, &OutputConfig::default())
        .await
        .expect("Patience backend should execute");

    let histogram_file = output_dir.path().join("histogram_diff.txt");
    let histogram_str = histogram_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--histogram", "--output", histogram_str]);
    diff::execute_safe(args, &OutputConfig::default())
        .await
        .expect("Histogram backend should execute");

    let anchored_file = output_dir.path().join("anchored_diff.txt");
    let anchored_str = anchored_file.to_str().unwrap();
    let args = DiffArgs::parse_from(["diff", "--anchored=void alpha", "--output", anchored_str]);
    diff::execute_safe(args, &OutputConfig::default())
        .await
        .expect("Anchored backend should execute");

    let myers = fs::read_to_string(&myers_file).unwrap();
    let myers_min = fs::read_to_string(&myers_min_file).unwrap();
    let patience = fs::read_to_string(&patience_file).unwrap();
    let histogram = fs::read_to_string(&histogram_file).unwrap();
    let anchored = fs::read_to_string(&anchored_file).unwrap();
    assert_eq!(myers_min, myers, "minimal uses the exact Myers edit script");
    assert_ne!(patience, myers, "Patience must use different anchors here");
    assert!(histogram.contains("diff --git"), "Histogram emits a patch");
    assert!(
        anchored.lines().any(|line| line == " void alpha() {"),
        "Anchored keeps the selected unique line as context:\n{anchored}"
    );
}

#[test]
fn test_diff_summary_lists_creates_and_deletes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Commit a file we will later delete.
    std::fs::write(p.join("old.txt"), "old\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add old.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed", "--no-verify"], p),
        "commit seed",
    );

    // Stage a created file and a deletion.
    std::fs::write(p.join("new.txt"), "new\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.txt"], p), "add new.txt");
    std::fs::remove_file(p.join("old.txt")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "stage deletion");

    let out = run_libra_command(&["diff", "--cached", "--summary"], p);
    assert_cli_success(&out, "diff --cached --summary");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.lines().any(|l| l == " create mode 100644 new.txt"),
        "summary lists the created file in git's format: {s:?}"
    );
    assert!(
        s.lines().any(|l| l == " delete mode 100644 old.txt"),
        "summary lists the deleted file in git's format: {s:?}"
    );
}

#[test]
fn test_diff_shortstat_exit_code_and_no_patch() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "tracked\nupdated line\n").unwrap();

    // --shortstat: just the trailing summary line (no per-file rows).
    let ss = run_libra_command(&["diff", "--shortstat"], p);
    assert!(ss.status.success(), "shortstat exits 0 without --exit-code");
    let s = String::from_utf8_lossy(&ss.stdout);
    assert!(s.contains("1 file changed"), "shortstat summary: {s:?}");
    assert!(
        !s.contains(" | "),
        "shortstat omits the per-file rows: {s:?}"
    );
    assert_eq!(
        s.lines().filter(|l| !l.trim().is_empty()).count(),
        1,
        "shortstat is a single line: {s:?}"
    );

    // --exit-code: still prints the diff, but exits 1 when there are changes.
    let ec = run_libra_command(&["diff", "--exit-code"], p);
    assert_eq!(ec.status.code(), Some(1), "exit-code is 1 when changed");
    assert!(
        !String::from_utf8_lossy(&ec.stdout).trim().is_empty(),
        "--exit-code still prints the diff body"
    );

    // -s / --no-patch: suppress the body; exit 0 without --exit-code.
    let no_patch = run_libra_command(&["diff", "-s"], p);
    assert!(no_patch.status.success(), "--no-patch exits 0 on its own");
    assert!(
        String::from_utf8_lossy(&no_patch.stdout).trim().is_empty(),
        "--no-patch suppresses the diff body"
    );

    // -s --exit-code: no body, exit 1.
    let both = run_libra_command(&["diff", "-s", "--exit-code"], p);
    assert_eq!(both.status.code(), Some(1), "--no-patch + --exit-code = 1");
    assert!(
        String::from_utf8_lossy(&both.stdout).trim().is_empty(),
        "--no-patch still suppresses the body with --exit-code"
    );

    // --exit-code applies in JSON mode too: still emit JSON, but exit 1.
    let json = run_libra_command(&["--json", "diff", "--exit-code"], p);
    assert_eq!(
        json.status.code(),
        Some(1),
        "--json --exit-code exits 1 on changes"
    );
    assert!(
        String::from_utf8_lossy(&json.stdout).contains("\"files_changed\""),
        "--json --exit-code still emits the JSON payload"
    );
}

#[test]
fn test_diff_z_nul_terminates_name_outputs() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "tracked\nchanged\n").unwrap();

    // --name-only -z: each path NUL-terminated, no trailing newline.
    let no = run_libra_command(&["diff", "--name-only", "-z"], p);
    assert!(no.status.success(), "name-only -z ok");
    assert_eq!(
        no.stdout, b"tracked.txt\0",
        "name-only -z framing: {:?}",
        no.stdout
    );

    // --name-status -z: status and path as separate NUL fields.
    let ns = run_libra_command(&["diff", "--name-status", "-z"], p);
    assert!(ns.status.success(), "name-status -z ok");
    assert_eq!(
        ns.stdout, b"M\0tracked.txt\0",
        "name-status -z framing: {:?}",
        ns.stdout
    );

    // Without -z, the same query is newline-terminated (sanity check).
    let plain = run_libra_command(&["diff", "--name-only"], p);
    assert_eq!(
        plain.stdout, b"tracked.txt\n",
        "name-only plain framing: {:?}",
        plain.stdout
    );
}

#[test]
fn test_diff_check_reports_whitespace_errors() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("ws.txt"), "clean\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ws.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Stage a change with trailing whitespace (line 2) and space-before-tab (line 3).
    std::fs::write(p.join("ws.txt"), "clean\ntrailing   \n \tindent\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ws.txt"], p), "stage ws");

    let check = run_libra_command(&["diff", "--cached", "--check"], p);
    assert_eq!(
        check.status.code(),
        Some(2),
        "diff --check exits 2 when problems are found"
    );
    let out = String::from_utf8_lossy(&check.stdout);
    assert!(
        out.contains("ws.txt:2: trailing whitespace"),
        "trailing ws: {out:?}"
    );
    assert!(
        out.contains("ws.txt:3: space before tab in indent"),
        "space-before-tab: {out:?}"
    );

    // A clean staged change reports nothing and exits 0.
    std::fs::write(p.join("ws.txt"), "clean\ntidy line\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ws.txt"], p), "stage tidy");
    let clean = run_libra_command(&["diff", "--cached", "--check"], p);
    assert_cli_success(&clean, "diff --check (clean) exits 0");
    assert!(
        String::from_utf8_lossy(&clean.stdout).trim().is_empty(),
        "no warnings for a clean diff"
    );
}

#[test]
fn test_diff_reverse_swaps_sides() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("r.txt"), "line1\nline2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    std::fs::write(p.join("r.txt"), "line1\nCHANGED\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.txt"], p), "stage change");

    // Normal staged diff: line2 removed, CHANGED added.
    let normal = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&normal, "diff --cached");
    let n = String::from_utf8_lossy(&normal.stdout);
    assert!(n.contains("-line2"), "normal removes line2: {n:?}");
    assert!(n.contains("+CHANGED"), "normal adds CHANGED: {n:?}");

    // Reverse: the sides swap, so CHANGED is removed and line2 is added.
    let reverse = run_libra_command(&["diff", "--cached", "-R"], p);
    assert_cli_success(&reverse, "diff --cached -R");
    let r = String::from_utf8_lossy(&reverse.stdout);
    assert!(r.contains("-CHANGED"), "reverse removes CHANGED: {r:?}");
    assert!(r.contains("+line2"), "reverse adds line2: {r:?}");
}

#[test]
fn diff_text_flag_forces_content_for_binary() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Stage a change including a NUL byte (Git/Libra call this "binary").
    std::fs::write(p.join("data.bin"), b"line\x00\x01\x02\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "data.bin"], p),
        "stage data.bin",
    );

    // By default a binary file shows the "Binary files … differ" line, not content.
    let plain = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&plain, "diff --cached");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain_out.contains("Binary files") && !plain_out.contains("\n@@ "),
        "a binary file shows 'Binary files … differ', not a content diff: {plain_out:?}"
    );

    // `--text` / `-a` force the content diff (a hunk with the raw bytes).
    for flag in ["--text", "-a"] {
        let out = run_libra_command(&["diff", "--cached", flag], p);
        assert_cli_success(&out, &format!("diff --cached {flag}"));
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(
            s.contains("@@ ") && !s.contains("Binary files"),
            "diff --cached {flag} forces a content diff: {s:?}"
        );
    }

    // `--text` also forces content for a NON-UTF-8 file that git_internal collapsed
    // to a bare `Binary files differ` (a distinguishable lossy-UTF-8 change shows).
    std::fs::write(p.join("nonutf8"), b"\xfflead\nfoo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "nonutf8"], p), "stage nonutf8");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nonutf8", "--no-verify"], p),
        "commit nonutf8",
    );
    std::fs::write(p.join("nonutf8"), b"\xfflead\nbar\n").unwrap();
    assert!(
        String::from_utf8_lossy(&run_libra_command(&["diff", "nonutf8"], p).stdout)
            .contains("Binary files"),
        "non-UTF-8 file is binary by default"
    );
    let forced = run_libra_command(&["diff", "--text", "nonutf8"], p);
    let fs = String::from_utf8_lossy(&forced.stdout);
    assert!(
        fs.contains("-foo") && fs.contains("+bar") && !fs.contains("Binary files"),
        "--text forces a (lossy) content diff for a non-UTF-8 file: {fs:?}"
    );
}

#[test]
fn diff_no_ext_diff_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("e.txt"), "x\ny\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "e.txt"], p), "stage e.txt");

    let plain = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&plain, "diff --cached");
    // `--no-ext-diff` is accepted and produces identical output: Libra has no
    // external diff drivers, so it always uses the built-in diff engine.
    let out = run_libra_command(&["diff", "--cached", "--no-ext-diff"], p);
    assert_cli_success(&out, "diff --cached --no-ext-diff");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "diff --no-ext-diff matches plain diff (no-op)"
    );
}

#[test]
fn diff_no_color_moved_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("m.txt"), "a\nb\nc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "stage m.txt");

    let plain = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&plain, "diff --cached");
    // `--no-color-moved` is accepted and a no-op: Libra's diff never colors
    // moved lines, so the output is identical.
    let out = run_libra_command(&["diff", "--cached", "--no-color-moved"], p);
    assert_cli_success(&out, "diff --cached --no-color-moved");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "diff --no-color-moved matches plain diff (no-op)"
    );
}

#[test]
fn diff_rename_relative_indent_noop_flags_are_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("n.txt"), "x\ny\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "n.txt"], p), "stage n.txt");

    let plain = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&plain, "diff --cached");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    // These negating flags leave this single-add diff unchanged: there is no
    // rename candidate, paths are already repo-root-relative, and Libra applies
    // no indent heuristic. `--no-relative` overriding `--relative` is covered by
    // `test_diff_relative_filters_and_strips_prefix`.
    for flag in ["--no-renames", "--no-relative", "--no-indent-heuristic"] {
        let out = run_libra_command(&["diff", "--cached", flag], p);
        assert_cli_success(&out, &format!("diff --cached {flag}"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            plain_out,
            "diff {flag} matches plain diff (no-op)"
        );
    }
}

#[test]
fn diff_no_textconv_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("t.txt"), "x\ny\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t.txt"], p), "stage t.txt");

    let plain = run_libra_command(&["diff", "--cached"], p);
    assert_cli_success(&plain, "diff --cached");
    // `--no-textconv` is an accepted no-op: Libra's diff has no textconv filters
    // and always diffs raw content, so output is unchanged.
    let out = run_libra_command(&["diff", "--cached", "--no-textconv"], p);
    assert_cli_success(&out, "diff --cached --no-textconv");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "diff --no-textconv matches plain diff (no-op)"
    );
}

#[test]
fn test_diff_unified_context_controls_surrounding_lines() {
    // `-U<n>` sets the number of context lines around each change in the patch.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let ten: String = (1..=10).map(|i| format!("line{i}\n")).collect();
    std::fs::write(p.join("f.txt"), &ten).unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f", "--no-verify"], p),
        "commit f",
    );
    // Change a single line in the middle.
    std::fs::write(p.join("f.txt"), ten.replace("line5\n", "line5-CHANGED\n")).unwrap();

    let ctx_lines = |s: &str| s.lines().filter(|l| l.starts_with(' ')).count();

    // -U0: no surrounding context.
    let s0 = String::from_utf8_lossy(&run_libra_command(&["diff", "-U0", "f.txt"], p).stdout)
        .into_owned();
    assert_eq!(ctx_lines(&s0), 0, "-U0 must have no context lines:\n{s0}");
    assert!(
        s0.contains("-line5") && s0.contains("+line5-CHANGED"),
        "-U0 still shows the change:\n{s0}"
    );

    // -U1: exactly one context line on each side.
    let s1 = String::from_utf8_lossy(&run_libra_command(&["diff", "-U1", "f.txt"], p).stdout)
        .into_owned();
    assert_eq!(
        ctx_lines(&s1),
        2,
        "-U1 must have 1 context line each side:\n{s1}"
    );

    // Default (3 context each side).
    let sd = String::from_utf8_lossy(&run_libra_command(&["diff", "f.txt"], p).stdout).into_owned();
    assert_eq!(
        ctx_lines(&sd),
        6,
        "default must have 3 context each side:\n{sd}"
    );

    // -U5: clamped to the file (4 lines before + 5 after the change).
    let s5 = String::from_utf8_lossy(&run_libra_command(&["diff", "-U5", "f.txt"], p).stdout)
        .into_owned();
    assert_eq!(
        ctx_lines(&s5),
        9,
        "-U5 clamps to file bounds (4 + 5):\n{s5}"
    );

    // `--unified=N` long form is equivalent to `-U N`.
    let s1_long =
        String::from_utf8_lossy(&run_libra_command(&["diff", "--unified=1", "f.txt"], p).stdout)
            .into_owned();
    assert_eq!(s1, s1_long, "--unified=N must equal -U N");
}

#[test]
fn test_diff_unified_zero_context_anchors_pure_insert_delete() {
    // At -U0 there are no context lines, so a pure insert/delete produces a hunk
    // with a zero-count side; its header must anchor at the adjacent line, exactly
    // as Git does (`@@ -k,0 …` / `… +k,0 @@`, and `-0,0` / `+0,0` at start of file).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_f = |content: &str, msg: &str| {
        std::fs::write(p.join("f.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit f",
        );
    };
    let diff_u0 = || {
        String::from_utf8_lossy(&run_libra_command(&["diff", "-U0", "f.txt"], p).stdout)
            .into_owned()
    };

    // Pure insert in the middle: anchor at old line 2 (the line before the insert).
    commit_f("a\nb\nc\n", "base1");
    std::fs::write(p.join("f.txt"), "a\nb\nX\nc\n").unwrap();
    let s = diff_u0();
    assert!(
        s.contains("@@ -2,0 +3 @@"),
        "insert-middle anchors at -2,0:\n{s}"
    );

    // Pure insert at the very start: anchor at -0,0.
    commit_f("a\nb\n", "base2");
    std::fs::write(p.join("f.txt"), "X\na\nb\n").unwrap();
    let s = diff_u0();
    assert!(
        s.contains("@@ -0,0 +1 @@"),
        "insert-at-start anchors at -0,0:\n{s}"
    );

    // Pure delete in the middle: anchor the empty new side at new line 1.
    commit_f("a\nb\nc\n", "base3");
    std::fs::write(p.join("f.txt"), "a\nc\n").unwrap();
    let s = diff_u0();
    assert!(
        s.contains("@@ -2 +1,0 @@"),
        "delete-middle anchors at +1,0:\n{s}"
    );

    // Whole new file (HEAD vs staged): the empty old side anchors at -0,0.
    std::fs::write(p.join("new.txt"), "X\nY\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.txt"], p), "add new");
    let sn = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--staged", "-U0", "new.txt"], p).stdout,
    )
    .into_owned();
    assert!(
        sn.contains("@@ -0,0 +1,2 @@"),
        "new file anchors at -0,0:\n{sn}"
    );

    // Two pure hunks separated by exactly one unchanged line. At -U0 the separator
    // is dropped (not emitted as context), but must still advance the anchor so the
    // second hunk is not stale. old a,b,c -> new b,X,c: delete `a`, keep `b`, then
    // insert `X` after it.
    commit_f("a\nb\nc\n", "base4");
    std::fs::write(p.join("f.txt"), "b\nX\nc\n").unwrap();
    let s = diff_u0();
    assert!(
        s.contains("@@ -1 +0,0 @@"),
        "first hunk deletes `a` at -1,1 +0,0:\n{s}"
    );
    assert!(
        s.contains("@@ -2,0 +2 @@"),
        "second hunk anchors after the separator line (-2,0 +2,1):\n{s}"
    );
}

#[test]
fn test_diff_ignore_all_space_drops_whitespace_only_and_rediffs() {
    // `-w` ignores whitespace when comparing: a whitespace-only change is not
    // reported (file drops out), context lines come from the new side, and
    // counts/name/numstat all reflect the whitespace-ignored re-diff.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_f = |content: &str, msg: &str| {
        std::fs::write(p.join("f.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit f",
        );
    };
    let out =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).into_owned();

    // 1) Whitespace-only change → plain diff shows it, `-w` shows nothing.
    commit_f("alpha\nbeta\ngamma\n", "base1");
    std::fs::write(p.join("f.txt"), "alpha   \n  beta\ngamma\t\n").unwrap();
    assert!(
        out(&["diff", "f.txt"]).contains("alpha"),
        "plain diff shows the whitespace change"
    );
    assert!(
        out(&["diff", "-w", "f.txt"]).trim().is_empty(),
        "-w drops a whitespace-only change"
    );
    assert!(
        out(&["diff", "-w", "--name-only", "f.txt"])
            .trim()
            .is_empty(),
        "-w --name-only drops the whitespace-only file"
    );

    // 2) Whitespace-only context line + a real change → shown; context from new side.
    commit_f("a  \nFOO\nc\n", "base2");
    std::fs::write(p.join("f.txt"), "a\nBAR\nc\n").unwrap();
    let w2 = out(&["diff", "-w", "f.txt"]);
    assert!(
        w2.contains("-FOO") && w2.contains("+BAR"),
        "real change shown:\n{w2}"
    );
    assert!(
        w2.contains("\n a\n"),
        "context line shown from the new side (no trailing spaces):\n{w2}"
    );
    assert!(
        !w2.contains("a  "),
        "old-side trailing whitespace not shown:\n{w2}"
    );

    // 3) `-w` honors `-U0` (no context lines).
    let w3 = out(&["diff", "-w", "-U0", "f.txt"]);
    assert!(
        w3.contains("-FOO") && w3.contains("+BAR"),
        "-w -U0 shows the change:\n{w3}"
    );
    assert!(
        !w3.contains("\n a\n") && !w3.contains("\n c\n"),
        "-w -U0 emits no context lines:\n{w3}"
    );

    // 4) `--numstat` under `-w` counts only the real change (1 insertion, 1 deletion).
    assert!(
        out(&["diff", "-w", "--numstat", "f.txt"])
            .lines()
            .any(|l| l == "1\t1\tf.txt"),
        "-w numstat counts only the real change"
    );
}

#[test]
fn test_diff_ignore_space_change_and_ignore_space_at_eol() {
    // `-b` ignores changes in the AMOUNT of whitespace (runs collapse to one
    // space, trailing dropped) but the PRESENCE of whitespace still matters;
    // `--ignore-space-at-eol` ignores only trailing whitespace.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_f = |content: &str, msg: &str| {
        std::fs::write(p.join("f.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit f",
        );
    };
    let out =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).into_owned();

    // -b: collapsing "foo  bar" -> "foo bar" is a whitespace-amount-only change → ignored.
    commit_f("foo  bar\nbaz\n", "b1");
    std::fs::write(p.join("f.txt"), "foo bar\nbaz\n").unwrap();
    assert!(
        out(&["diff", "f.txt"]).contains("foo"),
        "plain diff shows the change"
    );
    assert!(
        out(&["diff", "-b", "f.txt"]).trim().is_empty(),
        "-b ignores a whitespace-amount-only change"
    );

    // -b: removing internal whitespace entirely IS a real change.
    commit_f("foo bar\n", "b2");
    std::fs::write(p.join("f.txt"), "foobar\n").unwrap();
    let b = out(&["diff", "-b", "f.txt"]);
    assert!(
        b.contains("-foo bar") && b.contains("+foobar"),
        "-b still reports removing internal whitespace:\n{b}"
    );

    // --ignore-space-at-eol: trailing-only change is ignored.
    commit_f("alpha\nbeta\n", "e1");
    std::fs::write(p.join("f.txt"), "alpha   \nbeta\n").unwrap();
    assert!(
        out(&["diff", "--ignore-space-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "--ignore-space-at-eol ignores a trailing-only change"
    );

    // --ignore-space-at-eol does NOT ignore internal whitespace, but -b does.
    commit_f("a b\n", "e2");
    std::fs::write(p.join("f.txt"), "a  b\n").unwrap();
    assert!(
        out(&["diff", "--ignore-space-at-eol", "f.txt"]).contains("a  b"),
        "--ignore-space-at-eol keeps an internal-whitespace change"
    );
    assert!(
        out(&["diff", "-b", "f.txt"]).trim().is_empty(),
        "-b ignores the same internal-amount change"
    );

    // -b leading whitespace: the amount/kind of a leading run is ignored, but
    // adding leading whitespace where there was none is a real change.
    commit_f("  a\n", "lead1");
    std::fs::write(p.join("f.txt"), " a\n").unwrap();
    assert!(
        out(&["diff", "-b", "f.txt"]).trim().is_empty(),
        "-b ignores a leading-whitespace-amount change"
    );
    commit_f("\ta\n", "lead2");
    std::fs::write(p.join("f.txt"), "    a\n").unwrap();
    assert!(
        out(&["diff", "-b", "f.txt"]).trim().is_empty(),
        "-b treats a leading tab and leading spaces as equal"
    );
    commit_f("a\n", "lead3");
    std::fs::write(p.join("f.txt"), "  a\n").unwrap();
    assert!(
        out(&["diff", "-b", "f.txt"]).contains("+  a"),
        "-b reports adding leading whitespace where there was none"
    );
    assert!(
        out(&["diff", "-w", "f.txt"]).trim().is_empty(),
        "-w ignores adding leading whitespace (presence-insensitive)"
    );

    // Precedence `-w` > `-b` > `--ignore-space-at-eol` for an internal-amount-only
    // change: `--ignore-space-at-eol` alone keeps it; combined with `-w` or `-b`
    // the stronger flag wins and the file drops.
    commit_f("x  y\n", "prec1");
    std::fs::write(p.join("f.txt"), "x y\n").unwrap();
    assert!(
        !out(&["diff", "--ignore-space-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "--ignore-space-at-eol alone keeps an internal-amount change"
    );
    assert!(
        out(&["diff", "-w", "--ignore-space-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "-w takes precedence over --ignore-space-at-eol"
    );
    assert!(
        out(&["diff", "-b", "--ignore-space-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "-b takes precedence over --ignore-space-at-eol"
    );

    // `--check` ignores the whitespace-ignore flags (matches Git): a line that
    // gains trailing whitespace is still flagged with -w/-b/--ignore-space-at-eol,
    // and the whitespace post-pass must NOT drop the file out from under --check.
    commit_f("hello\n", "chk1");
    std::fs::write(p.join("f.txt"), "hello   \n").unwrap();
    for flag in ["--ignore-space-at-eol", "-w", "-b"] {
        let chk = run_libra_command(&["diff", "--check", flag, "f.txt"], p);
        assert_eq!(
            chk.status.code(),
            Some(2),
            "diff --check {flag} must still flag added trailing whitespace (exit 2)"
        );
        assert!(
            String::from_utf8_lossy(&chk.stdout).contains("trailing whitespace"),
            "diff --check {flag} must report the trailing-whitespace error"
        );
    }
}

#[test]
fn test_diff_ignore_blank_lines() {
    // End-to-end `--ignore-blank-lines`, validated against real `git` behavior:
    // a blank far from any real change is suppressed (with the kept hunk's line
    // numbers shifted by it), a blank near a real change rides along, a blank-only
    // change drops the file, and a whitespace-only line is NOT treated as blank.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_f = |content: &str, msg: &str| {
        fs::write(p.join("f.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit f",
        );
    };
    let out =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).into_owned();

    // Far blank (gap 6 > ctx) is suppressed; only the h->H hunk survives, with the
    // new-side start shifted by the ignored blank (Git: `@@ -5,4 +6,4 @@`).
    commit_f("a\nb\nc\nd\ne\nf\ng\nh\n", "base1");
    fs::write(p.join("f.txt"), "a\n\nb\nc\nd\ne\nf\ng\nH\n").unwrap();
    let far = out(&["diff", "--ignore-blank-lines", "f.txt"]);
    assert!(
        far.contains("@@ -5,4 +6,4 @@"),
        "far blank suppressed, hunk shifted:\n{far}"
    );
    assert!(
        far.contains("-h") && far.contains("+H"),
        "real change shown:\n{far}"
    );
    assert!(
        !far.lines().any(|l| l == "+"),
        "far blank line not emitted:\n{far}"
    );

    // In-window blank (gap 1 < ctx=2) rides along with the a->A change.
    commit_f("a\nb\nc\nd\n", "base2");
    fs::write(p.join("f.txt"), "A\nb\n\nc\nd\n").unwrap();
    let near = out(&["diff", "--ignore-blank-lines", "-U2", "f.txt"]);
    assert!(
        near.contains("@@ -1,4 +1,5 @@"),
        "in-window blank merges:\n{near}"
    );
    assert!(
        near.lines().any(|l| l == "+"),
        "in-window blank is shown:\n{near}"
    );

    // A change that is only an added blank line -> the file drops out.
    commit_f("x\ny\n", "base3");
    fs::write(p.join("f.txt"), "x\n\ny\n").unwrap();
    assert!(
        out(&["diff", "f.txt"]).contains("@@"),
        "plain diff shows the blank add"
    );
    assert!(
        out(&["diff", "--ignore-blank-lines", "f.txt"])
            .trim()
            .is_empty(),
        "blank-only change drops the file"
    );
    assert!(
        out(&["diff", "--ignore-blank-lines", "--name-only", "f.txt"])
            .trim()
            .is_empty(),
        "blank-only change drops from --name-only too"
    );

    // A whitespace-only added line is NOT blank -> still shown.
    commit_f("a\nb\n", "base4");
    fs::write(p.join("f.txt"), "a\n  \nb\n").unwrap();
    assert!(
        !out(&["diff", "--ignore-blank-lines", "f.txt"])
            .trim()
            .is_empty(),
        "whitespace-only line is not ignored"
    );
}

#[test]
fn test_diff_ignore_blank_lines_keeps_added_blank_only_file() {
    // An added file whose entire content is blank lines is still reported as a
    // file-level change (in --name-only and --stat, with zero counts and no hunk),
    // matching `git diff --ignore-blank-lines` — only a modification with no
    // surviving change disappears.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("blankonly.txt"), "\n\n\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "blankonly.txt"], p),
        "add blank file",
    );

    let name_only = String::from_utf8_lossy(
        &run_libra_command(
            &["diff", "--ignore-blank-lines", "--name-only", "--staged"],
            p,
        )
        .stdout,
    )
    .into_owned();
    assert!(
        name_only.lines().any(|l| l == "blankonly.txt"),
        "added blank-only file still appears in --name-only:\n{name_only}"
    );

    let stat = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--ignore-blank-lines", "--stat", "--staged"], p).stdout,
    )
    .into_owned();
    assert!(
        stat.contains("blankonly.txt") && stat.contains("1 file changed"),
        "added blank-only file appears in --stat with zero counts:\n{stat}"
    );
}

#[test]
fn test_diff_ignore_blank_lines_modification_with_header_like_content_is_dropped() {
    // A MODIFICATION whose only surviving change is blank lines must drop out, even
    // when its content contains header-like text such as "new file mode 100644".
    // Guards against classifying it as an add/delete via a raw substring scan.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(
        p.join("m.txt"),
        "new file mode 100644\n--- /dev/null\nbody\n",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "add m");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit m",
    );
    // Modify by inserting only blank lines.
    std::fs::write(
        p.join("m.txt"),
        "new file mode 100644\n\n--- /dev/null\n\nbody\n",
    )
    .unwrap();
    let plain =
        String::from_utf8_lossy(&run_libra_command(&["diff", "m.txt"], p).stdout).into_owned();
    assert!(
        plain.contains("@@"),
        "plain diff shows the blank insertions:\n{plain}"
    );
    let ibl = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--ignore-blank-lines", "m.txt"], p).stdout,
    )
    .into_owned();
    assert!(
        ibl.trim().is_empty(),
        "a modification with only blank changes is dropped despite header-like content:\n{ibl}"
    );
    let names = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--ignore-blank-lines", "--name-only", "m.txt"], p).stdout,
    )
    .into_owned();
    assert!(
        names.trim().is_empty(),
        "and does not appear in --name-only:\n{names}"
    );
}

/// `--relative[=<path>]` restricts the diff to a directory and strips that prefix
/// from displayed paths (matching Git), while `--no-relative` keeps full paths.
#[test]
fn test_diff_relative_filters_and_strips_prefix() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::create_dir_all(p.join("sub/deep")).unwrap();
    fs::create_dir_all(p.join("other")).unwrap();
    fs::write(p.join("sub/f.txt"), "a\n").unwrap();
    fs::write(p.join("sub/deep/g.txt"), "x\n").unwrap();
    fs::write(p.join("other/h.txt"), "o\n").unwrap();
    fs::write(p.join("root.txt"), "r\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("sub/f.txt"), "a\nb\n").unwrap();
    fs::write(p.join("sub/deep/g.txt"), "x\ny\n").unwrap();
    fs::write(p.join("other/h.txt"), "o\np\n").unwrap();
    fs::write(p.join("root.txt"), "r\ns\n").unwrap();

    // --relative=sub: only sub/ files, prefix stripped, no `sub/` and no other/root.
    let rel = run_libra_command(&["diff", "--relative=sub"], p);
    assert_cli_success(&rel, "diff --relative=sub");
    let out = String::from_utf8_lossy(&rel.stdout);
    assert!(
        out.contains("diff --git a/f.txt b/f.txt"),
        "stripped f.txt: {out}"
    );
    assert!(
        out.contains("diff --git a/deep/g.txt b/deep/g.txt"),
        "stripped deep/g.txt: {out}"
    );
    assert!(
        !out.contains("sub/"),
        "the sub/ prefix is stripped everywhere: {out}"
    );
    assert!(
        !out.contains("other/h.txt"),
        "files outside sub/ are excluded: {out}"
    );
    assert!(!out.contains("root.txt"), "root files are excluded: {out}");

    // --relative=sub/deep: only the nested file, stripped to its basename.
    let deep = run_libra_command(&["diff", "--relative=sub/deep"], p);
    assert_cli_success(&deep, "diff --relative=sub/deep");
    let deep_out = String::from_utf8_lossy(&deep.stdout);
    assert!(
        deep_out.contains("diff --git a/g.txt b/g.txt"),
        "deep stripped: {deep_out}"
    );
    assert!(
        !deep_out.contains("f.txt"),
        "only sub/deep is included: {deep_out}"
    );

    // --no-relative keeps full repo-root-relative paths.
    let no_rel = run_libra_command(&["diff", "--no-relative"], p);
    assert_cli_success(&no_rel, "diff --no-relative");
    let no_rel_out = String::from_utf8_lossy(&no_rel.stdout);
    assert!(
        no_rel_out.contains("a/sub/f.txt") && no_rel_out.contains("a/other/h.txt"),
        "no-relative shows full paths: {no_rel_out}"
    );

    // --no-relative overrides an earlier --relative (no clap conflict, full paths).
    let both = run_libra_command(&["diff", "--relative=sub", "--no-relative"], p);
    assert_cli_success(&both, "diff --relative=sub --no-relative");
    assert!(
        String::from_utf8_lossy(&both.stdout).contains("a/sub/f.txt"),
        "--no-relative overrides --relative: {}",
        String::from_utf8_lossy(&both.stdout)
    );
}

/// `--relative` strips the prefix from BOTH `a/` and `b/` path positions even when the
/// filename contains a space (exact-path replacement, not a ` b/` split), so the
/// `diff --git`/`---`/`+++` headers stay consistent.
#[test]
fn test_diff_relative_strips_space_containing_path() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("sub/a b.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("sub/a b.txt"), "x\ny\n").unwrap();

    let out = run_libra_command(&["diff", "--relative=sub"], p);
    assert_cli_success(&out, "diff --relative=sub (space path)");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("diff --git a/a b.txt b/a b.txt"),
        "both path positions stripped without corruption: {text}"
    );
    assert!(text.contains("--- a/a b.txt"), "--- stripped: {text}");
    assert!(text.contains("+++ b/a b.txt"), "+++ stripped: {text}");
    assert!(!text.contains("sub/"), "no residual sub/ prefix: {text}");
}

/// `--relative` also strips the prefix from the `<LargeFile>` marker emitted for
/// over-large files, so the patch output is consistent with `file.path`/`--stat`.
#[test]
fn test_diff_relative_strips_large_file_marker() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::create_dir_all(p.join("sub")).unwrap();
    // > MAX_DIFF_LINES (10k) across both sides triggers the large-file marker.
    let base: String = (0..7000).map(|i| format!("{i}\n")).collect();
    fs::write(p.join("sub/big.txt"), &base).unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("sub/big.txt"), format!("{base}EXTRA\n")).unwrap();

    let out = run_libra_command(&["diff", "--relative=sub"], p);
    assert_cli_success(&out, "diff --relative=sub (large file)");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("<LargeFile>big.txt:"),
        "large-file marker prefix stripped: {text}"
    );
    assert!(
        !text.contains("sub/big.txt"),
        "no residual sub/ in marker: {text}"
    );
}

/// `diff --word-diff` re-renders the patch at word granularity: `plain`
/// (default) wraps removed words in `[-…-]` and added in `{+…+}`, `porcelain`
/// emits one token per line, and `none` is a regular line patch.
#[test]
fn test_diff_word_diff_modes() {
    use std::fs;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("w.txt"), "alpha beta gamma\n").expect("write w");
    assert_cli_success(&run_libra_command(&["add", "w.txt"], p), "add w");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "w1", "--no-verify"], p),
        "commit w1",
    );
    // A single-word substitution is unambiguous, so it matches git exactly.
    fs::write(p.join("w.txt"), "alpha BETA gamma\n").expect("modify w");

    let body = |args: &[&str]| -> String {
        let mut full = vec!["diff"];
        full.extend_from_slice(args);
        full.push("w.txt");
        let out = run_libra_command(&full, p);
        assert_cli_success(&out, "diff word-diff");
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        // Keep from the first hunk header onward (skip the file headers).
        match s.find("@@") {
            Some(i) => s[i..].to_string(),
            None => s,
        }
    };

    // plain (default): the changed word is bracketed inline; the rest is plain.
    let plain = body(&["--word-diff"]);
    assert!(
        plain.contains("alpha [-beta-]{+BETA+} gamma"),
        "plain word-diff: {plain}"
    );
    // `--word-diff=plain` is identical to the default.
    assert_eq!(plain, body(&["--word-diff=plain"]));

    // Plain mode keeps `[-...-]`/`{+...+}` delimiters AND colorizes headers,
    // hunk ranges, and changed word spans when `--color=always` is active,
    // matching Git (`t4034-diff-words.sh` / `PLM-09` / `TC-1187`).
    let forced_plain =
        run_libra_command(&["--color=always", "diff", "--word-diff=plain", "w.txt"], p);
    assert_cli_success(&forced_plain, "forced-color plain word-diff");
    let forced_plain = String::from_utf8_lossy(&forced_plain.stdout);
    assert!(
        forced_plain.contains("\x1b[1mdiff --git"),
        "plain word-diff with --color=always must colorize meta header: {forced_plain:?}"
    );
    assert!(
        forced_plain.contains("\x1b[36m@@ -1 +1 @@\x1b[m"),
        "plain word-diff with --color=always must colorize @@ header: {forced_plain:?}"
    );
    assert!(
        forced_plain.contains("\x1b[31m[-beta-]\x1b[m\x1b[32m{+BETA+}\x1b[m"),
        "plain word-diff with --color=always must keep brackets AND ANSI colors: {forced_plain:?}"
    );

    // The bare Git-compatible shorthand selects color word diff and forces
    // word colors under the automatic policy even though the test captures
    // (redirects) stdout. Explicit global --color=never remains authoritative.
    let color_words = run_libra_command(&["diff", "--color-words", "w.txt"], p);
    assert_cli_success(&color_words, "diff --color-words");
    let color_words = String::from_utf8_lossy(&color_words.stdout);
    assert!(
        color_words.contains("\u{1b}["),
        "--color-words forces ANSI under auto: {color_words}"
    );
    assert!(
        !color_words.contains("[-") && !color_words.contains("{+"),
        "color shorthand has no plain markers: {color_words}"
    );
    let no_color_words = run_libra_command(&["--color=never", "diff", "--color-words", "w.txt"], p);
    assert_cli_success(&no_color_words, "diff --color=never --color-words");
    assert!(
        !String::from_utf8_lossy(&no_color_words.stdout).contains("\u{1b}["),
        "explicit --color=never suppresses shorthand ANSI"
    );

    // Regex-valued shorthand is accepted and retains color mode.
    let color_words_regex = run_libra_command(&["diff", "--color-words=\\w+", "w.txt"], p);
    assert_cli_success(&color_words_regex, "regex-valued --color-words");
    assert!(
        String::from_utf8_lossy(&color_words_regex.stdout).contains("\u{1b}["),
        "regex-valued shorthand keeps forced word color"
    );

    // Custom regex matches define words; old unmatched delimiters disappear,
    // new delimiters remain visible, and the option alone implies plain mode.
    fs::write(p.join("regex.txt"), "foo.bar\n").expect("write regex fixture");
    assert_cli_success(
        &run_libra_command(&["add", "regex.txt"], p),
        "add regex fixture",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "regex1", "--no-verify"], p),
        "commit regex fixture",
    );
    fs::write(p.join("regex.txt"), "foo,baz\n").expect("modify regex fixture");
    let regex_plain =
        run_libra_command(&["diff", "--word-diff-regex", "[A-Za-z]+", "regex.txt"], p);
    assert_cli_success(&regex_plain, "diff --word-diff-regex");
    assert!(
        String::from_utf8_lossy(&regex_plain.stdout).contains("foo,[-bar-]{+baz+}"),
        "regex words use the new delimiter: {}",
        String::from_utf8_lossy(&regex_plain.stdout)
    );
    let regex_porcelain = run_libra_command(
        &[
            "diff",
            "--word-diff=porcelain",
            "--word-diff-regex=[A-Za-z]+",
            "regex.txt",
        ],
        p,
    );
    assert_cli_success(&regex_porcelain, "porcelain regex word diff");
    let regex_porcelain = String::from_utf8_lossy(&regex_porcelain.stdout);
    assert!(
        regex_porcelain.contains("\n foo,\n-bar\n+baz\n~\n"),
        "regex porcelain output: {regex_porcelain}"
    );

    // Compile regexes before progress/config/diff work and fail closed.
    let invalid_regex = run_libra_command(&["diff", "--word-diff-regex", "[", "regex.txt"], p);
    assert_eq!(invalid_regex.status.code(), Some(129));
    let invalid_output = format!(
        "{}{}",
        String::from_utf8_lossy(&invalid_regex.stdout),
        String::from_utf8_lossy(&invalid_regex.stderr)
    );
    assert!(invalid_output.contains("invalid --word-diff-regex"));
    assert!(
        !invalid_output.contains("Scanning working tree"),
        "invalid regex must fail before progress: {invalid_output}"
    );

    // porcelain: one token per line with ` `/`-`/`+` prefixes and `~` newlines.
    let porcelain = body(&["--word-diff=porcelain"]);
    assert!(
        porcelain.contains("\n-beta\n"),
        "porcelain removed: {porcelain}"
    );
    assert!(
        porcelain.contains("\n+BETA\n"),
        "porcelain added: {porcelain}"
    );
    assert!(
        porcelain.contains("\n~\n") || porcelain.ends_with("~\n"),
        "porcelain newline marker: {porcelain}"
    );
    assert!(
        !porcelain.contains("[-"),
        "porcelain has no brackets: {porcelain}"
    );

    // none: a regular line patch (no word markers).
    let none = body(&["--word-diff=none"]);
    assert!(
        none.contains("-alpha beta gamma"),
        "none removed line: {none}"
    );
    assert!(
        none.contains("+alpha BETA gamma"),
        "none added line: {none}"
    );
    assert!(!none.contains("[-"), "none has no word markers: {none}");

    // Whitespace is a delimiter: an inserted word keeps the surrounding spaces
    // outside the markers (Git renders `a {+c+} b`, not `a {+c +}b`).
    fs::write(p.join("ws.txt"), "a b\n").expect("write ws");
    assert_cli_success(&run_libra_command(&["add", "ws.txt"], p), "add ws");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ws1", "--no-verify"], p),
        "commit ws1",
    );
    fs::write(p.join("ws.txt"), "a c b\n").expect("modify ws");
    let ws = run_libra_command(&["diff", "--word-diff", "ws.txt"], p);
    assert_cli_success(&ws, "diff --word-diff ws");
    assert!(
        String::from_utf8_lossy(&ws.stdout).contains("a {+c+} b"),
        "delimiter spaces stay outside the marker: {}",
        String::from_utf8_lossy(&ws.stdout)
    );

    // An invalid mode is a usage error.
    let bad = run_libra_command(&["diff", "--word-diff=bogus", "w.txt"], p);
    assert_eq!(
        bad.status.code(),
        Some(129),
        "invalid --word-diff mode: {}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // `--check` ignores `--word-diff` and still scans the real patch for
    // whitespace errors (so word-diff cannot mask a `--check` failure).
    fs::write(p.join("bad.txt"), "ok\n").expect("write bad");
    assert_cli_success(&run_libra_command(&["add", "bad.txt"], p), "add bad");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "b1", "--no-verify"], p),
        "commit b1",
    );
    fs::write(p.join("bad.txt"), "ok\ntrailing   \n").expect("trailing ws");
    assert_cli_success(&run_libra_command(&["add", "bad.txt"], p), "stage bad");
    let check = run_libra_command(
        &["diff", "--check", "--word-diff", "--cached", "bad.txt"],
        p,
    );
    assert_eq!(
        check.status.code(),
        Some(2),
        "--check --word-diff still flags whitespace errors: {} / {}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
}

/// `diff.external` routes each file's patch through the configured driver
/// verbatim (even when its output resembles built-in metadata). The
/// GIT_EXTERNAL_DIFF protocol reports an all-zero worktree hash;
/// `--no-ext-diff` falls back to the internal patch and `--stat` bypasses it.
#[cfg(unix)]
#[test]
fn test_diff_external_driver_replaces_patch() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "l1\nl2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("f.txt"), "l1\nCHANGED\n").unwrap();

    let driver = p.join("driver.sh");
    fs::write(
        &driver,
        "#!/bin/sh\nprintf 'diff --git a/f.txt b/f.txt\\n--- a/f.txt\\n+++ b/f.txt\\nnewhex=%s\\n\\n' \"$6\"\n",
    )
    .unwrap();
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.external", driver.to_str().unwrap()],
            p,
        ),
        "set diff.external",
    );
    assert_cli_success(
        &run_libra_command(&["config", "diff.srcPrefix", "OLD/"], p),
        "set diff.srcPrefix",
    );
    assert_cli_success(
        &run_libra_command(&["config", "diff.dstPrefix", "NEW/"], p),
        "set diff.dstPrefix",
    );

    // Patch output is produced by the external driver.
    let out = run_libra_command(&["diff", "f.txt"], p);
    assert_cli_success(&out, "external diff");
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.as_bytes()
            .starts_with(b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n"),
        "external driver metadata-looking lines must remain byte-for-byte verbatim: {s:?}"
    );
    assert!(
        s.contains("newhex=000000"),
        "worktree hash is all-zero: {s:?}"
    );
    assert!(
        s.ends_with("\n\n"),
        "external trailing bytes are verbatim: {s:?}"
    );
    assert!(!s.contains("OLD/") && !s.contains("NEW/"), "{s:?}");

    // `--no-ext-diff` restores the internal patch.
    let internal = run_libra_command(&["diff", "--no-ext-diff", "f.txt"], p);
    assert!(
        String::from_utf8_lossy(&internal.stdout).contains("diff --git OLD/f.txt NEW/f.txt"),
        "--no-ext-diff uses the internal diff"
    );

    // `--stat` bypasses the external driver entirely.
    let stat = run_libra_command(&["diff", "--stat", "f.txt"], p);
    let st = String::from_utf8_lossy(&stat.stdout);
    assert!(
        st.contains("f.txt") && !st.contains("EXTDIFF"),
        "--stat bypasses the external driver: {st}"
    );
}

/// `--json` and `--quiet` bypass the external diff driver (structured/suppressed
/// output uses the internal engine), and a driver that exits non-zero is a fatal
/// error rather than a silent empty diff.
#[cfg(unix)]
#[test]
fn test_diff_external_driver_gating_and_failure() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "l1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("f.txt"), "l2\n").unwrap();

    let driver = p.join("d.sh");
    fs::write(&driver, "#!/bin/sh\necho EXTDIFF\n").unwrap();
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.external", driver.to_str().unwrap()],
            p,
        ),
        "set diff.external",
    );

    // --json keeps the internal structured diff (does not run the driver).
    let json = run_libra_command(&["--json", "diff", "f.txt"], p);
    let s = String::from_utf8_lossy(&json.stdout);
    assert!(
        !s.contains("EXTDIFF"),
        "JSON mode must not run the external driver: {s}"
    );

    // A failing driver is fatal.
    let failing = p.join("fail.sh");
    fs::write(&failing, "#!/bin/sh\necho boom >&2\nexit 3\n").unwrap();
    fs::set_permissions(&failing, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.external", failing.to_str().unwrap()],
            p,
        ),
        "set failing driver",
    );
    let out = run_libra_command(&["diff", "f.txt"], p);
    assert!(
        !out.status.success(),
        "a failing external driver must be fatal"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("external diff driver"),
        "the driver failure is surfaced: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `-M`/`--find-renames` folds a staged delete+add pair into a single rename
/// entry: an inexact rename carries `similarity index N%` + the content diff,
/// and the name-status / numstat / summary surfaces render `R<score>` and the
/// `old => new` path (with Git's directory brace-compaction).
#[test]
fn test_diff_rename_detection_surfaces() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::create_dir_all(p.join("src")).unwrap();
    fs::write(p.join("src/old.txt"), "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "src/old.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    // Rename + a one-line edit, both staged.
    fs::remove_file(p.join("src/old.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "src/old.txt"], p),
        "stage deletion",
    );
    fs::write(p.join("src/new.txt"), "a\nb\nZ\nd\ne\nf\ng\nh\ni\nj\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "src/new.txt"], p), "add new");

    // Patch: rename headers + similarity + the content hunk.
    let patch = run_libra_command(&["diff", "-M", "--cached"], p);
    assert_cli_success(&patch, "diff -M");
    let ps = String::from_utf8_lossy(&patch.stdout);
    assert!(
        ps.contains("diff --git a/src/old.txt b/src/new.txt")
            && ps.contains("similarity index 90%")
            && ps.contains("rename from src/old.txt")
            && ps.contains("rename to src/new.txt")
            && ps.contains("-c\n+Z"),
        "rename patch with content diff: {ps}"
    );

    // name-status: R<score> old new (no brace compaction).
    let ns = run_libra_command(&["diff", "-M", "--cached", "--name-status"], p);
    assert_eq!(
        String::from_utf8_lossy(&ns.stdout).trim_end(),
        "R090\tsrc/old.txt\tsrc/new.txt",
    );

    // numstat + summary use Git's directory brace-compaction.
    let num = run_libra_command(&["diff", "-M", "--cached", "--numstat"], p);
    assert_eq!(
        String::from_utf8_lossy(&num.stdout).trim_end(),
        "1\t1\tsrc/{old.txt => new.txt}",
    );
    let summary = run_libra_command(&["diff", "-M", "--cached", "--summary"], p);
    assert_eq!(
        String::from_utf8_lossy(&summary.stdout).trim_end(),
        " rename src/{old.txt => new.txt} (90%)",
    );

    // JSON serializes a rename as status=renamed + rename_from + similarity.
    let json = run_libra_command(&["--json", "diff", "-M", "--cached"], p);
    let js = String::from_utf8_lossy(&json.stdout);
    assert!(
        js.contains("\"status\": \"renamed\"")
            && js.contains("\"rename_from\": \"src/old.txt\"")
            && js.contains("\"path\": \"src/new.txt\"")
            && js.contains("\"similarity\": 90"),
        "JSON exposes the rename metadata: {js}"
    );
}

/// `-M100` only matches identical content (an edited file is not a rename), and
/// `--no-renames` countermands `-M`, restoring the separate add + delete.
#[test]
fn test_diff_rename_threshold_and_no_renames() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("old.txt"), "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::remove_file(p.join("old.txt")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "stage deletion");
    fs::write(p.join("new.txt"), "a\nb\nZ\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.txt"], p), "add new");

    // `-M100%` is exact-only: 87% < 100% → not a rename. (Note `-M100` without
    // the `%` is 10%, matching Git's `0.<digits>` reading.)
    let strict = run_libra_command(&["diff", "-M100%", "--cached"], p);
    let ss = String::from_utf8_lossy(&strict.stdout);
    assert!(
        ss.contains("deleted file mode") && ss.contains("new file mode") && !ss.contains("rename"),
        "-M100% leaves an edited file as add + delete: {ss}"
    );

    // `-M100` (no `%`) is a 10% threshold → the 87% edit IS a rename.
    let lenient = run_libra_command(&["diff", "-M100", "--cached"], p);
    assert!(
        String::from_utf8_lossy(&lenient.stdout).contains("rename from old.txt"),
        "-M100 is 10%, so an 87% edit is a rename"
    );

    // Invalid score is a usage error, not a silent default.
    let bad = run_libra_command(&["diff", "-Mnope", "--cached"], p);
    assert!(
        !bad.status.success()
            && String::from_utf8_lossy(&bad.stderr).contains("invalid argument to find-renames"),
        "an invalid -M argument is rejected"
    );

    // `-M0` maps to the 50% default (like Git), so the 87% edit is a rename.
    let zero = run_libra_command(&["diff", "-M0", "--cached"], p);
    assert!(
        String::from_utf8_lossy(&zero.stdout).contains("rename from old.txt"),
        "-M0 uses the 50% default, not a 0% match-everything threshold"
    );

    // `--no-renames` after `-M` turns detection back off.
    let off = run_libra_command(&["diff", "-M", "--no-renames", "--cached"], p);
    assert!(
        !String::from_utf8_lossy(&off.stdout).contains("rename"),
        "--no-renames countermands -M"
    );
}

/// Textconv: a file whose `diff=<driver>` attribute names a driver with a
/// `diff.<driver>.textconv` command has each side converted before diffing. It is
/// on by default; `--no-textconv` diffs the raw bytes.
#[cfg(unix)]
#[test]
fn test_diff_textconv() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // `*.dat` files diff through the `upper` driver, which uppercases content.
    fs::write(p.join(".libra_attributes"), "*.dat diff=upper\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.upper.textconv", "tr a-z A-Z <"], p),
        "set textconv",
    );
    fs::write(p.join("f.dat"), "hello\nworld\nfoo\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "f.dat", ".libra_attributes"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("f.dat"), "hello\nplanet\nfoo\n").unwrap();

    // Default: the diff is of the uppercased (textconv'd) content.
    let conv = run_libra_command(&["diff", "f.dat"], p);
    let cs = String::from_utf8_lossy(&conv.stdout);
    assert!(
        cs.contains(" HELLO") && cs.contains("-WORLD") && cs.contains("+PLANET"),
        "textconv converts both sides before diffing: {cs}"
    );

    // `--no-textconv`: raw content.
    let raw = run_libra_command(&["diff", "--no-textconv", "f.dat"], p);
    let rs = String::from_utf8_lossy(&raw.stdout);
    assert!(
        rs.contains("-world") && rs.contains("+planet") && !rs.contains("PLANET"),
        "--no-textconv diffs the raw bytes: {rs}"
    );

    // A later `-diff` clears the driver (Git's last-match-wins): `z.dat` is not
    // textconv'd even though `*.dat diff=upper` would otherwise match it.
    fs::write(
        p.join(".libra_attributes"),
        "*.dat diff=upper\nz.dat -diff\n",
    )
    .unwrap();
    fs::write(p.join("z.dat"), "low\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".libra_attributes", "z.dat"], p),
        "add z",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "z", "--no-verify"], p),
        "commit z",
    );
    fs::write(p.join("z.dat"), "high\n").unwrap();
    let cleared = run_libra_command(&["diff", "z.dat"], p);
    let zs = String::from_utf8_lossy(&cleared.stdout);
    assert!(
        zs.contains("-low") && zs.contains("+high") && !zs.contains("LOW"),
        "a later -diff clears the textconv driver: {zs}"
    );

    // A detected rename of a textconv'd file converts its content body too.
    fs::write(p.join("r.dat"), "aa\nbb\ncc\ndd\nee\nff\ngg\nhh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.dat"], p), "add r");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "r", "--no-verify"], p),
        "commit r",
    );
    fs::remove_file(p.join("r.dat")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.dat"], p), "stage r deletion");
    fs::write(p.join("r2.dat"), "aa\nbb\nXX\ndd\nee\nff\ngg\nhh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r2.dat"], p), "add r2");
    let rn = run_libra_command(&["diff", "-M", "--cached", "--", "r.dat", "r2.dat"], p);
    let rns = String::from_utf8_lossy(&rn.stdout);
    assert!(
        rns.contains("rename from r.dat") && rns.contains("-CC") && rns.contains("+XX"),
        "a renamed textconv'd file has its body converted, keeping rename headers: {rns}"
    );

    // A failing textconv command is fatal (like Git's "unable to read files to
    // diff"), not a silent fall-back to raw bytes.
    fs::write(
        p.join(".libra_attributes"),
        "*.dat diff=upper\nb.dat diff=bad\n",
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.bad.textconv", "false"], p),
        "set failing textconv",
    );
    fs::write(p.join("b.dat"), "x\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".libra_attributes", "b.dat"], p),
        "add b",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "b", "--no-verify"], p),
        "commit b",
    );
    fs::write(p.join("b.dat"), "y\n").unwrap();
    let failing = run_libra_command(&["diff", "b.dat"], p);
    assert!(
        !failing.status.success()
            && String::from_utf8_lossy(&failing.stderr).contains("textconv filter"),
        "a failing textconv command is fatal: {}",
        String::from_utf8_lossy(&failing.stderr)
    );

    // A rename across drivers resolves each side independently: `*.foo`
    // uppercases, `*.bar` has no driver, so a `old.foo -> new.bar` rename shows
    // the uppercased old side and the raw new side.
    fs::write(p.join(".libra_attributes"), "*.foo diff=upper\n").unwrap();
    fs::write(p.join("old.foo"), "aa\nbb\ncc\ndd\nee\nff\ngg\nhh\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".libra_attributes", "old.foo"], p),
        "add foo",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "foo", "--no-verify"], p),
        "commit foo",
    );
    fs::remove_file(p.join("old.foo")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "old.foo"], p),
        "stage foo deletion",
    );
    fs::write(p.join("new.bar"), "aa\nbb\nzz\ndd\nee\nff\ngg\nhh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.bar"], p), "add bar");
    let xr = run_libra_command(&["diff", "-M", "--cached", "--", "old.foo", "new.bar"], p);
    let xrs = String::from_utf8_lossy(&xr.stdout);
    assert!(
        xrs.contains("rename from old.foo") && xrs.contains("-AA") && xrs.contains("+zz"),
        "per-side drivers: old side uppercased, new side raw: {xrs}"
    );

    // An EXACT rename (identical raw bytes → no content hunk) across differing
    // drivers must still synthesize a body when the converted sides differ.
    fs::write(p.join("ex.foo"), "kk\nll\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ex.foo"], p), "add ex.foo");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ex", "--no-verify"], p),
        "commit ex",
    );
    fs::remove_file(p.join("ex.foo")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "ex.foo"], p),
        "stage ex deletion",
    );
    fs::write(p.join("ex.bar"), "kk\nll\n").unwrap(); // identical raw content
    assert_cli_success(&run_libra_command(&["add", "ex.bar"], p), "add ex.bar");
    let exact = run_libra_command(&["diff", "-M", "--cached", "--", "ex.foo", "ex.bar"], p);
    let exs = String::from_utf8_lossy(&exact.stdout);
    assert!(
        exs.contains("similarity index 100%") && exs.contains("-KK") && exs.contains("+kk"),
        "exact rename across drivers synthesizes a converted body: {exs}"
    );

    // A textconv whose output is non-empty for EMPTY input must not fabricate
    // content for the missing side of an added file.
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.pre.textconv", "sed s/^/L:/"], p),
        "set prefix textconv",
    );
    fs::write(p.join(".libra_attributes"), "*.pre diff=pre\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".libra_attributes"], p),
        "add attrs",
    );
    fs::write(p.join("n.pre"), "one\ntwo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "n.pre"], p), "add n.pre");
    let added = run_libra_command(&["diff", "--cached", "n.pre"], p);
    let adds = String::from_utf8_lossy(&added.stdout);
    assert!(
        adds.contains("+L:one") && !adds.lines().any(|l| l.starts_with("-L:")),
        "an added file's absent old side is not textconv'd into fake removals: {adds}"
    );
}

/// A normal textconv'd file whose CONTENT contains a literal `<LargeFile>` line
/// must still be converted — the over-large sentinel is only matched as a line
/// prefix, and hunk content is `+`/`-`/space-prefixed, so it never matches.
#[cfg(unix)]
#[test]
fn test_diff_textconv_literal_largefile_content() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join(".libra_attributes"), "*.dat diff=upper\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.upper.textconv", "tr a-z A-Z <"], p),
        "set textconv",
    );
    fs::write(p.join("x.dat"), "<LargeFile>abc\nkeep\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "x.dat", ".libra_attributes"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("x.dat"), "<LargeFile>xyz\nkeep\n").unwrap();
    let out = run_libra_command(&["diff", "x.dat"], p);
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.contains("-<LARGEFILE>ABC") && s.contains("+<LARGEFILE>XYZ"),
        "a literal <LargeFile> content line is still textconv'd: {s}"
    );
}

/// A file with a NUL byte is detected as binary: it shows `Binary files … differ`
/// by default, `Bin <old> -> <new> bytes` under `--stat`, `-`/`-` under
/// `--numstat`, and a `GIT binary patch` (full-index header + base85 `literal`
/// chunks) under `--binary`.
#[test]
fn test_diff_binary() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("b.bin"), b"A\x00B\x00C\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.bin"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("b.bin"), b"A\x00X\x00Y\x00Z\n").unwrap();

    // Default: Binary files differ, no content hunk.
    let def = run_libra_command(&["diff", "b.bin"], p);
    let ds = String::from_utf8_lossy(&def.stdout);
    assert!(
        ds.contains("Binary files a/b.bin and b/b.bin differ") && !ds.contains("@@ "),
        "default shows Binary files differ: {ds:?}"
    );

    // --stat: Bin <old> -> <new> bytes.
    let stat = run_libra_command(&["diff", "--stat", "b.bin"], p);
    assert!(
        String::from_utf8_lossy(&stat.stdout).contains("b.bin | Bin 6 -> 8 bytes"),
        "--stat shows Bin sizes: {:?}",
        String::from_utf8_lossy(&stat.stdout)
    );

    // --numstat: dashes for binary.
    let num = run_libra_command(&["diff", "--numstat", "b.bin"], p);
    assert!(
        String::from_utf8_lossy(&num.stdout).contains("-\t-\tb.bin"),
        "--numstat shows -/- for binary: {:?}",
        String::from_utf8_lossy(&num.stdout)
    );

    // --binary: GIT binary patch with a full-index header and forward+reverse
    // literal chunks.
    let bin = run_libra_command(&["diff", "--binary", "b.bin"], p);
    let bs = String::from_utf8_lossy(&bin.stdout);
    assert!(
        bs.contains("GIT binary patch")
            && bs.contains("literal 8")
            && bs.contains("literal 6")
            // full (40-hex sha1) index, not the abbreviated 7-char form
            && bs.lines().any(|l| l.starts_with("index ") && l.len() > 80),
        "--binary emits a GIT binary patch with full index: {bs:?}"
    );
    // The patch must end with the blank-line terminator Git's parser requires
    // (so `git apply` accepts it); the renderer must not trim it.
    assert!(
        bs.ends_with("\n\n"),
        "--binary patch keeps its trailing blank-line terminator: {bs:?}"
    );

    // A non-UTF-8 file with NO NUL is still detected (git_internal collapses it to
    // a bare marker) and reformatted to the full "Binary files a/… and b/…" form.
    fs::write(p.join("u.bin"), b"\xff\xfe\xfd\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "u.bin"], p), "add u");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "u", "--no-verify"], p),
        "commit u",
    );
    fs::write(p.join("u.bin"), b"\xff\xfe\xfc\n").unwrap();
    let nonutf8 = run_libra_command(&["diff", "u.bin"], p);
    assert!(
        String::from_utf8_lossy(&nonutf8.stdout)
            .contains("Binary files a/u.bin and b/u.bin differ"),
        "non-UTF-8 binary uses the full a/… b/… label form: {:?}",
        String::from_utf8_lossy(&nonutf8.stdout)
    );

    // `--binary` is `--full-index` for text files in the same diff too.
    fs::write(p.join("t.txt"), "one\ntwo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t.txt"], p), "add t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t", "--no-verify"], p),
        "commit t",
    );
    fs::write(p.join("t.txt"), "one\nTWO\n").unwrap();
    let txt = run_libra_command(&["diff", "--binary", "t.txt"], p);
    assert!(
        String::from_utf8_lossy(&txt.stdout)
            .lines()
            .any(|l| l.starts_with("index ") && l.len() > 80),
        "--binary full-indexes text files too: {:?}",
        String::from_utf8_lossy(&txt.stdout)
    );

    // A TEXT file whose content contains a literal `Binary files differ` line must
    // NOT be misdetected as binary (the bare marker is matched exactly, and a
    // context line is `  `/`+`/`-`-prefixed).
    fs::write(p.join("c.txt"), "Binary files differ\nkeep\nold\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add c");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], p),
        "commit c",
    );
    fs::write(p.join("c.txt"), "Binary files differ\nkeep\nnew\n").unwrap();
    let ctx = run_libra_command(&["diff", "c.txt"], p);
    let cx = String::from_utf8_lossy(&ctx.stdout);
    assert!(
        cx.contains("-old") && cx.contains("+new") && !cx.contains("a/c.txt and b/c.txt differ"),
        "a text file with a 'Binary files differ' context line stays a content diff: {cx:?}"
    );
}

/// A detected rename (`-M`) of a non-UTF-8 binary file (no NUL) is shown as a
/// rename + `Binary files … differ`, not a lossy content diff — the rename body
/// was reconstructed via lossy UTF-8, so detection scans the actual blob bytes.
#[test]
fn test_diff_binary_rename() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // 10 non-UTF-8 lines; rename + change one line → high similarity.
    let mut old = Vec::new();
    for _ in 0..10 {
        old.extend_from_slice(b"\xff\xfe\xfd\n");
    }
    fs::write(p.join("old.bin"), &old).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.bin"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::remove_file(p.join("old.bin")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.bin"], p), "stage deletion");
    let mut new = Vec::new();
    for _ in 0..9 {
        new.extend_from_slice(b"\xff\xfe\xfd\n");
    }
    new.extend_from_slice(b"\xaa\xbb\xcc\n");
    fs::write(p.join("new.bin"), &new).unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.bin"], p), "add new");

    let out = run_libra_command(&["diff", "-M", "--cached"], p);
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.contains("rename from old.bin")
            && s.contains("Binary files a/old.bin and b/new.bin differ")
            && !s.contains("@@ "),
        "a non-UTF-8 binary rename shows rename headers + Binary files differ: {s:?}"
    );

    // An EXACT binary rename (identical bytes) is header-only — no "Binary files
    // … differ" body (matching Git, which shows similarity 100% + rename headers).
    fs::write(p.join("ex.bin"), b"\xff\xfe\xfd\x00\xfc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ex.bin"], p), "add ex");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ex", "--no-verify"], p),
        "commit ex",
    );
    fs::remove_file(p.join("ex.bin")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "ex.bin"], p),
        "stage ex deletion",
    );
    fs::write(p.join("ex2.bin"), b"\xff\xfe\xfd\x00\xfc\n").unwrap(); // identical bytes
    assert_cli_success(&run_libra_command(&["add", "ex2.bin"], p), "add ex2");
    let exact = run_libra_command(&["diff", "-M", "--cached", "--", "ex.bin", "ex2.bin"], p);
    let es = String::from_utf8_lossy(&exact.stdout);
    assert!(
        es.contains("similarity index 100%")
            && es.contains("rename from ex.bin")
            && !es.contains("Binary files"),
        "an exact binary rename is header-only, no Binary-files body: {es:?}"
    );
    // It is still binary metadata: `--stat` shows a bare `Bin` (no sizes, since the
    // content is unchanged), `--numstat` shows `-`/`-`.
    let xstat = run_libra_command(
        &[
            "diff", "-M", "--cached", "--stat", "--", "ex.bin", "ex2.bin",
        ],
        p,
    );
    assert!(
        String::from_utf8_lossy(&xstat.stdout).contains("ex.bin => ex2.bin | Bin\n"),
        "exact binary rename --stat is a bare `Bin`: {:?}",
        String::from_utf8_lossy(&xstat.stdout)
    );
    let xnum = run_libra_command(
        &[
            "diff",
            "-M",
            "--cached",
            "--numstat",
            "--",
            "ex.bin",
            "ex2.bin",
        ],
        p,
    );
    assert!(
        String::from_utf8_lossy(&xnum.stdout).contains("-\t-\tex.bin => ex2.bin"),
        "exact binary rename --numstat is `-`/`-`: {:?}",
        String::from_utf8_lossy(&xnum.stdout)
    );
}

/// `--color-moved` colors moved lines (removed in one place, added in another)
/// with a distinct color under `--color=always`; `--color=never`, omitting the
/// flag, or `--no-color-moved` leaves them as normal add/remove colors. An
/// invalid mode is a usage error.
#[test]
fn test_diff_color_moved() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "keepA\nkeepB\nblock1\nblock2\nblock3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    // Move keepA/keepB to the end.
    fs::write(p.join("f.txt"), "block1\nblock2\nblock3\nkeepA\nkeepB\n").unwrap();

    // `--color=always --color-moved=plain`: moved lines get the bold magenta
    // (removed, `1;35`) / bold cyan (added, `1;36`) move colors.
    let moved = run_libra_command(
        &["diff", "--color=always", "--color-moved=plain", "f.txt"],
        p,
    );
    let ms = String::from_utf8_lossy(&moved.stdout);
    assert!(
        ms.contains("\u{1b}[1;35m") && ms.contains("\u{1b}[1;36m"),
        "moved lines are bold magenta/cyan: {ms:?}"
    );

    // Without --color-moved, moved lines use the normal red/green.
    let plain = run_libra_command(&["diff", "--color=always", "f.txt"], p);
    let ps = String::from_utf8_lossy(&plain.stdout);
    assert!(
        !ps.contains("\u{1b}[1;35m") && ps.contains("\u{1b}[31m") && ps.contains("\u{1b}[32m"),
        "without --color-moved, normal red/green: {ps:?}"
    );

    // `--color=never` suppresses all color, including move color.
    let never = run_libra_command(
        &["diff", "--color=never", "--color-moved=plain", "f.txt"],
        p,
    );
    assert!(
        !String::from_utf8_lossy(&never.stdout).contains("\u{1b}["),
        "--color=never emits no ANSI"
    );

    // An invalid mode is a usage error.
    let bad = run_libra_command(&["diff", "--color-moved=bogus", "f.txt"], p);
    assert!(
        !bad.status.success()
            && String::from_utf8_lossy(&bad.stderr).contains("invalid argument to color-moved"),
        "invalid --color-moved mode is rejected"
    );

    // Bare `--color-moved` followed by a pathspec must NOT swallow the pathspec as
    // the mode (`require_equals` makes the value `=`-attached only).
    let bare = run_libra_command(&["diff", "--color=always", "--color-moved", "f.txt"], p);
    assert!(
        bare.status.success(),
        "bare --color-moved + pathspec is not a usage error: {}",
        String::from_utf8_lossy(&bare.stderr)
    );

    // A moved line whose content begins with `--` (rendered `---…` for the
    // removal) is still detected/colored, not mistaken for a `--- a/<path>` header.
    fs::write(p.join("g.txt"), "--dashline\nkeepX\nkeepY\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "g.txt"], p), "add g");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "g", "--no-verify"], p),
        "commit g",
    );
    fs::write(p.join("g.txt"), "keepX\nkeepY\n--dashline\n").unwrap();
    let dash = run_libra_command(
        &["diff", "--color=always", "--color-moved=plain", "g.txt"],
        p,
    );
    let ds = String::from_utf8_lossy(&dash.stdout);
    assert!(
        ds.contains("\u{1b}[1;35m---dashline\u{1b}[m")
            && ds.contains("\u{1b}[1;36m+\u{1b}[m\u{1b}[1;36m--dashline\u{1b}[m"),
        "a `--`-prefixed moved body line is colored as moved, not skipped: {ds:?}"
    );
}

/// `-M --relative=<dir>` strips the directory prefix from BOTH sides of a rename
/// — the `a/`/`rename from`/`--- ` old-side headers and the `rename_from` field,
/// not just the new path — so no header keeps the stripped prefix.
#[test]
fn test_diff_rename_relative_strips_both_sides() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("sub/old.txt"), "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "sub/old.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::remove_file(p.join("sub/old.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "sub/old.txt"], p),
        "stage deletion",
    );
    fs::write(p.join("sub/new.txt"), "a\nb\nZ\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "sub/new.txt"], p), "add new");

    let patch = run_libra_command(&["diff", "-M", "--relative=sub", "--cached"], p);
    let ps = String::from_utf8_lossy(&patch.stdout);
    assert!(
        ps.contains("diff --git a/old.txt b/new.txt")
            && ps.contains("rename from old.txt")
            && ps.contains("--- a/old.txt")
            && !ps.contains("sub/"),
        "both rename sides are stripped in the patch headers: {ps}"
    );
    let ns = run_libra_command(
        &["diff", "-M", "--relative=sub", "--cached", "--name-status"],
        p,
    );
    assert_eq!(
        String::from_utf8_lossy(&ns.stdout).trim_end(),
        "R087\told.txt\tnew.txt",
    );
}

/// A rename that straddles the `--relative` boundary is NOT folded: the prefix
/// restriction is applied before rename pairing (like Git), so the in-prefix side
/// shows as a plain add or delete.
#[test]
fn test_diff_rename_relative_boundary_is_not_a_rename() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::create_dir_all(p.join("sub")).unwrap();
    // old.txt (outside sub) renamed to sub/new.txt (inside sub).
    fs::write(p.join("old.txt"), "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::remove_file(p.join("old.txt")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "stage deletion");
    fs::write(p.join("sub/new.txt"), "a\nb\nZ\nd\ne\nf\ng\nh\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "sub/new.txt"], p), "add new");

    // Under --relative=sub only the in-prefix new side survives, as a plain add.
    let ns = run_libra_command(
        &["diff", "-M", "--relative=sub", "--cached", "--name-status"],
        p,
    );
    assert_eq!(String::from_utf8_lossy(&ns.stdout).trim_end(), "A\tnew.txt");
}

/// A reordered-but-same-content rename scores 100% (the chunk multiset is equal),
/// yet the blobs differ: `-M` reports it as a rename WITH a content body (like
/// Git), while `-M100%` is exact-only and leaves it as add + delete.
#[test]
fn test_diff_rename_full_similarity_non_identical() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("old.txt"), "a\nb\nc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::remove_file(p.join("old.txt")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "stage deletion");
    fs::write(p.join("new.txt"), "c\nb\na\n").unwrap(); // reordered: same multiset
    assert_cli_success(&run_libra_command(&["add", "new.txt"], p), "add new");

    // `-M`: a 100%-similar but non-identical rename still shows its body.
    let m = run_libra_command(&["diff", "-M", "--cached"], p);
    let ms = String::from_utf8_lossy(&m.stdout);
    assert!(
        ms.contains("similarity index 100%")
            && ms.contains("rename from old.txt")
            && ms.contains("\n@@ "),
        "a reordered 100% rename still carries a content body: {ms}"
    );

    // `-M100%` is exact-only: reordered content is not byte-identical → add+delete.
    let exact = run_libra_command(&["diff", "-M100%", "--cached"], p);
    let es = String::from_utf8_lossy(&exact.stdout);
    assert!(
        !es.contains("rename") && es.contains("new file mode") && es.contains("deleted file mode"),
        "-M100% does not fold a non-identical pair: {es}"
    );
}

#[test]
fn test_diff_ignore_cr_at_eol() {
    // `--ignore-cr-at-eol` (lore.md §1.4): a CRLF↔LF-only change drops out;
    // trailing-space or mid-line `\r` changes still show; stronger whitespace
    // flags take precedence.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_f = |content: &str, msg: &str| {
        std::fs::write(p.join("f.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit f",
        );
    };
    let out =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).into_owned();

    // 1) LF → CRLF only: plain diff shows it, the flag drops the file entirely.
    commit_f("alpha\nbeta\ngamma\n", "base lf");
    std::fs::write(p.join("f.txt"), "alpha\r\nbeta\r\ngamma\r\n").unwrap();
    assert!(
        !out(&["diff", "f.txt"]).trim().is_empty(),
        "plain diff shows the CRLF-only change"
    );
    assert!(
        out(&["diff", "--ignore-cr-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "--ignore-cr-at-eol drops a CRLF-only change"
    );
    assert!(
        out(&["diff", "--ignore-cr-at-eol", "--numstat", "f.txt"])
            .trim()
            .is_empty(),
        "numstat reflects the re-diff (no changes)"
    );
    let exit = run_libra_command(&["diff", "--ignore-cr-at-eol", "--exit-code", "f.txt"], p);
    assert_eq!(
        exit.status.code(),
        Some(0),
        "--exit-code sees no differences under the flag"
    );

    // 2) Trailing-space-only change STILL shows (distinguishes from
    //    --ignore-space-at-eol, which would drop it).
    commit_f("one\ntwo\n", "base spaces");
    std::fs::write(p.join("f.txt"), "one   \ntwo\n").unwrap();
    assert!(
        !out(&["diff", "--ignore-cr-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "trailing-space change is a real change under --ignore-cr-at-eol"
    );
    assert!(
        out(&["diff", "--ignore-space-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "sanity: --ignore-space-at-eol drops the same change"
    );

    // 3) Mid-line \r is a real change (only the final \r is stripped).
    commit_f("a\rb\n", "base midcr");
    std::fs::write(p.join("f.txt"), "ab\n").unwrap();
    assert!(
        !out(&["diff", "--ignore-cr-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "mid-line \\r removal is a real change"
    );

    // 4) Precedence: `-b --ignore-cr-at-eol` behaves as `-b` (a space-amount
    //    change is dropped even though cr-at-eol alone would keep it).
    commit_f("x  y\n", "base b");
    std::fs::write(p.join("f.txt"), "x y\n").unwrap();
    assert!(
        out(&["diff", "-b", "--ignore-cr-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "-b wins over --ignore-cr-at-eol"
    );

    // 5) Double-CR ending: `a\r\r\n` vs `a\r\n` matches Git (equal) and —
    //    with strip-all normalization — behaves identically on the plain and
    //    the --ignore-blank-lines composition paths.
    commit_f("a\r\r\ntail\n", "base doublecr");
    std::fs::write(p.join("f.txt"), "a\r\ntail\n").unwrap();
    assert!(
        out(&["diff", "--ignore-cr-at-eol", "f.txt"])
            .trim()
            .is_empty(),
        "double-CR vs single-CR ending is ignored (matches Git)"
    );
    assert!(
        out(&[
            "diff",
            "--ignore-cr-at-eol",
            "--ignore-blank-lines",
            "f.txt"
        ])
        .trim()
        .is_empty(),
        "the ignore-blank composition path agrees (consistent record semantics)"
    );
}

#[test]
fn test_diff_ignore_cr_at_eol_composes_with_ignore_blank_lines() {
    // Composition (Git's xdl_blankline): under ANY whitespace flag an
    // all-whitespace line counts as blank — so with --ignore-cr-at-eol both a
    // "\r"-terminated blank line AND a space-only line count as blank, and a
    // change adding only such lines drops out.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("f.txt"), "top\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit f",
    );
    // Insert a CRLF blank line and a space-only line between top and bottom.
    std::fs::write(p.join("f.txt"), "top\n\r\n   \nbottom\n").unwrap();
    let out =
        |args: &[&str]| String::from_utf8_lossy(&run_libra_command(args, p).stdout).into_owned();
    assert!(
        !out(&["diff", "--ignore-blank-lines", "f.txt"])
            .trim()
            .is_empty(),
        "without a whitespace flag a \\r-only line is NOT blank (Git parity)"
    );
    assert!(
        out(&[
            "diff",
            "--ignore-blank-lines",
            "--ignore-cr-at-eol",
            "f.txt"
        ])
        .trim()
        .is_empty(),
        "with --ignore-cr-at-eol both the CRLF blank and the space-only line count blank"
    );
}

// ---------------------------------------------------------------------------
// Positional revisions + `--` disambiguation (lore.md §1.4): Git's
// `diff [<revision>...] [--] [<path>...]` grammar.
// ---------------------------------------------------------------------------

/// Two commits diverging on f.txt; returns (repo, c1, c2) with a dirty worktree
/// change on top.
fn positional_diff_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let rev = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    fs::write(p.join("f.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = rev("HEAD");
    fs::write(p.join("f.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = rev("HEAD");
    fs::write(p.join("f.txt"), "three\n").unwrap(); // dirty worktree
    (repo, c1, c2)
}

#[test]
fn test_diff_positional_single_rev() {
    let (repo, c1, _c2) = positional_diff_repo();
    let p = repo.path();
    let positional = run_libra_command(&["diff", &c1], p);
    assert_cli_success(&positional, "diff <rev>");
    let flagged = run_libra_command(&["diff", "--old", &c1], p);
    assert_eq!(
        String::from_utf8_lossy(&positional.stdout),
        String::from_utf8_lossy(&flagged.stdout),
        "diff <rev> equals diff --old <rev> (rev vs worktree)"
    );
    assert!(
        String::from_utf8_lossy(&positional.stdout).contains("+three"),
        "compares against the dirty worktree"
    );
}

#[test]
fn test_diff_positional_two_revs_equals_two_dot() {
    let (repo, c1, c2) = positional_diff_repo();
    let p = repo.path();
    let spaced = run_libra_command(&["diff", &c1, &c2], p);
    assert_cli_success(&spaced, "diff A B");
    let glued = run_libra_command(&["diff", &format!("{c1}..{c2}")], p);
    assert_eq!(
        String::from_utf8_lossy(&spaced.stdout),
        String::from_utf8_lossy(&glued.stdout),
        "diff A B is byte-identical to diff A..B"
    );
    // Order defines old/new: B A is the inverse.
    let reversed = run_libra_command(&["diff", &c2, &c1], p);
    let rs = String::from_utf8_lossy(&reversed.stdout);
    assert!(
        rs.contains("+one") && rs.contains("-two"),
        "diff B A inverts the sides: {rs}"
    );
    // A pathspec after the two revisions filters the diff.
    let filtered = run_libra_command(&["diff", &c1, &c2, "f.txt"], p);
    assert!(
        String::from_utf8_lossy(&filtered.stdout).contains("-one"),
        "trailing pathspec filters the two-rev diff"
    );
    let missed = run_libra_command(&["diff", &c1, &c2, "--", "nosuch.txt"], p);
    assert!(
        String::from_utf8_lossy(&missed.stdout).trim().is_empty(),
        "post-'--' pathspec needs no existence check and filters to nothing"
    );
}

#[test]
fn test_diff_positional_staged_rev() {
    let (repo, c1, c2) = positional_diff_repo();
    let p = repo.path();
    let positional = run_libra_command(&["diff", "--cached", &c1], p);
    assert_cli_success(&positional, "diff --cached <rev>");
    let flagged = run_libra_command(&["diff", "--old", &c1, "--staged"], p);
    assert_eq!(
        String::from_utf8_lossy(&positional.stdout),
        String::from_utf8_lossy(&flagged.stdout),
        "diff --cached <rev> equals diff --old <rev> --staged"
    );
    // Two revisions (or a range) with --staged is an error.
    let two = run_libra_command(&["diff", "--staged", &c1, &c2], p);
    assert_eq!(
        two.status.code(),
        Some(129),
        "--staged rejects two revs (LBR-CLI-002)"
    );
    let range = run_libra_command(&["diff", "--staged", &format!("{c1}..{c2}")], p);
    assert_eq!(
        range.status.code(),
        Some(129),
        "--staged rejects a range (LBR-CLI-002)"
    );
}

#[test]
fn test_diff_ambiguous_and_unknown_arguments() {
    let (repo, _c1, _c2) = positional_diff_repo();
    let p = repo.path();
    // A name that is BOTH a branch and a file.
    assert_cli_success(&run_libra_command(&["branch", "x"], p), "branch x");
    fs::write(p.join("x"), "content\n").unwrap();
    let amb = run_libra_command(&["diff", "x"], p);
    // Libra CLI-category errors exit 129 (LBR-CLI-002), vs Git's 128 die() —
    // consistent with the existing invalid-revision path; documented divergence.
    assert_eq!(amb.status.code(), Some(129), "ambiguous argument errors");
    assert!(
        String::from_utf8_lossy(&amb.stderr).contains("ambiguous argument 'x'"),
        "names the token: {}",
        String::from_utf8_lossy(&amb.stderr)
    );
    // `--` forces the path reading; a rev before `--` forces the revision one.
    let as_path = run_libra_command(&["diff", "--", "x"], p);
    assert_cli_success(&as_path, "diff -- x path-filters");
    let as_rev = run_libra_command(&["diff", "x", "--", "f.txt"], p);
    assert_cli_success(&as_rev, "diff x -- f.txt uses x as a revision");
    // Unknown token: neither revision nor path.
    let unk = run_libra_command(&["diff", "no-such-thing"], p);
    assert_eq!(unk.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&unk.stderr)
            .contains("unknown revision or path not in the working tree"),
        "{}",
        String::from_utf8_lossy(&unk.stderr)
    );
    // Three revisions with default patch output is unsupported (DIFF-12 AC5 /
    // DEFER-DIFF-02: dense combined patch is deferred; `--name-only` and `--raw`
    // are accepted for 3+ revisions).
    let many = run_libra_command(&["diff", "HEAD", "HEAD", "HEAD"], p);
    assert!(
        !many.status.success(),
        "three revisions default patch rejected"
    );
    assert!(
        many.stdout.is_empty(),
        "stdout must be empty on rejection: {}",
        String::from_utf8_lossy(&many.stdout)
    );
    assert!(
        String::from_utf8_lossy(&many.stderr).contains("LBR-UNSUPPORTED-001"),
        "{}",
        String::from_utf8_lossy(&many.stderr)
    );
}

#[test]
fn test_diff_three_dot_positional_and_no_merge_base() {
    // Fork: base -> (main: c-main) and (feature: c-feat).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let rev = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let base = rev("HEAD");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(&run_libra_command(&["checkout", "feature"], p), "co feat");
    fs::write(p.join("f.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat", "--no-verify"], p),
        "commit feat",
    );
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    fs::write(p.join("f.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );

    // A...B diffs merge-base(A,B) vs B.
    let three = run_libra_command(&["diff", "main...feature"], p);
    assert_cli_success(&three, "three-dot");
    let explicit = run_libra_command(&["diff", "--old", &base, "--new", "feature"], p);
    assert_eq!(
        String::from_utf8_lossy(&three.stdout),
        String::from_utf8_lossy(&explicit.stdout),
        "A...B equals --old <merge-base> --new B"
    );
}

/// WT-06 / issue #476 M-ITA-VIEW V4–V6: `add -N` is rendered as a NEW file by
/// the worktree diff, is absent from `--cached`, and appears in `diff HEAD`.
#[test]
fn test_diff_intent_to_add_as_new_file() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    // V4: the unstaged diff compares /dev/null with the worktree content.
    let diff = run_libra_command(&["diff"], root);
    assert_cli_success(&diff, "diff");
    let text = String::from_utf8_lossy(&diff.stdout);
    assert!(
        text.contains("new file mode 100644"),
        "V4 expected a new-file header: {text:?}"
    );
    assert!(text.contains("+new"), "V4 content: {text:?}");

    // V5: the empty-blob placeholder is not staged content.
    let cached = run_libra_command(&["diff", "--cached"], root);
    assert_cli_success(&cached, "diff --cached");
    assert!(
        cached.stdout.is_empty(),
        "V5 diff --cached must be empty: {:?}",
        String::from_utf8_lossy(&cached.stdout)
    );

    // V6: HEAD-vs-worktree also reports the new file.
    let head = run_libra_command(&["diff", "HEAD"], root);
    assert_cli_success(&head, "diff HEAD");
    let head_text = String::from_utf8_lossy(&head.stdout);
    assert!(
        head_text.contains("new file mode 100644") && head_text.contains("+new"),
        "V6 diff HEAD: {head_text:?}"
    );
}

// ---------------------------------------------------------------------------
// issue #524: `--dirstat-by-file` and the explicit classification of the
// recognised-but-unimplemented diff options.
// ---------------------------------------------------------------------------

/// `--dirstat-by-file[=<param>]` is `--dirstat=files[,<param>]`: same output,
/// same threshold/cumulative parameters.
#[test]
fn diff_dirstat_by_file_matches_the_files_parameter() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    fs::create_dir_all(root.join("d1")).expect("mkdir d1");
    fs::write(root.join("d1/a"), "a\n").expect("write a");
    fs::write(root.join("d1/b"), "b\n").expect("write b");
    super::assert_cli_success(&run_libra_command(&["add", "."], root), "stage d1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "d1", "--no-verify"], root),
        "commit d1",
    );
    fs::write(root.join("d1/a"), "a2\n").expect("change a");
    fs::write(root.join("d1/b"), "b2\n").expect("change b");
    super::assert_cli_success(&run_libra_command(&["add", "."], root), "stage changes");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "d1b", "--no-verify"], root),
        "commit d1b",
    );

    for (by_file_args, files_args) in [
        (
            vec!["diff", "--dirstat-by-file", "HEAD^", "HEAD"],
            vec!["diff", "--dirstat=files", "HEAD^", "HEAD"],
        ),
        (
            vec!["diff", "--dirstat-by-file=10", "HEAD^", "HEAD"],
            vec!["diff", "--dirstat=files,10", "HEAD^", "HEAD"],
        ),
        (
            vec!["diff", "--dirstat-by-file=10,cumulative", "HEAD^", "HEAD"],
            vec!["diff", "--dirstat=files,10,cumulative", "HEAD^", "HEAD"],
        ),
    ] {
        let by_file = run_libra_command(&by_file_args, root);
        super::assert_cli_success(&by_file, "rebase --dirstat-by-file");
        let files = run_libra_command(&files_args, root);
        super::assert_cli_success(&files, "--dirstat=files");
        assert_eq!(
            String::from_utf8_lossy(&by_file.stdout),
            String::from_utf8_lossy(&files.stdout),
            "{by_file_args:?} must match {files_args:?}"
        );
        assert!(
            String::from_utf8_lossy(&by_file.stdout).contains("d1/"),
            "the distribution must name the changed directory: {}",
            String::from_utf8_lossy(&by_file.stdout)
        );
    }
}

/// The recognised-but-unimplemented options are classified with a stable
/// `LBR-UNSUPPORTED-001` diagnostic instead of clap's unknown-option error.
#[test]
fn diff_unimplemented_options_are_classified() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    let args = ["diff", "--cc", "--raw"];
    let out = run_libra_command(&args, root);
    assert_eq!(
        out.status.code(),
        Some(128),
        "{args:?} must fail with the unsupported class: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-UNSUPPORTED-001") && stderr.contains("is not implemented"),
        "{args:?} must be classified, not reported as unknown: {stderr}"
    );
}

/// issue #524 (scenario 1's `--color` shape): a bare `--color` means `always`
/// and must not swallow the subcommand, matching Git's `--color[=<when>]`.
#[test]
fn diff_bare_color_flag_means_always() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("tracked.txt"), "changed\n").expect("dirty tracked.txt");

    // `diff --color` (bare) is accepted.
    let bare = run_libra_command(&["diff", "--color"], root);
    super::assert_cli_success(&bare, "diff --color");

    // `--color <subcommand>` must not consume the subcommand as its value.
    let leading = run_libra_command(&["--color", "diff"], root);
    super::assert_cli_success(&leading, "--color diff");

    // The explicit forms still work.
    for value in ["--color=never", "--color=always", "--color=auto"] {
        let out = run_libra_command(&["diff", value], root);
        super::assert_cli_success(&out, value);
    }
}

#[test]
fn i1062_explicit_diff_clean_and_real_edits_in_both_formats() {
    use super::add_test::{i1062_ok, i1062_run};
    for format in ["sha1", "sha256"] {
        let temp = super::status_test::i1062_committed_scripts(format);
        let repo = temp.path().join("repo");
        let index = fs::read(repo.join(".libra/index")).unwrap();
        for args in [
            vec!["diff"],
            vec!["diff", "--stat"],
            vec!["diff", "--numstat"],
            vec!["diff", "--quiet"],
            vec!["diff", "--exit-code"],
            vec!["diff", "--raw"],
        ] {
            assert!(i1062_ok(&repo, &args).is_empty(), "{format}: {args:?}");
        }
        let json: serde_json::Value =
            serde_json::from_slice(&i1062_ok(&repo, &["--json", "diff"])).unwrap();
        assert_eq!(json["data"]["files_changed"], 0);
        fs::write(repo.join("probe.ps1"), b"one\r\nedited\r\n").unwrap();
        let patch = i1062_ok(&repo, &["diff", "--full-index", "--", "probe.ps1"]);
        assert!(!patch.contains(&b'\r'), "{format}: {patch:?}");
        let patch = String::from_utf8(patch).unwrap();
        assert!(patch.contains("-two\n+edited\n"), "{patch}");
        assert_eq!(
            i1062_ok(&repo, &["diff", "--numstat", "--", "probe.ps1"]),
            b"1\t1\tprobe.ps1\n"
        );
        for flag in ["--quiet", "--exit-code"] {
            assert_eq!(
                i1062_run(&repo, &["diff", flag, "--", "probe.ps1"])
                    .status
                    .code(),
                Some(1)
            );
        }
        assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), index);
        assert_eq!(
            fs::read(repo.join("probe.ps1")).unwrap(),
            b"one\r\nedited\r\n"
        );
    }
}

#[test]
fn i1062_explicit_diff_attribute_change_invalidates_stat_match() {
    use super::add_test::i1062_ok;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    i1062_ok(&repo, &["config", "user.name", "EOL"]);
    i1062_ok(&repo, &["config", "user.email", "eol@example.test"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    fs::write(repo.join("probe.ps1"), b"one\r\ntwo\r\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "scripts"]);
    i1062_ok(&repo, &["status", "--porcelain"]);
    assert!(i1062_ok(&repo, &["diff", "--", "probe.ps1"]).is_empty());
    let before = fs::metadata(repo.join("probe.ps1"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(repo.join(".gitattributes"), "*.ps1 -text\n").unwrap();
    assert!(!i1062_ok(&repo, &["diff", "--", "probe.ps1"]).is_empty());
    assert_eq!(
        fs::metadata(repo.join("probe.ps1"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    assert!(i1062_ok(&repo, &["diff", "--", "probe.ps1"]).is_empty());
}

#[test]
fn i1062_explicit_diff_keeps_index_and_tree_history_raw() {
    use super::add_test::i1062_ok;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::write(repo.join(".gitattributes"), "*.ps1 -text\n").unwrap();
    i1062_ok(&repo, &["add", ".gitattributes", "probe.ps1"]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "historical CRLF"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 text\n").unwrap();
    i1062_ok(&repo, &["add", "--renormalize", "probe.ps1"]);
    let staged = i1062_ok(&repo, &["diff", "--cached", "--", "probe.ps1"]);
    assert!(!staged.is_empty());
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "normalize"]);
    let historical = i1062_ok(&repo, &["diff", "HEAD~1", "HEAD", "--", "probe.ps1"]);
    assert_eq!(historical, staged);
    fs::remove_file(repo.join(".gitattributes")).unwrap();
    fs::create_dir(repo.join(".gitattributes")).unwrap();
    assert_eq!(
        i1062_ok(&repo, &["diff", "HEAD~1", "HEAD", "--", "probe.ps1"]),
        historical
    );
    assert!(i1062_ok(&repo, &["diff", "--cached", "--", "probe.ps1"]).is_empty());
}

#[test]
fn i1062_failure_diff_attribute_read_cannot_be_clean_success() {
    use super::add_test::i1062_run;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    let index = fs::read(repo.join(".libra/index")).unwrap();
    fs::remove_file(repo.join(".gitattributes")).unwrap();
    fs::create_dir(repo.join(".gitattributes")).unwrap();
    for flag in ["--quiet", "--exit-code", "--stat"] {
        let output = i1062_run(&repo, &["diff", flag, "--", "probe.ps1"]);
        assert_eq!(output.status.code(), Some(128), "{flag}: {:?}", output);
        assert!(String::from_utf8_lossy(&output.stderr).contains(".gitattributes"));
    }
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), index);
    assert_eq!(fs::read(repo.join("probe.ps1")).unwrap(), b"one\r\ntwo\r\n");
}

#[test]
fn i1062_content_view_rename_uses_clean_bytes() {
    use super::add_test::i1062_ok;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::rename(repo.join("probe.ps1"), repo.join("moved.ps1")).unwrap();
    i1062_ok(&repo, &["add", "-N", "moved.ps1"]);
    let patch = String::from_utf8(i1062_ok(&repo, &["diff", "--find-renames=100%"])).unwrap();
    assert!(patch.contains("similarity index 100%"), "{patch}");
    assert!(
        patch.contains("rename from probe.ps1\nrename to moved.ps1"),
        "{patch}"
    );
    assert!(!patch.contains("@@"), "{patch}");
    assert!(!patch.contains('\r'), "{patch}");
}

#[cfg(unix)]
#[test]
fn i1062_content_view_external_and_textconv_keep_raw_inputs() {
    use super::add_test::i1062_ok;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::write(repo.join("probe.ps1"), b"one\r\nedited\r\n").unwrap();
    let driver = temp.path().join("external.sh");
    let capture = temp.path().join("external-input");
    fs::write(
        &driver,
        format!(
            "cat \"$5\" > '{}'\nprintf 'external output\\n'\n",
            capture.display()
        ),
    )
    .unwrap();
    i1062_ok(
        &repo,
        &[
            "config",
            "diff.external",
            &format!("sh '{}'", driver.display()),
        ],
    );
    assert_eq!(
        i1062_ok(&repo, &["diff", "--", "probe.ps1"]),
        b"external output\n"
    );
    assert_eq!(fs::read(&capture).unwrap(), b"one\r\nedited\r\n");
    i1062_ok(&repo, &["config", "--unset", "diff.external"]);
    let converter = temp.path().join("textconv.sh");
    fs::write(
        &converter,
        format!("cp \"$1\" '{}'\ncat \"$1\"\n", capture.display()),
    )
    .unwrap();
    i1062_ok(
        &repo,
        &[
            "config",
            "diff.bytes.textconv",
            &format!("sh '{}'", converter.display()),
        ],
    );
    fs::write(
        repo.join(".gitattributes"),
        "*.ps1 text eol=crlf diff=bytes\n",
    )
    .unwrap();
    i1062_ok(&repo, &["diff", "--", "probe.ps1"]);
    assert_eq!(fs::read(&capture).unwrap(), b"one\r\nedited\r\n");
}

#[test]
fn i1062_content_view_lfs_pointer_uses_raw_payload_digest() {
    use super::add_test::i1062_ok;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::write(
        repo.join(".gitattributes"),
        "*.ps1 filter=lfs text eol=crlf\n",
    )
    .unwrap();
    i1062_ok(&repo, &["add", ".gitattributes", "probe.ps1"]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "LFS script"]);
    assert!(i1062_ok(&repo, &["diff", "--", "probe.ps1"]).is_empty());
    fs::write(repo.join("probe.ps1"), b"one\ntwo\n").unwrap();
    let patch = String::from_utf8(i1062_ok(&repo, &["diff", "--", "probe.ps1"])).unwrap();
    let old = hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        b"one\r\ntwo\r\n",
    ));
    let new = hex::encode(ring::digest::digest(&ring::digest::SHA256, b"one\ntwo\n"));
    assert!(patch.contains(&format!("-oid sha256:{old}")), "{patch}");
    assert!(patch.contains(&format!("+oid sha256:{new}")), "{patch}");
    assert!(patch.contains("-size 10\n"), "{patch}");
    assert!(patch.contains("+size 8\n"), "{patch}");
}

#[cfg(unix)]
#[test]
fn i1062_content_view_symlink_target_is_not_normalized() {
    use super::add_test::{i1062_ok, i1062_run};
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    std::os::unix::fs::symlink("target\r\n", repo.join("link.ps1")).unwrap();
    i1062_ok(&repo, &["add", "link.ps1"]);
    let index = fs::read(repo.join(".libra/index")).unwrap();
    assert!(i1062_ok(&repo, &["diff", "--", "link.ps1"]).is_empty());
    fs::remove_file(repo.join("link.ps1")).unwrap();
    std::os::unix::fs::symlink("target\n", repo.join("link.ps1")).unwrap();
    assert_eq!(
        i1062_run(&repo, &["diff", "--quiet", "--", "link.ps1"])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        i1062_ok(&repo, &["diff", "--name-status", "--", "link.ps1"]),
        b"M\tlink.ps1\n"
    );
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), index);
}

#[test]
fn i1062_content_view_no_index_keeps_filesystem_bytes() {
    use super::add_test::i1062_run;
    let temp = super::status_test::i1062_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    fs::write(repo.join("left.ps1"), b"one\ntwo\n").unwrap();
    fs::write(repo.join("right.ps1"), b"one\r\ntwo\r\n").unwrap();
    let diff = i1062_run(&repo, &["diff", "--no-index", "left.ps1", "right.ps1"]);
    assert_eq!(diff.status.code(), Some(1), "{diff:?}");
    assert!(!diff.stdout.is_empty());
}

#[test]
fn i861_tc1324_own_add_then_mixed_endings_is_clean() {
    use super::add_test::{i861_repo, i1062_index_oid, i1062_ok};
    for format in ["sha1", "sha256"] {
        let temp = i861_repo(format, "crlf.txt text=auto\n");
        let repo = temp.path().join("repo");
        std::fs::write(repo.join("crlf.txt"), b"Hello\r\nWorld\r\n").unwrap();
        i1062_ok(&repo, &["add", ".gitattributes", "crlf.txt"]);
        let oid = i1062_index_oid(&repo, "crlf.txt");
        assert_eq!(
            i1062_ok(&repo, &["cat-file", "-p", &oid]),
            b"Hello\nWorld\n"
        );
        std::fs::write(repo.join("crlf.txt"), b"Hello\r\nWorld\n").unwrap();
        let before = std::fs::read(repo.join(".libra/index")).unwrap();
        for args in [
            vec!["diff", "--quiet", "crlf.txt"],
            vec!["diff", "--exit-code", "crlf.txt"],
            vec!["diff", "crlf.txt"],
        ] {
            assert!(i1062_ok(&repo, &args).is_empty(), "{format}: {args:?}");
        }
        assert_eq!(std::fs::read(repo.join(".libra/index")).unwrap(), before);
        assert_eq!(
            std::fs::read(repo.join("crlf.txt")).unwrap(),
            b"Hello\r\nWorld\n"
        );
    }
}

#[test]
fn i861_real_change_renders_clean_bytes_and_remains_dirty() {
    use super::add_test::{i1062_ok, i1062_run};
    let temp = super::status_test::i861_committed_scripts("sha256");
    let repo = temp.path().join("repo");
    std::fs::write(repo.join("probe.ps1"), b"one\r\nchanged\r\n").unwrap();
    let patch = i1062_ok(&repo, &["diff", "--", "probe.ps1"]);
    let text = String::from_utf8(patch).unwrap();
    assert!(
        text.contains("-two\n") && text.contains("+changed\n"),
        "{text}"
    );
    assert!(!text.contains('\r'));
    assert_eq!(
        i1062_run(&repo, &["diff", "--quiet", "probe.ps1"])
            .status
            .code(),
        Some(1)
    );
}

#[test]
fn i861_history_guard_does_not_normalize_recorded_objects() {
    use super::add_test::{i861_repo, i1062_index_oid, i1062_ok, i1062_run};
    let temp = i861_repo("sha1", "* -text\n");
    let repo = temp.path().join("repo");
    std::fs::write(repo.join("probe.txt"), b"one\r\ntwo\r\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "raw history"]);
    let historical = i1062_index_oid(&repo, "probe.txt");
    std::fs::write(repo.join(".gitattributes"), "* text=auto\n").unwrap();
    i1062_ok(&repo, &["diff", "--quiet", "probe.txt"]);
    std::fs::write(repo.join("probe.txt"), b"one\r\ntwo\n").unwrap();
    assert_eq!(
        i1062_run(&repo, &["diff", "--quiet", "probe.txt"])
            .status
            .code(),
        Some(1)
    );
    i1062_ok(&repo, &["add", "--renormalize", "probe.txt"]);
    assert!(!i1062_ok(&repo, &["diff", "--cached", "--", "probe.txt"]).is_empty());
    assert_eq!(
        i1062_ok(&repo, &["cat-file", "-p", &historical]),
        b"one\r\ntwo\r\n"
    );
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "normalize"]);
    assert!(!i1062_ok(&repo, &["diff", "HEAD~1", "HEAD", "--", "probe.txt"]).is_empty());
}

#[test]
fn i861_failure_index_read_is_not_quiet_success_or_deletion() {
    use super::add_test::{i861_damage_index_blob, i1062_run};
    for corrupt in [false, true] {
        let temp = super::status_test::i861_committed_scripts("sha1");
        let repo = temp.path().join("repo");
        let before = std::fs::read(repo.join(".libra/index")).unwrap();
        i861_damage_index_blob(&repo, "probe.ps1", corrupt);
        for args in [
            vec!["diff", "--quiet", "probe.ps1"],
            vec!["diff", "probe.ps1"],
        ] {
            let output = i1062_run(&repo, &args);
            assert!(!output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("index object"),
                "{output:?}"
            );
        }
        assert_eq!(std::fs::read(repo.join(".libra/index")).unwrap(), before);
    }
}

/// LG-03 (M-HUNK H1..H5): canonical hunk headers across output surfaces.
#[test]
#[serial(cwd)]
fn test_diff_hunk_headers_match_git_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // H4: single-line modification -> `@@ -1 +1 @@`.
    fs::write(p.join("tracked.txt"), "changed\n").unwrap();
    let out = run_libra_command(&["diff"], p);
    assert_cli_success(&out, "diff single-line modify");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("@@ -1 +1 @@"), "{text}");

    // H3: an emptied-but-present file keeps `+++ b/<path>` and `@@ -1 +0,0 @@`.
    fs::write(p.join("tracked.txt"), "").unwrap();
    let out = run_libra_command(&["diff"], p);
    assert_cli_success(&out, "diff emptied");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("+++ b/tracked.txt"), "{text}");
    assert!(text.contains("@@ -1 +0,0 @@"), "{text}");
    assert!(!text.contains("+++ /dev/null"), "{text}");
    assert!(!text.contains("deleted file mode"), "{text}");

    // Restore the tracked file to HEAD's content so the new-file cases start
    // from a clean tree (no commit needed — it is already committed).
    fs::write(p.join("tracked.txt"), "tracked\n").unwrap();

    // H1: a new one-line file via intent-to-add -> `@@ -0,0 +1 @@`.
    fs::write(p.join("new.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-N", "new.txt"], p), "add -N");
    let out = run_libra_command(&["diff"], p);
    assert_cli_success(&out, "diff new one-line file");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("@@ -0,0 +1 @@"), "{text}");

    // H1: a new three-line file -> `@@ -0,0 +1,3 @@`.
    fs::write(p.join("three.txt"), "a\nb\nc\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-N", "three.txt"], p),
        "add -N three",
    );
    let out = run_libra_command(&["diff"], p);
    assert_cli_success(&out, "diff new three-line file");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("@@ -0,0 +1,3 @@"), "{text}");

    // H2: a deleted file -> `deleted file mode`, `+++ /dev/null`, `@@ -1 +0,0 @@`.
    fs::remove_file(p.join("tracked.txt")).unwrap();
    let out = run_libra_command(&["diff"], p);
    assert_cli_success(&out, "diff deleted file");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("deleted file mode"), "{text}");
    assert!(text.contains("+++ /dev/null"), "{text}");
    assert!(text.contains("@@ -1 +0,0 @@"), "{text}");
}

/// LG-08 (M-DIRSTAT R1–R4): `--dirstat` matrices match Git (`t4047` ports).
#[test]
#[serial(cwd)]
fn test_diff_dirstat_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let write = |path: &str, content: &str| {
        fs::create_dir_all(p.join(path).parent().unwrap()).unwrap();
        fs::write(p.join(path), content).unwrap();
    };
    write("dir1/sub/x", "a\nb\nc\n");
    write("dir1/sub/y", "a\nb\nc\n");
    write("dir1/new.txt", "old\n");
    write("dir2/z", "a\nb\n");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    write("dir1/sub/x", "a\nb\nc\nd\ne\nf\n");
    write("dir1/sub/y", "a\nb\nc\nd\ne\nf\n");
    write("dir1/new.txt", "a\nb\n");
    write("dir2/z", "a\nb\nc\n");

    let run = |args: &[&str]| -> String {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "diff dirstat");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // R1: default `changes` uses Git's byte damage.
    assert_eq!(
        run(&["diff", "--dirstat"]),
        "  54.5% dir1/sub/\n  36.3% dir1/\n   9.0% dir2/\n"
    );
    // R2: `files,0` counts files with a 0% threshold.
    assert_eq!(
        run(&["diff", "--dirstat=files,0"]),
        "  50.0% dir1/sub/\n  25.0% dir1/\n  25.0% dir2/\n"
    );
    // R3: `--cumulative` keeps child counts in the parent total.
    assert_eq!(
        run(&["diff", "--dirstat", "--cumulative"]),
        "  54.5% dir1/sub/\n  90.9% dir1/\n   9.0% dir2/\n"
    );
    // R4: `-X` is the short form; `--dirstat-by-file` is `files`.
    assert_eq!(
        run(&["diff", "-X"]),
        "  54.5% dir1/sub/\n  36.3% dir1/\n   9.0% dir2/\n"
    );
    assert_eq!(
        run(&["diff", "--dirstat-by-file"]),
        "  50.0% dir1/sub/\n  25.0% dir1/\n  25.0% dir2/\n"
    );
}

/// LG-16 (M-GCTX X5): unified hunk headers share the default function rule.
#[test]
#[serial(cwd)]
fn test_diff_hunk_header_function_context() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let mut content = String::new();
    for number in 1..=8 {
        content.push_str(&format!("{number}\n"));
    }
    content.push_str("g\nx\nz\n");
    fs::write(p.join("f.txt"), &content).unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("f.txt"), content.replace("\nx\nz\n", "\nx\nw\n")).unwrap();
    let out = run_libra_command(&["diff", "-U1", "f.txt"], p);
    assert_cli_success(&out, "diff -U1");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("@@ -10,2 +10,2 @@ g"), "{text}");
}

/// MC-31 AC-5: CLI `diff --cached --name-status` still detects renames when
/// `diff.renames = true` (bounded MCP diff disabling renames does not alter CLI).
#[test]
fn cli_rename_detection_unchanged() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "diff.renames", "true"], p),
        "enable diff.renames",
    );
    fs::write(p.join("old.txt"), "line 1\nline 2\nline 3\nline 4\n").expect("write old.txt");
    assert_cli_success(&run_libra_command(&["add", "old.txt"], p), "add old.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add old.txt", "--no-verify"], p),
        "commit old.txt",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "old.txt", "new.txt"], p),
        "stage rename",
    );
    let out = run_libra_command(&["diff", "--cached", "--name-status"], p);
    assert_cli_success(&out, "diff --cached --name-status");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| line.starts_with('R')
            && line.contains("old.txt")
            && line.contains("new.txt")),
        "CLI rename detection must remain unchanged:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// plan-20261117-diff DIFF-06 (#807): `--patch-with-raw`, `--patch-with-stat`,
// and `--cumulative` with `--no-patch`
// ---------------------------------------------------------------------------

#[test]
fn patch_with_raw_stat_and_cumulative_no_patch() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn run_git(repo: &Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    fn write_f06_committed(root: &Path) {
        fs::create_dir_all(root.join("d/e")).expect("create d/e");
        fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt");
        fs::write(root.join("d/b.txt"), "x\n").expect("write d/b.txt");
        fs::write(root.join("d/e/c.txt"), "c\n").expect("write d/e/c.txt");
        fs::write(root.join("x.sh"), "echo x\n").expect("write x.sh");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod 644 x.sh");
    }

    fn apply_f06_worktree(root: &Path) {
        fs::write(root.join("a.txt"), "1\n3\n").expect("modify a.txt");
        fs::remove_file(root.join("d/b.txt")).expect("delete d/b.txt");
        fs::write(root.join("d/e/c.txt"), "C\n").expect("modify d/e/c.txt");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod 755 x.sh");
    }

    let libra_repo = tempdir().expect("libra repo");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], libra_repo.path()),
        "libra init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], libra_repo.path()),
        "libra name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "test@example.com"],
            libra_repo.path(),
        ),
        "libra email",
    );
    write_f06_committed(libra_repo.path());
    assert_cli_success(
        &run_libra_command(
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"],
            libra_repo.path(),
        ),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit",
    );
    apply_f06_worktree(libra_repo.path());

    let git_repo = tempdir().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    write_f06_committed(git_repo.path());
    assert!(
        run_git(
            git_repo.path(),
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"]
        )
        .status
        .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    apply_f06_worktree(git_repo.path());

    let run_pair = |label: &str, args: &[&str]| -> (String, String) {
        let mut l_args = vec!["diff"];
        l_args.extend_from_slice(args);
        let l_out = run_libra_command(&l_args, libra_repo.path());
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} unexpected stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let mut g_args = vec!["diff"];
        g_args.extend_from_slice(args);
        let g_out = run_git(git_repo.path(), &g_args);
        assert!(
            g_out.status.success(),
            "git {label} failed: {}",
            String::from_utf8_lossy(&g_out.stderr)
        );
        (
            String::from_utf8_lossy(&l_out.stdout).into_owned(),
            String::from_utf8_lossy(&g_out.stdout).into_owned(),
        )
    };

    fn normalize_patch_with_stat(output: &str) -> (Vec<String>, String) {
        let (stat_part, patch_part) = output
            .split_once("\n\ndiff --git ")
            .expect("expected stat section separated by blank line before patch");
        let stat_lines = stat_part
            .lines()
            .map(|line| {
                if let Some((lhs, rhs)) = line.split_once('|') {
                    format!("{} |{rhs}", lhs.trim_end())
                } else {
                    line.to_string()
                }
            })
            .collect();
        (stat_lines, format!("diff --git {patch_part}"))
    }

    // AC1: `libra diff --patch-with-raw`
    let (l_ac1, g_ac1) = run_pair("AC1 --patch-with-raw", &["--patch-with-raw"]);
    assert_eq!(l_ac1, g_ac1, "AC1 --patch-with-raw mismatch vs git");

    // AC2: `libra diff --patch-with-stat`
    let (l_ac2, g_ac2) = run_pair("AC2 --patch-with-stat", &["--patch-with-stat"]);
    assert_eq!(
        normalize_patch_with_stat(&l_ac2),
        normalize_patch_with_stat(&g_ac2),
        "AC2 --patch-with-stat mismatch vs git"
    );

    // AC3: `libra diff --cumulative --no-patch` -> empty
    let (l_ac3, g_ac3) = run_pair(
        "AC3 --cumulative --no-patch",
        &["--cumulative", "--no-patch"],
    );
    assert!(g_ac3.is_empty(), "git AC3 expected empty, got:\n{g_ac3}");
    assert!(l_ac3.is_empty(), "AC3 expected empty, got:\n{l_ac3}");

    // AC4: `libra diff --no-patch --cumulative` -> cumulative dirstat (non-empty)
    let (l_ac4, g_ac4) = run_pair(
        "AC4 --no-patch --cumulative",
        &["--no-patch", "--cumulative"],
    );
    assert!(
        !l_ac4.is_empty(),
        "AC4 cumulative dirstat must be non-empty"
    );
    assert_eq!(l_ac4, g_ac4, "AC4 --no-patch --cumulative mismatch vs git");

    // AC5: `libra diff --patch-with-raw --no-patch` -> empty
    let (l_ac5, g_ac5) = run_pair(
        "AC5 --patch-with-raw --no-patch",
        &["--patch-with-raw", "--no-patch"],
    );
    assert!(g_ac5.is_empty(), "git AC5 expected empty, got:\n{g_ac5}");
    assert!(l_ac5.is_empty(), "AC5 expected empty, got:\n{l_ac5}");

    // AC6: `libra diff --no-patch --patch-with-raw` -> raw + patch
    let (l_ac6, g_ac6) = run_pair(
        "AC6 --no-patch --patch-with-raw",
        &["--no-patch", "--patch-with-raw"],
    );
    assert_eq!(
        l_ac6, g_ac6,
        "AC6 --no-patch --patch-with-raw mismatch vs git"
    );

    // AC7: `libra diff --patch-with-stat --no-patch` -> empty
    let (l_ac7, g_ac7) = run_pair(
        "AC7 --patch-with-stat --no-patch",
        &["--patch-with-stat", "--no-patch"],
    );
    assert!(g_ac7.is_empty(), "git AC7 expected empty, got:\n{g_ac7}");
    assert!(l_ac7.is_empty(), "AC7 expected empty, got:\n{l_ac7}");

    // AC8: `libra diff --no-patch --patch-with-stat` -> stat + patch
    let (l_ac8, g_ac8) = run_pair(
        "AC8 --no-patch --patch-with-stat",
        &["--no-patch", "--patch-with-stat"],
    );
    assert_eq!(
        normalize_patch_with_stat(&l_ac8),
        normalize_patch_with_stat(&g_ac8),
        "AC8 --no-patch --patch-with-stat mismatch vs git"
    );
}

// ---------------------------------------------------------------------------
// plan-20261117-diff DIFF-07: -U0 exact hunk headers & `\ No newline at end of file` (#808)
// ---------------------------------------------------------------------------

#[test]
fn u0_hunk_headers_and_no_newline_marker() {
    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let iso = tempdir().expect("isolated config dir");
    let global_db = iso.path().join("global.db");
    let system_db = iso.path().join("system.db");
    let xdg_dir = iso.path().join("xdg");
    let git_global_cfg = iso.path().join("git-global.cfg");
    fs::create_dir_all(&xdg_dir).expect("create xdg");

    let home_str = iso.path().to_str().expect("utf8 home");
    let xdg_str = xdg_dir.to_str().expect("utf8 xdg");
    let global_db_str = global_db.to_str().expect("utf8 global db");
    let system_db_str = system_db.to_str().expect("utf8 system db");
    let git_global_str = git_global_cfg.to_str().expect("utf8 git global");

    let run_libra = |args: &[&str]| {
        run_libra_command_with_env(
            args,
            libra_repo.path(),
            &[
                ("HOME", home_str),
                ("XDG_CONFIG_HOME", xdg_str),
                ("LIBRA_CONFIG_GLOBAL_DB", global_db_str),
                ("LIBRA_CONFIG_SYSTEM_DB", system_db_str),
            ],
        )
    };
    let run_git = |cwd: &std::path::Path, args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output()
            .expect("run git")
    };

    assert_cli_success(&run_libra(&["init", "--vault", "false"]), "libra init");
    assert_cli_success(&run_libra(&["config", "user.name", "Tester"]), "libra name");
    assert_cli_success(
        &run_libra(&["config", "user.email", "tester@example.com"]),
        "libra email",
    );

    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Tester"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "tester@example.com"]
        )
        .status
        .success()
    );

    // Fixture F07 committed state.
    let old_a = "1\n2\n3\n4\n5\n";
    let old_n = "x\ny";
    fs::write(libra_repo.path().join("a.txt"), old_a).expect("write libra a.txt");
    fs::write(libra_repo.path().join("n.txt"), old_n).expect("write libra n.txt");
    assert_cli_success(&run_libra(&["add", "a.txt", "n.txt"]), "libra add");
    assert_cli_success(
        &run_libra(&["commit", "-m", "base", "--no-verify"]),
        "libra commit",
    );

    fs::write(git_repo.path().join("a.txt"), old_a).expect("write git a.txt");
    fs::write(git_repo.path().join("n.txt"), old_n).expect("write git n.txt");
    assert!(
        run_git(git_repo.path(), &["add", "a.txt", "n.txt"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "base"])
            .status
            .success()
    );

    // Fixture F07 working-tree edits.
    let new_a = "1\ntwo\n3\n5\n";
    let new_n = "x\nz";
    fs::write(libra_repo.path().join("a.txt"), new_a).expect("edit libra a.txt");
    fs::write(libra_repo.path().join("n.txt"), new_n).expect("edit libra n.txt");
    fs::write(git_repo.path().join("a.txt"), new_a).expect("edit git a.txt");
    fs::write(git_repo.path().join("n.txt"), new_n).expect("edit git n.txt");

    // AC1: `libra diff -U0 -- a.txt` matches Git verbatim with empty stderr.
    let l_a = run_libra(&["diff", "-U0", "--", "a.txt"]);
    assert_cli_success(&l_a, "AC1 libra diff -U0 -- a.txt");
    assert!(
        l_a.stderr.is_empty(),
        "AC1 unexpected stderr: {}",
        String::from_utf8_lossy(&l_a.stderr)
    );
    let g_a = run_git(git_repo.path(), &["diff", "-U0", "--", "a.txt"]);
    assert!(g_a.status.success());
    let l_a_stdout = String::from_utf8_lossy(&l_a.stdout);
    let g_a_stdout = String::from_utf8_lossy(&g_a.stdout);
    assert_eq!(l_a_stdout, g_a_stdout, "AC1 diff -U0 -- a.txt mismatch");

    // AC2: `libra diff -U0 -- n.txt` preserves `\ No newline at end of file` and matches Git verbatim.
    let l_n = run_libra(&["diff", "-U0", "--", "n.txt"]);
    assert_cli_success(&l_n, "AC2 libra diff -U0 -- n.txt");
    assert!(
        l_n.stderr.is_empty(),
        "AC2 unexpected stderr: {}",
        String::from_utf8_lossy(&l_n.stderr)
    );
    let g_n = run_git(git_repo.path(), &["diff", "-U0", "--", "n.txt"]);
    assert!(g_n.status.success());
    let l_n_stdout = String::from_utf8_lossy(&l_n.stdout);
    let g_n_stdout = String::from_utf8_lossy(&g_n.stdout);
    assert!(
        l_n_stdout.contains("\\ No newline at end of file"),
        "AC2 missing no-newline marker:\n{l_n_stdout}"
    );
    assert_eq!(l_n_stdout, g_n_stdout, "AC2 diff -U0 -- n.txt mismatch");

    // AC3: unrestricted `libra diff -U0` patch is accepted by `git apply --unidiff-zero --check`.
    let l_all = run_libra(&["diff", "-U0"]);
    assert_cli_success(&l_all, "AC3 libra diff -U0");
    assert!(
        l_all.stderr.is_empty(),
        "AC3 unexpected stderr: {}",
        String::from_utf8_lossy(&l_all.stderr)
    );
    let apply_dir = tempdir().expect("apply tempdir");
    fs::write(apply_dir.path().join("a.txt"), old_a).expect("write old a.txt");
    fs::write(apply_dir.path().join("n.txt"), old_n).expect("write old n.txt");
    let patch_path = iso.path().join("u0.patch");
    fs::write(&patch_path, &l_all.stdout).expect("write patch");
    let apply_out = run_git(
        apply_dir.path(),
        &[
            "apply",
            "--unidiff-zero",
            "--check",
            patch_path.to_str().expect("utf8 patch path"),
        ],
    );
    assert!(
        apply_out.status.success(),
        "AC3 git apply --unidiff-zero --check failed:\nstdout: {}\nstderr: {}\npatch:\n{}",
        String::from_utf8_lossy(&apply_out.stdout),
        String::from_utf8_lossy(&apply_out.stderr),
        String::from_utf8_lossy(&l_all.stdout)
    );

    // AC4: `libra diff -U0 --json -- a.txt` hunk header tuples match Git's `@@` headers.
    let parse_span = |span: &str| -> (u64, u64) {
        match span.split_once(',') {
            Some((s, c)) => (s.parse().expect("start"), c.parse().expect("count")),
            None => (span.parse().expect("start"), 1),
        }
    };
    let expected_hunks: Vec<(u64, u64, u64, u64)> = g_a_stdout
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("@@ ")?;
            let (spans, _) = rest.split_once(" @@")?;
            let mut parts = spans.split_whitespace();
            let (os, ol) = parse_span(parts.next()?.strip_prefix('-')?);
            let (ns, nl) = parse_span(parts.next()?.strip_prefix('+')?);
            Some((os, ol, ns, nl))
        })
        .collect();
    assert!(!expected_hunks.is_empty(), "AC4 expected non-empty hunks");

    let l_json = run_libra(&["diff", "-U0", "--json", "--", "a.txt"]);
    assert_cli_success(&l_json, "AC4 libra diff -U0 --json -- a.txt");
    assert!(
        l_json.stderr.is_empty(),
        "AC4 unexpected stderr: {}",
        String::from_utf8_lossy(&l_json.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&l_json.stdout).expect("AC4 valid json");
    type HunkRange = (u64, u64, u64, u64);
    let projected: Vec<(String, Vec<HunkRange>)> = parsed["data"]["files"]
        .as_array()
        .expect("data.files array")
        .iter()
        .map(|file| {
            let path = file["path"].as_str().expect("file.path").to_string();
            let hunks = file["hunks"]
                .as_array()
                .expect("file.hunks array")
                .iter()
                .map(|h| {
                    (
                        h["old_start"].as_u64().expect("old_start"),
                        h["old_lines"].as_u64().expect("old_lines"),
                        h["new_start"].as_u64().expect("new_start"),
                        h["new_lines"].as_u64().expect("new_lines"),
                    )
                })
                .collect();
            (path, hunks)
        })
        .collect();
    assert_eq!(
        projected,
        vec![("a.txt".to_string(), expected_hunks)],
        "AC4 JSON hunk projection mismatch"
    );
}

#[test]
fn u0_matches_git_on_t4024_samples() {
    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let iso = tempdir().expect("isolated config dir");
    let global_db = iso.path().join("global.db");
    let system_db = iso.path().join("system.db");
    let xdg_dir = iso.path().join("xdg");
    let git_global_cfg = iso.path().join("git-global.cfg");
    fs::create_dir_all(&xdg_dir).expect("create xdg");

    let home_str = iso.path().to_str().expect("utf8 home");
    let xdg_str = xdg_dir.to_str().expect("utf8 xdg");
    let global_db_str = global_db.to_str().expect("utf8 global db");
    let system_db_str = system_db.to_str().expect("utf8 system db");
    let git_global_str = git_global_cfg.to_str().expect("utf8 git global");

    let run_libra = |args: &[&str]| {
        run_libra_command_with_env(
            args,
            libra_repo.path(),
            &[
                ("HOME", home_str),
                ("XDG_CONFIG_HOME", xdg_str),
                ("LIBRA_CONFIG_GLOBAL_DB", global_db_str),
                ("LIBRA_CONFIG_SYSTEM_DB", system_db_str),
            ],
        )
    };
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("HOME", home_str)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", git_global_str)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    assert_cli_success(&run_libra(&["init", "--vault", "false"]), "libra init");
    assert_cli_success(&run_libra(&["config", "user.name", "Tester"]), "libra name");
    assert_cli_success(
        &run_libra(&["config", "user.email", "tester@example.com"]),
        "libra email",
    );

    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Tester"]);
    run_git(&["config", "user.email", "tester@example.com"]);

    let samples = [1023usize, 1024, 1025, 2047, 4095];

    // Upstream t4024-diff-optimize-common.sh setup: for each n in sample,
    // create file-a<n>, file-b<n>, file-c<n>, file-d<n> covering common prefix
    // and common suffix with and without trailing newlines.
    for &n in &samples {
        let z = "z".repeat(n);
        let initial_files = [
            (format!("file-a{n}"), format!("{z}\na\n")),
            (format!("file-b{n}"), format!("{z}\na")),
            (format!("file-c{n}"), format!("a\n{z}\n")),
            (format!("file-d{n}"), format!("a\n{z}")),
        ];
        for (name, body) in initial_files {
            fs::write(libra_repo.path().join(&name), &body).expect("write libra initial");
            fs::write(git_repo.path().join(&name), &body).expect("write git initial");
        }
    }
    assert_cli_success(&run_libra(&["add", "."]), "libra add all");
    assert_cli_success(
        &run_libra(&["commit", "-m", "initial", "--no-verify"]),
        "libra commit initial",
    );
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial"]);

    for &n in &samples {
        let z = "z".repeat(n);
        let edited_files = [
            (format!("file-a{n}"), format!("{z}\nb\n")),
            (format!("file-b{n}"), format!("{z}\nb")),
            (format!("file-c{n}"), format!("b\n{z}\n")),
            (format!("file-d{n}"), format!("b\n{z}")),
        ];
        for (name, body) in edited_files {
            fs::write(libra_repo.path().join(&name), &body).expect("write libra edited");
            fs::write(git_repo.path().join(&name), &body).expect("write git edited");
        }
    }

    let mut libra_concat = String::new();
    let mut git_concat = String::new();
    for &n in &samples {
        let pattern = format!("file-?{n}");
        let l_out = run_libra(&["diff", "-U0", &pattern]);
        assert_cli_success(&l_out, &format!("libra diff -U0 {pattern}"));
        assert!(
            l_out.stderr.is_empty(),
            "libra diff -U0 {pattern} unexpected stderr: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        libra_concat.push_str(&String::from_utf8_lossy(&l_out.stdout));

        let g_out = run_git(&["diff", "-U0", &pattern]);
        assert!(
            g_out.stderr.is_empty(),
            "git diff -U0 {pattern} unexpected stderr: {}",
            String::from_utf8_lossy(&g_out.stderr)
        );
        git_concat.push_str(&String::from_utf8_lossy(&g_out.stdout));
    }

    assert!(
        !libra_concat.is_empty(),
        "AC5 concatenated output must not be empty"
    );
    assert_eq!(
        libra_concat, git_concat,
        "AC5 t4024 sample -U0 output mismatch vs Git"
    );
}

fn diff08_base_fc() -> &'static str {
    concat!(
        "int a(void)\n",
        "{\n",
        "\treturn 1;\n",
        "}\n",
        "\n",
        "int b(void)\n",
        "{\n",
        "\tint v1 = 1;\n",
        "\tint v2 = 2;\n",
        "\tint v3 = 3;\n",
        "\tint v4 = 4;\n",
        "\tint v5 = 5;\n",
        "\tint v6 = 6;\n",
        "\tint v7 = 7;\n",
        "\tint v8 = 8;\n",
        "\tint v9 = 9;\n",
        "\tint v10 = 10;\n",
        "\treturn v1;\n",
        "}\n",
        "\n",
        "int c(void)\n",
        "{\n",
        "\treturn 3;\n",
        "}\n",
    )
}

fn diff08_base_plain() -> String {
    (1..=12).map(|i| format!("{i}\n")).collect()
}

fn diff08_init_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("libra repo");
    let git_repo = tempdir().expect("git repo");
    let fc = diff08_base_fc();
    let plain = diff08_base_plain();

    assert_cli_success(
        &run_libra_command(&["init", "."], libra_repo.path()),
        "libra init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], libra_repo.path()),
        "libra user.name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "user.email", "test@example.com"],
            libra_repo.path(),
        ),
        "libra user.email",
    );
    fs::write(libra_repo.path().join("f.c"), fc).expect("write libra f.c");
    fs::write(libra_repo.path().join("plain.txt"), &plain).expect("write libra plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", "f.c", "plain.txt"], libra_repo.path()),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "initial", "--no-verify"],
            libra_repo.path(),
        ),
        "libra commit",
    );

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(git_repo.path())
            .env("HOME", git_repo.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main", "."]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::write(git_repo.path().join("f.c"), fc).expect("write git f.c");
    fs::write(git_repo.path().join("plain.txt"), &plain).expect("write git plain.txt");
    run_git(&["add", "f.c", "plain.txt"]);
    run_git(&["commit", "-q", "-m", "initial"]);

    (libra_repo, git_repo)
}

fn diff08_git(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git diff")
}

fn diff08_hunk_section(stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout);
    let idx = text.find("@@").expect("expected @@ hunk header");
    text[idx..].to_string()
}

/// DIFF-08 (V1 / AC1–AC6): `-W` / `--function-context` expands hunks to whole
/// enclosing functions, merges multiple edits inside one function, works under
/// `--no-index`, expands to the whole file when no function header matches, and
/// appears in `libra diff --help`.
#[test]
fn function_context_expands_hunk_to_whole_function() {
    let (libra_repo, git_repo) = diff08_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let fc = diff08_base_fc();
    let plain = diff08_base_plain();

    // AC1 & AC2 (subcase W1): change line 12 (`int v5 = 5;` -> `int v5 = 50;`).
    let w1 = fc.replace("int v5 = 5;", "int v5 = 50;");
    fs::write(lp.join("f.c"), &w1).expect("write libra W1");
    fs::write(gp.join("f.c"), &w1).expect("write git W1");

    let g_ctrl_w1 = diff08_git(gp, &["diff", "--", "f.c"]);
    let g_long = diff08_git(gp, &["diff", "--function-context", "--", "f.c"]);
    let l_long = run_libra_command(&["diff", "--function-context", "--", "f.c"], lp);
    assert_cli_success(&l_long, "AC1 libra --function-context");
    assert!(l_long.stderr.is_empty(), "AC1 stderr not empty");
    assert_ne!(
        g_long.stdout, g_ctrl_w1.stdout,
        "AC1/AC2 fixture control: -W must differ from default -U3"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_long.stdout),
        String::from_utf8_lossy(&g_long.stdout),
        "AC1 --function-context must match Git verbatim"
    );

    let g_short = diff08_git(gp, &["diff", "-W", "--", "f.c"]);
    let l_short = run_libra_command(&["diff", "-W", "--", "f.c"], lp);
    assert_cli_success(&l_short, "AC2 libra -W");
    assert!(l_short.stderr.is_empty(), "AC2 stderr not empty");
    assert_eq!(
        String::from_utf8_lossy(&l_short.stdout),
        String::from_utf8_lossy(&g_short.stdout),
        "AC2 -W must match Git verbatim"
    );

    // AC3 (subcase W2): two edits inside `int b(void)` merge into one hunk.
    let w2 = fc
        .replace("int v1 = 1;", "int v1 = 100;")
        .replace("int v10 = 10;", "int v10 = 1000;");
    fs::write(lp.join("f.c"), &w2).expect("write libra W2");
    fs::write(gp.join("f.c"), &w2).expect("write git W2");

    let g_ctrl_w2 = diff08_git(gp, &["diff", "--", "f.c"]);
    let g_w2 = diff08_git(gp, &["diff", "-W", "--", "f.c"]);
    let l_w2 = run_libra_command(&["diff", "-W", "--", "f.c"], lp);
    assert_cli_success(&l_w2, "AC3 libra -W W2");
    assert!(l_w2.stderr.is_empty(), "AC3 stderr not empty");
    assert_ne!(
        g_w2.stdout, g_ctrl_w2.stdout,
        "AC3 fixture control: -W must merge the two hunks"
    );
    assert_eq!(
        String::from_utf8_lossy(&g_ctrl_w2.stdout)
            .lines()
            .filter(|l| l.starts_with("@@ "))
            .count(),
        2,
        "AC3 default diff should produce 2 hunks"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_w2.stdout)
            .lines()
            .filter(|l| l.starts_with("@@ "))
            .count(),
        1,
        "AC3 -W must merge into 1 hunk"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_w2.stdout),
        String::from_utf8_lossy(&g_w2.stdout),
        "AC3 merged hunk must match Git verbatim"
    );

    // AC4: `--no-index -W old.c new.c` with untracked files inside the repo.
    fs::write(lp.join("old.c"), fc).expect("write libra old.c");
    fs::write(lp.join("new.c"), &w1).expect("write libra new.c");
    fs::write(gp.join("old.c"), fc).expect("write git old.c");
    fs::write(gp.join("new.c"), &w1).expect("write git new.c");

    let g_ctrl_ni = diff08_git(gp, &["diff", "--no-index", "old.c", "new.c"]);
    let g_ni = diff08_git(gp, &["diff", "--no-index", "-W", "old.c", "new.c"]);
    let l_ni = run_libra_command(&["diff", "--no-index", "-W", "old.c", "new.c"], lp);
    assert_eq!(l_ni.status.code(), Some(1), "AC4 exit 1");
    assert!(l_ni.stderr.is_empty(), "AC4 stderr not empty");
    assert_ne!(
        diff08_hunk_section(&g_ni.stdout),
        diff08_hunk_section(&g_ctrl_ni.stdout),
        "AC4 fixture control: --no-index -W must differ from default"
    );
    assert_eq!(
        diff08_hunk_section(&l_ni.stdout),
        diff08_hunk_section(&g_ni.stdout),
        "AC4 --no-index -W hunk section must match Git"
    );

    // AC5 (subcase T): file with no function headers expands to whole file.
    let plain_edited = plain.replace("\n6\n", "\n66\n");
    fs::write(lp.join("plain.txt"), &plain_edited).expect("write libra plain");
    fs::write(gp.join("plain.txt"), &plain_edited).expect("write git plain");

    let g_ctrl_t = diff08_git(gp, &["diff", "--", "plain.txt"]);
    let g_t = diff08_git(gp, &["diff", "-W", "--", "plain.txt"]);
    let l_t = run_libra_command(&["diff", "-W", "--", "plain.txt"], lp);
    assert_cli_success(&l_t, "AC5 libra -W plain.txt");
    assert!(l_t.stderr.is_empty(), "AC5 stderr not empty");
    assert_ne!(
        g_t.stdout, g_ctrl_t.stdout,
        "AC5 fixture control: -W on plain.txt must differ from default"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_t.stdout),
        String::from_utf8_lossy(&g_t.stdout),
        "AC5 whole-file expansion must match Git verbatim"
    );

    // AC6: `libra diff --help` mentions `--function-context`.
    let help = run_libra_command(&["diff", "--help"], lp);
    assert_cli_success(&help, "AC6 diff --help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("--function-context"),
        "AC6 --help must list --function-context:\n{help_text}"
    );
}

/// DIFF-08 (V2 / AC7–AC8): `-W` / `--function-context` composes with
/// `--ignore-blank-lines` across both `--no-index` (t4015:2428) and repo diffs.
#[test]
fn function_context_with_ignore_blank_lines() {
    let (libra_repo, git_repo) = diff08_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC7: replicate Git's `t4015-diff-whitespace.sh:2428` fixture inside repo.
    let a = "function1 {\n\ta\n\tb\n}\n\nfunction2 {\n\tc\n\td\n}\n";
    let b = "function1 {\n\ta\n\n\tb\n}\n\nfunction2 {\n\tc\n\td\n\te\n}\n";
    fs::write(lp.join("a"), a).expect("write libra a");
    fs::write(lp.join("b"), b).expect("write libra b");
    fs::write(gp.join("a"), a).expect("write git a");
    fs::write(gp.join("b"), b).expect("write git b");

    let g_ac7 = diff08_git(
        gp,
        &[
            "diff",
            "--no-index",
            "--ignore-blank-lines",
            "--function-context",
            "a",
            "b",
        ],
    );
    let l_ac7 = run_libra_command(
        &[
            "diff",
            "--no-index",
            "--ignore-blank-lines",
            "--function-context",
            "a",
            "b",
        ],
        lp,
    );
    assert_eq!(l_ac7.status.code(), Some(1), "AC7 exit 1");
    assert!(l_ac7.stderr.is_empty(), "AC7 stderr not empty");
    assert_eq!(
        diff08_hunk_section(&l_ac7.stdout),
        diff08_hunk_section(&g_ac7.stdout),
        "AC7 --no-index --ignore-blank-lines --function-context hunk mismatch vs Git"
    );

    // AC8 (subcase W3): blank-only change in `int a(void)` is discarded while
    // `int c(void)` function context is emitted.
    let fc_w3 = diff08_base_fc()
        .replacen("int a(void)\n{\n", "int a(void)\n{\n\n", 1)
        .replace("\treturn 3;", "\treturn 30;");
    fs::write(lp.join("f.c"), &fc_w3).expect("write libra W3");
    fs::write(gp.join("f.c"), &fc_w3).expect("write git W3");

    let g_ctrl_w3 = diff08_git(gp, &["diff", "-W", "--", "f.c"]);
    let g_w3 = diff08_git(gp, &["diff", "--ignore-blank-lines", "-W", "--", "f.c"]);
    let l_w3 = run_libra_command(&["diff", "--ignore-blank-lines", "-W", "--", "f.c"], lp);
    assert_cli_success(&l_w3, "AC8 libra --ignore-blank-lines -W");
    assert!(l_w3.stderr.is_empty(), "AC8 stderr not empty");
    assert_ne!(
        g_w3.stdout, g_ctrl_w3.stdout,
        "AC8 fixture control: --ignore-blank-lines -W must discard blank-only function hunk"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_w3.stdout),
        String::from_utf8_lossy(&g_w3.stdout),
        "AC8 --ignore-blank-lines -W must match Git verbatim"
    );
}

fn diff09_init_pair(files: &[(&str, &str)]) -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempfile::tempdir().expect("libra tempdir");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    let git_repo = tempfile::tempdir().expect("git tempdir");

    for (name, content) in files {
        fs::write(libra_repo.path().join(name), content).expect("write libra fixture");
        fs::write(git_repo.path().join(name), content).expect("write git fixture");
    }

    assert_cli_success(
        &run_libra_command(&["add", "."], libra_repo.path()),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "initial", "--no-verify"],
            libra_repo.path(),
        ),
        "libra commit",
    );

    let run_git = |args: &[&str]| {
        let out = diff08_git(git_repo.path(), args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "main", "."]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial"]);

    (libra_repo, git_repo)
}

/// DIFF-09 (V1 / AC1–AC4): `--inter-hunk-context=<n>` merges close hunks when
/// the gap between context-expanded hunks is `<= N` and keeps them separate at
/// `N + 1`, under both default `-U3` and `-U0`.
#[test]
fn inter_hunk_context_merges_close_hunks() {
    let base_a: String = (1..=20).map(|i| format!("{i}\n")).collect();
    let (libra_repo, git_repo) = diff09_init_pair(&[("a.txt", &base_a)]);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let count_hunks = |stdout: &[u8]| -> usize {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|l| l.starts_with("@@ "))
            .count()
    };

    let make_a = |line1: usize, line2: usize| -> String {
        (1..=20)
            .map(|i| {
                if i == line1 || i == line2 {
                    format!("X{i}\n")
                } else {
                    format!("{i}\n")
                }
            })
            .collect()
    };

    // AC1 (subcase A): `-U3` with edits at lines 3 & 11 (expanded gap = 1 <= 2) merges to 1 hunk.
    {
        let content = make_a(3, 11);
        fs::write(lp.join("a.txt"), &content).expect("write libra A");
        fs::write(gp.join("a.txt"), &content).expect("write git A");

        let g_ctrl = diff08_git(gp, &["diff"]);
        let g_out = diff08_git(gp, &["diff", "--inter-hunk-context=2"]);
        let l_out = run_libra_command(&["diff", "--inter-hunk-context=2"], lp);
        assert_cli_success(&l_out, "AC1 libra --inter-hunk-context=2");
        assert!(l_out.stderr.is_empty(), "AC1 stderr must be empty");
        assert_ne!(
            g_out.stdout, g_ctrl.stdout,
            "AC1 fixture control: --inter-hunk-context=2 must differ from default"
        );
        assert_eq!(count_hunks(&l_out.stdout), 1, "AC1 must merge into 1 hunk");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC1 must match Git verbatim"
        );
    }

    // AC2 (subcase B): `-U0` with edits at lines 3 & 6 (gap = 2 <= 2) merges to 1 hunk.
    {
        let content = make_a(3, 6);
        fs::write(lp.join("a.txt"), &content).expect("write libra B");
        fs::write(gp.join("a.txt"), &content).expect("write git B");

        let g_ctrl = diff08_git(gp, &["diff", "-U0"]);
        let g_out = diff08_git(gp, &["diff", "-U0", "--inter-hunk-context=2"]);
        let l_out = run_libra_command(&["diff", "-U0", "--inter-hunk-context=2"], lp);
        assert_cli_success(&l_out, "AC2 libra -U0 --inter-hunk-context=2");
        assert!(l_out.stderr.is_empty(), "AC2 stderr must be empty");
        assert_ne!(
            g_out.stdout, g_ctrl.stdout,
            "AC2 fixture control: -U0 --inter-hunk-context=2 must differ from -U0"
        );
        assert_eq!(count_hunks(&l_out.stdout), 1, "AC2 must merge into 1 hunk");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC2 must match Git verbatim"
        );
    }

    // AC3 (subcase C): `-U3` with edits at lines 3 & 13 (expanded gap = 3 = N+1) stays 2 hunks.
    {
        let content = make_a(3, 13);
        fs::write(lp.join("a.txt"), &content).expect("write libra C");
        fs::write(gp.join("a.txt"), &content).expect("write git C");

        let g_out = diff08_git(gp, &["diff", "--inter-hunk-context=2"]);
        let l_out = run_libra_command(&["diff", "--inter-hunk-context=2"], lp);
        assert_cli_success(&l_out, "AC3 libra --inter-hunk-context=2");
        assert!(l_out.stderr.is_empty(), "AC3 stderr must be empty");
        assert_eq!(count_hunks(&l_out.stdout), 2, "AC3 must stay 2 hunks");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC3 must match Git verbatim"
        );
    }

    // AC4 (subcase D): `-U0` with edits at lines 3 & 7 (gap = 3 = N+1) stays 2 hunks.
    {
        let content = make_a(3, 7);
        fs::write(lp.join("a.txt"), &content).expect("write libra D");
        fs::write(gp.join("a.txt"), &content).expect("write git D");

        let g_out = diff08_git(gp, &["diff", "-U0", "--inter-hunk-context=2"]);
        let l_out = run_libra_command(&["diff", "-U0", "--inter-hunk-context=2"], lp);
        assert_cli_success(&l_out, "AC4 libra -U0 --inter-hunk-context=2");
        assert!(l_out.stderr.is_empty(), "AC4 stderr must be empty");
        assert_eq!(count_hunks(&l_out.stdout), 2, "AC4 must stay 2 hunks");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC4 must match Git verbatim"
        );
    }
}

/// DIFF-09 (V2 / AC5–AC6): `--inter-hunk-context` composes with
/// `--ignore-blank-lines` (t4015:311 and subcase E) verbatim with Git.
#[test]
fn inter_hunk_context_with_ignore_blank_lines() {
    // AC5: replicate Git's `t4015-diff-whitespace.sh:311` (`--inter-hunk-context=100
    // --ignore-blank-lines` with leading/trailing blank-only edits and real edits).
    {
        let old_x = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n";
        let new_x =
            "1\n\n2\n3\n4\n5\nX6\n7\n8\n9\n10\n\n11\n12\n13\nX14\n15\n16\n17\n18\n19\n\n20\n";
        let (libra_repo, git_repo) = diff09_init_pair(&[("x", old_x)]);
        let lp = libra_repo.path();
        let gp = git_repo.path();
        fs::write(lp.join("x"), new_x).expect("write libra x");
        fs::write(gp.join("x"), new_x).expect("write git x");

        let g_out = diff08_git(
            gp,
            &["diff", "--inter-hunk-context=100", "--ignore-blank-lines"],
        );
        let l_out = run_libra_command(
            &["diff", "--inter-hunk-context=100", "--ignore-blank-lines"],
            lp,
        );
        assert_cli_success(
            &l_out,
            "AC5 libra --inter-hunk-context=100 --ignore-blank-lines",
        );
        assert!(l_out.stderr.is_empty(), "AC5 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC5 must match Git verbatim"
        );
    }

    // AC6 (subcase E): `b.txt` = 1..30, lines 3 -> `three`, 13 -> `thirteen`,
    // blank line inserted after line 27.
    {
        let base_b: String = (1..=30).map(|i| format!("{i}\n")).collect();
        let (libra_repo, git_repo) = diff09_init_pair(&[("b.txt", &base_b)]);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let mut lines: Vec<String> = (1..=30).map(|i| format!("{i}\n")).collect();
        lines[2] = "three\n".to_string();
        lines[12] = "thirteen\n".to_string();
        lines.insert(27, "\n".to_string());
        let mod_b: String = lines.concat();
        fs::write(lp.join("b.txt"), &mod_b).expect("write libra b.txt");
        fs::write(gp.join("b.txt"), &mod_b).expect("write git b.txt");

        let g_ctrl_blank = diff08_git(gp, &["diff", "--ignore-blank-lines", "--", "b.txt"]);
        let g_ctrl_inter = diff08_git(gp, &["diff", "--inter-hunk-context=3", "--", "b.txt"]);
        let g_out = diff08_git(
            gp,
            &[
                "diff",
                "--inter-hunk-context=3",
                "--ignore-blank-lines",
                "--",
                "b.txt",
            ],
        );
        let l_out = run_libra_command(
            &[
                "diff",
                "--inter-hunk-context=3",
                "--ignore-blank-lines",
                "--",
                "b.txt",
            ],
            lp,
        );
        assert_cli_success(
            &l_out,
            "AC6 libra --inter-hunk-context=3 --ignore-blank-lines",
        );
        assert!(l_out.stderr.is_empty(), "AC6 stderr must be empty");
        assert_ne!(
            g_out.stdout, g_ctrl_blank.stdout,
            "AC6 fixture control: must differ from --ignore-blank-lines alone"
        );
        assert_ne!(
            g_out.stdout, g_ctrl_inter.stdout,
            "AC6 fixture control: must differ from --inter-hunk-context=3 alone"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC6 must match Git verbatim"
        );
    }
}

/// DIFF-10 (V1 / AC1–AC6): `libra diff --indent-heuristic` shifts ambiguous
/// hunk boundaries via indentation scoring, honors last-wins against
/// `--no-indent-heuristic`, keeps default off, and composes with `--patience`.
#[test]
fn indent_heuristic_flag_and_last_wins() {
    let old_spaces = "1\n2\na\n  b\n  c\n  d\n3\n4\n";
    let new_spaces = "1\n2\na\n  b\n  c\na\n  b\n  c\n  d\n3\n4\n";

    // Subcase P: Myers matches the repeated `{ / int i = 0; / return; / }`
    // lines across functions while Patience anchors on unique `void keep_me`.
    let p1_alt = "\
#include <stdio.h>

void keep_me(void)
{
    int i = 0;
    a();
    return;
}

void drop_me(void)
{
    int i = 0;
    b();
    return;
}
";
    let p2_alt = "\
#include <stdio.h>

void added(void)
{
    int i = 0;
    x();
    return;
}

void keep_me(void)
{
    int i = 0;
    y();
    return;
}
";

    let (libra_repo, git_repo) = diff09_init_pair(&[("spaces.txt", old_spaces)]);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let rev_libra = |rev: &str| -> String {
        let out = run_libra_command(&["rev-parse", rev], lp);
        assert_cli_success(&out, "libra rev-parse");
        String::from_utf8(out.stdout)
            .expect("utf8 rev")
            .trim()
            .to_string()
    };
    let rev_git = |rev: &str| -> String {
        let out = diff08_git(gp, &["rev-parse", rev]);
        String::from_utf8(out.stdout)
            .expect("utf8 git rev")
            .trim()
            .to_string()
    };

    let l_old = rev_libra("HEAD");
    let g_old = rev_git("HEAD");

    fs::write(lp.join("spaces.txt"), new_spaces).expect("write libra spaces.txt");
    fs::write(gp.join("spaces.txt"), new_spaces).expect("write git spaces.txt");
    assert_cli_success(
        &run_libra_command(&["add", "spaces.txt"], lp),
        "libra add new",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new", "--no-verify"], lp),
        "libra commit new",
    );
    diff08_git(gp, &["add", "spaces.txt"]);
    diff08_git(gp, &["commit", "-q", "-m", "new"]);
    let l_new = rev_libra("HEAD");
    let g_new = rev_git("HEAD");

    fs::write(lp.join("alt.c"), p1_alt).expect("write libra p1 alt.c");
    fs::write(gp.join("alt.c"), p1_alt).expect("write git p1 alt.c");
    assert_cli_success(&run_libra_command(&["add", "alt.c"], lp), "libra add p1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "p1", "--no-verify"], lp),
        "libra commit p1",
    );
    diff08_git(gp, &["add", "alt.c"]);
    diff08_git(gp, &["commit", "-q", "-m", "p1"]);
    let l_p1 = rev_libra("HEAD");
    let g_p1 = rev_git("HEAD");

    fs::write(lp.join("alt.c"), p2_alt).expect("write libra p2 alt.c");
    fs::write(gp.join("alt.c"), p2_alt).expect("write git p2 alt.c");
    assert_cli_success(&run_libra_command(&["add", "alt.c"], lp), "libra add p2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "p2", "--no-verify"], lp),
        "libra commit p2",
    );
    diff08_git(gp, &["add", "alt.c"]);
    diff08_git(gp, &["commit", "-q", "-m", "p2"]);
    let l_p2 = rev_libra("HEAD");
    let g_p2 = rev_git("HEAD");

    let g_indent = diff08_git(
        gp,
        &[
            "diff",
            "--indent-heuristic",
            &g_old,
            &g_new,
            "--",
            "spaces.txt",
        ],
    );
    let g_no_indent = diff08_git(
        gp,
        &[
            "diff",
            "--no-indent-heuristic",
            &g_old,
            &g_new,
            "--",
            "spaces.txt",
        ],
    );
    assert_ne!(
        g_indent.stdout, g_no_indent.stdout,
        "fixture control: Git --indent-heuristic must differ from --no-indent-heuristic on spaces.txt"
    );

    // AC1: `libra diff --indent-heuristic old new -- spaces.txt`
    {
        let l_out = run_libra_command(
            &[
                "diff",
                "--indent-heuristic",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC1 --indent-heuristic");
        assert!(l_out.stderr.is_empty(), "AC1 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_indent.stdout),
            "AC1 must match Git --indent-heuristic verbatim"
        );
    }

    // AC2: `--no-indent-heuristic --indent-heuristic` (last-wins -> enabled)
    {
        let l_out = run_libra_command(
            &[
                "diff",
                "--no-indent-heuristic",
                "--indent-heuristic",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC2 last-wins enable");
        assert!(l_out.stderr.is_empty(), "AC2 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_indent.stdout),
            "AC2 last-wins --indent-heuristic must match Git"
        );
    }

    // AC3: `--indent-heuristic --no-indent-heuristic` (last-wins -> disabled)
    {
        let l_out = run_libra_command(
            &[
                "diff",
                "--indent-heuristic",
                "--no-indent-heuristic",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC3 last-wins disable");
        assert!(l_out.stderr.is_empty(), "AC3 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_no_indent.stdout),
            "AC3 last-wins --no-indent-heuristic must match Git"
        );
    }

    // AC4: default (neither flag) matches Git default (`diff.indentHeuristic = true`)
    {
        let l_out = run_libra_command(&["diff", &l_old, &l_new, "--", "spaces.txt"], lp);
        assert_cli_success(&l_out, "AC4 default");
        assert!(l_out.stderr.is_empty(), "AC4 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_indent.stdout),
            "AC4 default diff must match Git default (diff.indentHeuristic = true)"
        );
    }

    // GIC-02 (TC-1270/TC-1271): `-c diff.indentHeuristic=false|true` and CLI override
    {
        let l_false = run_libra_command(
            &[
                "-c",
                "diff.indentHeuristic=false",
                "diff",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(&l_false, "GIC-02 -c diff.indentHeuristic=false");
        assert_eq!(
            String::from_utf8_lossy(&l_false.stdout),
            String::from_utf8_lossy(&g_no_indent.stdout),
            "-c diff.indentHeuristic=false must match --no-indent-heuristic"
        );

        let l_cli_override = run_libra_command(
            &[
                "-c",
                "diff.indentHeuristic=false",
                "diff",
                "--indent-heuristic",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(
            &l_cli_override,
            "GIC-02 --indent-heuristic overrides config false",
        );
        assert_eq!(
            String::from_utf8_lossy(&l_cli_override.stdout),
            String::from_utf8_lossy(&g_indent.stdout),
            "CLI --indent-heuristic must override -c diff.indentHeuristic=false"
        );

        let l_bad = run_libra_command(
            &[
                "-c",
                "diff.indentHeuristic=notabool",
                "diff",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert!(
            !l_bad.status.success(),
            "invalid diff.indentHeuristic must fail closed"
        );
    }

    // AC5: `--indent-heuristic --patience old new -- spaces.txt`
    {
        let g_out = diff08_git(
            gp,
            &[
                "diff",
                "--indent-heuristic",
                "--patience",
                &g_old,
                &g_new,
                "--",
                "spaces.txt",
            ],
        );
        let l_out = run_libra_command(
            &[
                "diff",
                "--indent-heuristic",
                "--patience",
                &l_old,
                &l_new,
                "--",
                "spaces.txt",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC5 --indent-heuristic --patience spaces.txt");
        assert!(l_out.stderr.is_empty(), "AC5 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC5 must match Git verbatim"
        );
    }

    // AC6: `--indent-heuristic --patience p1 p2 -- alt.c` (subcase P where
    // patience differs from default Myers under --indent-heuristic).
    {
        let g_myers = diff08_git(
            gp,
            &["diff", "--indent-heuristic", &g_p1, &g_p2, "--", "alt.c"],
        );
        let g_pat = diff08_git(
            gp,
            &[
                "diff",
                "--indent-heuristic",
                "--patience",
                &g_p1,
                &g_p2,
                "--",
                "alt.c",
            ],
        );
        assert_ne!(
            g_pat.stdout, g_myers.stdout,
            "AC6 fixture control: Git --indent-heuristic --patience must differ from Myers on alt.c"
        );
        let l_out = run_libra_command(
            &[
                "diff",
                "--indent-heuristic",
                "--patience",
                &l_p1,
                &l_p2,
                "--",
                "alt.c",
            ],
            lp,
        );
        assert_cli_success(&l_out, "AC6 --indent-heuristic --patience alt.c");
        assert!(l_out.stderr.is_empty(), "AC6 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_pat.stdout),
            "AC6 must match Git --indent-heuristic --patience verbatim"
        );
    }
}

/// DIFF-11 (V1 / AC1, AC5, AC6; #913): `libra diff HEAD~1 HEAD` attaches
/// Git-compatible hunk-header function context (`@@ -4,3 +4,6 @@ C`), omits
/// context when the change starts at line 1, and honors `.gitattributes`
/// `diff=<driver>` + `diff.<driver>.xfuncname`.
#[test]
fn hunk_header_includes_function_context() {
    let extract_hunk_lines = |output: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(output)
            .lines()
            .filter(|line| line.starts_with("@@ "))
            .map(str::to_string)
            .collect()
    };

    // AC1 (fixture F11): A..F -> A..I produces `@@ -4,3 +4,6 @@ C`.
    {
        let libra_repo = tempdir().expect("libra F11 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write libra C1");
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "libra commit C1",
        );
        fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write libra C2");
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
            "libra commit C2",
        );

        let git_repo = tempdir().expect("git F11 tempdir");
        let gp = git_repo.path();
        diff08_git(gp, &["init", "-q"]);
        diff08_git(gp, &["config", "user.name", "T"]);
        diff08_git(gp, &["config", "user.email", "t@e"]);
        fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write git C1");
        diff08_git(gp, &["add", "file"]);
        diff08_git(gp, &["commit", "-q", "-m", "C1"]);
        fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write git C2");
        diff08_git(gp, &["add", "file"]);
        diff08_git(gp, &["commit", "-q", "-m", "C2"]);

        let g_out = diff08_git(gp, &["diff", "HEAD~1", "HEAD"]);
        let l_out = run_libra_command(&["diff", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_out, "AC1 libra diff HEAD~1 HEAD");
        assert!(l_out.stderr.is_empty(), "AC1 stderr must be empty");
        assert_eq!(
            extract_hunk_lines(&l_out.stdout),
            vec!["@@ -4,3 +4,6 @@ C".to_string()],
            "AC1 hunk header mismatch"
        );
        assert_eq!(
            extract_hunk_lines(&l_out.stdout),
            extract_hunk_lines(&g_out.stdout),
            "AC1 hunk header must match Git"
        );
    }

    // AC5 (subcase E): change on line 1 (`A` -> `Z`) has no preceding header.
    {
        let libra_repo = tempdir().expect("libra subcase E tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write libra C1");
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
            "libra commit C1",
        );
        fs::write(lp.join("file"), "Z\nB\nC\nD\nE\nF\n").expect("write libra E");
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add E");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "E", "--no-verify"], lp),
            "libra commit E",
        );

        let git_repo = tempdir().expect("git subcase E tempdir");
        let gp = git_repo.path();
        diff08_git(gp, &["init", "-q"]);
        diff08_git(gp, &["config", "user.name", "T"]);
        diff08_git(gp, &["config", "user.email", "t@e"]);
        fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write git C1");
        diff08_git(gp, &["add", "file"]);
        diff08_git(gp, &["commit", "-q", "-m", "C1"]);
        fs::write(gp.join("file"), "Z\nB\nC\nD\nE\nF\n").expect("write git E");
        diff08_git(gp, &["add", "file"]);
        diff08_git(gp, &["commit", "-q", "-m", "E"]);

        let g_out = diff08_git(gp, &["diff", "HEAD~1", "HEAD"]);
        let l_out = run_libra_command(&["diff", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_out, "AC5 libra diff HEAD~1 HEAD");
        assert!(l_out.stderr.is_empty(), "AC5 stderr must be empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "AC5 stdout must match Git verbatim"
        );
        let hunks = extract_hunk_lines(&l_out.stdout);
        assert_eq!(hunks.len(), 1);
        assert!(
            hunks[0].ends_with(" @@"),
            "AC5 hunk header must have no trailing context: {}",
            hunks[0]
        );
    }

    // AC6 (subcase P): `.gitattributes` `*.py diff=py` + `diff.py.xfuncname=^def .*$`.
    {
        let py_v1 = "def target():\n    a = 1\nmarker = 0\n    b = 2\n    c = 3\n    d = 4\n    e = 5\n    f = 6\n";
        let py_v2 = "def target():\n    a = 1\nmarker = 0\n    b = 2\n    c = 3\n    d = 4\n    e = 5\n    f = 60\n";

        let libra_repo = tempdir().expect("libra subcase P tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join(".gitattributes"), "*.py diff=py\n").expect("write libra .gitattributes");
        fs::write(lp.join("m.py"), py_v1).expect("write libra m.py v1");
        assert_cli_success(
            &run_libra_command(&["add", ".gitattributes", "m.py"], lp),
            "libra add P1",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "P1", "--no-verify"], lp),
            "libra commit P1",
        );
        fs::write(lp.join("m.py"), py_v2).expect("write libra m.py v2");
        assert_cli_success(&run_libra_command(&["add", "m.py"], lp), "libra add P2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "P2", "--no-verify"], lp),
            "libra commit P2",
        );
        assert_cli_success(
            &run_libra_command(&["config", "set", "diff.py.xfuncname", "^def .*$"], lp),
            "libra config diff.py.xfuncname",
        );

        let git_repo = tempdir().expect("git subcase P tempdir");
        let gp = git_repo.path();
        diff08_git(gp, &["init", "-q"]);
        diff08_git(gp, &["config", "user.name", "T"]);
        diff08_git(gp, &["config", "user.email", "t@e"]);
        fs::write(gp.join(".gitattributes"), "*.py diff=py\n").expect("write git .gitattributes");
        fs::write(gp.join("m.py"), py_v1).expect("write git m.py v1");
        diff08_git(gp, &["add", ".gitattributes", "m.py"]);
        diff08_git(gp, &["commit", "-q", "-m", "P1"]);
        fs::write(gp.join("m.py"), py_v2).expect("write git m.py v2");
        diff08_git(gp, &["add", "m.py"]);
        diff08_git(gp, &["commit", "-q", "-m", "P2"]);

        let g_ctrl = diff08_git(gp, &["diff", "HEAD~1", "HEAD"]);
        let g_xfunc = diff08_git(
            gp,
            &["-c", "diff.py.xfuncname=^def .*$", "diff", "HEAD~1", "HEAD"],
        );
        assert_ne!(
            extract_hunk_lines(&g_xfunc.stdout),
            extract_hunk_lines(&g_ctrl.stdout),
            "AC6 fixture control: xfuncname hunk header must differ from default rule"
        );

        let l_out = run_libra_command(&["diff", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_out, "AC6 libra diff HEAD~1 HEAD");
        assert!(l_out.stderr.is_empty(), "AC6 stderr must be empty");
        let l_hunks = extract_hunk_lines(&l_out.stdout);
        let g_hunks = extract_hunk_lines(&g_xfunc.stdout);
        assert_eq!(
            l_hunks, g_hunks,
            "AC6 xfuncname hunk header mismatch vs Git"
        );
        assert!(
            l_hunks[0].ends_with("def target():"),
            "AC6 expected `def target():`, got {}",
            l_hunks[0]
        );
    }
}

/// Build fixture F12 / F13 in both Libra and Git:
/// - Base B: `both.txt`="b\n", `x.txt`="a\n", `keep.txt`="k\n"
/// - P1 (child of B): `both.txt`="p1\n"
/// - P2 (child of B): `both.txt`="p2\n", `x.txt`="b\n"
/// - Merge M (parents P1, P2): `both.txt`="m\n", `x.txt`="b\n"
fn build_f12_merge_repos() -> (
    tempfile::TempDir,
    String,
    String,
    String,
    tempfile::TempDir,
    String,
    String,
    String,
) {
    let libra_repo = tempdir().expect("libra F12 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    let l_rev = |spec: &str| -> String {
        let out = run_libra_command(&["rev-parse", spec], lp);
        assert_cli_success(&out, &format!("libra rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    fs::write(lp.join("both.txt"), "b\n").expect("write both");
    fs::write(lp.join("x.txt"), "a\n").expect("write x");
    fs::write(lp.join("keep.txt"), "k\n").expect("write keep");
    assert_cli_success(
        &run_libra_command(&["add", "both.txt", "x.txt", "keep.txt"], lp),
        "libra add B",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], lp),
        "libra commit B",
    );
    let lb = l_rev("HEAD");

    assert_cli_success(&run_libra_command(&["switch", "-c", "p1"], lp), "switch p1");
    fs::write(lp.join("both.txt"), "p1\n").expect("write p1");
    assert_cli_success(&run_libra_command(&["add", "both.txt"], lp), "add p1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "P1", "--no-verify"], lp),
        "commit p1",
    );
    let lp1 = l_rev("HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "p2", &lb], lp),
        "switch p2",
    );
    fs::write(lp.join("both.txt"), "p2\n").expect("write p2");
    fs::write(lp.join("x.txt"), "b\n").expect("write x p2");
    assert_cli_success(
        &run_libra_command(&["add", "both.txt", "x.txt"], lp),
        "add p2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "P2", "--no-verify"], lp),
        "commit p2",
    );
    let lp2 = l_rev("HEAD");

    assert_cli_success(&run_libra_command(&["switch", "p1"], lp), "switch back p1");
    let merge_out = run_libra_command(&["merge", "p2"], lp);
    assert!(!merge_out.status.success(), "libra merge p2 must conflict");
    fs::write(lp.join("both.txt"), "m\n").expect("resolve both");
    fs::write(lp.join("x.txt"), "b\n").expect("resolve x");
    assert_cli_success(
        &run_libra_command(&["add", "both.txt", "x.txt"], lp),
        "add merge",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "M", "--no-verify"], lp),
        "commit M",
    );
    let lm = l_rev("HEAD");

    let git_repo = tempdir().expect("git F12 tempdir");
    let gp = git_repo.path();
    let g_rev = |spec: &str| -> String {
        let out = diff08_git(gp, &["rev-parse", spec]);
        assert!(out.status.success(), "git rev-parse {spec}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("both.txt"), "b\n").expect("git write both");
    fs::write(gp.join("x.txt"), "a\n").expect("git write x");
    fs::write(gp.join("keep.txt"), "k\n").expect("git write keep");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "B"])
            .status
            .success()
    );
    let gb = g_rev("HEAD");

    assert!(
        diff08_git(gp, &["checkout", "-q", "-b", "p1"])
            .status
            .success()
    );
    fs::write(gp.join("both.txt"), "p1\n").expect("git p1");
    assert!(diff08_git(gp, &["add", "both.txt"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "P1"])
            .status
            .success()
    );
    let gp1 = g_rev("HEAD");

    assert!(
        diff08_git(gp, &["checkout", "-q", "-b", "p2", &gb])
            .status
            .success()
    );
    fs::write(gp.join("both.txt"), "p2\n").expect("git p2 both");
    fs::write(gp.join("x.txt"), "b\n").expect("git p2 x");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "P2"])
            .status
            .success()
    );
    let gp2 = g_rev("HEAD");

    assert!(diff08_git(gp, &["checkout", "-q", "p1"]).status.success());
    let _ = diff08_git(gp, &["merge", "-q", "--no-commit", "p2"]);
    fs::write(gp.join("both.txt"), "m\n").expect("git resolve both");
    fs::write(gp.join("x.txt"), "b\n").expect("git resolve x");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "M"])
            .status
            .success()
    );
    let gm = g_rev("HEAD");

    (libra_repo, lm, lp1, lp2, git_repo, gm, gp1, gp2)
}

/// DIFF-12 (V1 / AC1, AC2, AC4–AC7; with DIFF-13 V4 migration of AC7):
/// 3+ positional revisions enter combined diff for `--name-only` and `--raw`,
/// preserve `--staged` range rejection (`LBR-CLI-002`), and fail closed with
/// `LBR-UNSUPPORTED-001` for deferred formats (default patch, `--stat`).
#[test]
fn diff_accepts_three_revisions_for_combine_diff() {
    let (libra_repo, lm, lp1, lp2, git_repo, gm, gp1, gp2) = build_f12_merge_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1: `diff --name-only M P1 P2` matches Git (`both.txt\n`).
    let l_ac1 = run_libra_command(&["diff", "--name-only", &lm, &lp1, &lp2], lp);
    assert_cli_success(&l_ac1, "DIFF-12 AC1");
    assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
    let g_ac1 = diff08_git(gp, &["diff", "--name-only", &gm, &gp1, &gp2]);
    assert!(g_ac1.status.success());
    assert_eq!(l_ac1.stdout, g_ac1.stdout, "AC1 stdout must match Git");
    assert_eq!(String::from_utf8_lossy(&l_ac1.stdout), "both.txt\n");

    // AC2: first revision is the result side (`diff --name-only P1 P2 M` lists `both.txt` and `x.txt`).
    let l_ac2 = run_libra_command(&["diff", "--name-only", &lp1, &lp2, &lm], lp);
    assert_cli_success(&l_ac2, "DIFF-12 AC2");
    assert!(l_ac2.stderr.is_empty(), "AC2 stderr must be empty");
    let g_ac2 = diff08_git(gp, &["diff", "--name-only", &gp1, &gp2, &gm]);
    assert!(g_ac2.status.success());
    assert_eq!(l_ac2.stdout, g_ac2.stdout, "AC2 stdout must match Git");
    assert_eq!(String::from_utf8_lossy(&l_ac2.stdout), "both.txt\nx.txt\n");

    // AC4: `--staged` with 2+ revisions still rejected with `LBR-CLI-002`.
    let l_ac4 = run_libra_command(&["diff", "--staged", &lp1, &lp2], lp);
    assert!(!l_ac4.status.success(), "AC4 must reject --staged P1 P2");
    assert!(l_ac4.stdout.is_empty(), "AC4 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac4.stderr).contains("LBR-CLI-002"),
        "AC4 stderr must contain LBR-CLI-002: {}",
        String::from_utf8_lossy(&l_ac4.stderr)
    );

    // AC5: 3+ revisions default patch rejected with `LBR-UNSUPPORTED-001`.
    let l_ac5 = run_libra_command(&["diff", &lm, &lp1, &lp2], lp);
    assert!(!l_ac5.status.success(), "AC5 default patch must fail");
    assert!(l_ac5.stdout.is_empty(), "AC5 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac5.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC5 stderr must contain LBR-UNSUPPORTED-001: {}",
        String::from_utf8_lossy(&l_ac5.stderr)
    );

    // AC6: 3+ revisions `--stat` rejected with `LBR-UNSUPPORTED-001`.
    let l_ac6 = run_libra_command(&["diff", "--stat", &lm, &lp1, &lp2], lp);
    assert!(!l_ac6.status.success(), "AC6 --stat must fail");
    assert!(l_ac6.stdout.is_empty(), "AC6 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac6.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC6 stderr must contain LBR-UNSUPPORTED-001: {}",
        String::from_utf8_lossy(&l_ac6.stderr)
    );

    // DIFF-13 V4 migration of DIFF-12 AC7: `--raw M P1 P2` now succeeds and
    // matches Git combined raw output byte-for-byte.
    let l_ac7 = run_libra_command(&["diff", "--raw", &lm, &lp1, &lp2], lp);
    assert_cli_success(&l_ac7, "DIFF-13 migrated AC7 --raw M P1 P2");
    assert!(l_ac7.stderr.is_empty(), "AC7 stderr must be empty");
    let g_ac7 = diff08_git(gp, &["diff", "--raw", &gm, &gp1, &gp2]);
    assert!(g_ac7.status.success());
    assert_eq!(
        l_ac7.stdout, g_ac7.stdout,
        "migrated AC7 --raw M P1 P2 must match Git"
    );
}

/// DIFF-12 (V2 / AC3; #823): `libra diff --name-only HEAD HEAD^ HEAD^2` outputs
/// paths in tree object order on the upstream `t4056-diff-order.sh:117` fixture.
#[test]
fn diff_combine_name_only_tree_order_t4056() {
    let write_files = |root: &Path, suffix: &str| {
        fs::create_dir_all(root.join("c")).expect("mkdir c");
        fs::write(root.join("a.h"), format!("a{suffix}\n")).expect("write a.h");
        fs::write(root.join("b.c"), format!("b{suffix}\n")).expect("write b.c");
        fs::write(root.join("c/Makefile"), format!("c{suffix}\n")).expect("write c/Makefile");
        fs::write(root.join("d.txt"), format!("d{suffix}\n")).expect("write d.txt");
    };

    let libra_repo = tempdir().expect("libra t4056 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    write_files(lp, "0");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit base",
    );
    let l_base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], lp),
        "switch side",
    );
    write_files(lp, "2");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add side",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], lp),
        "libra commit side",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "main2", &l_base], lp),
        "switch main2",
    );
    write_files(lp, "1");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add main2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main2", "--no-verify"], lp),
        "libra commit main2",
    );
    let _ = run_libra_command(&["merge", "side"], lp);
    write_files(lp, "m");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add merge",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "merge", "--no-verify"], lp),
        "libra commit merge",
    );

    let git_repo = tempdir().expect("git t4056 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    write_files(gp, "0");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );
    let g_base = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    assert!(
        diff08_git(gp, &["checkout", "-q", "-b", "side"])
            .status
            .success()
    );
    write_files(gp, "2");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "side"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["checkout", "-q", "-b", "main2", &g_base])
            .status
            .success()
    );
    write_files(gp, "1");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "main2"])
            .status
            .success()
    );
    let _ = diff08_git(gp, &["merge", "-q", "--no-commit", "side"]);
    write_files(gp, "m");
    assert!(diff08_git(gp, &["add", "."]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "merge"])
            .status
            .success()
    );

    let l_out = run_libra_command(&["diff", "--name-only", "HEAD", "HEAD^", "HEAD^2"], lp);
    assert_cli_success(&l_out, "DIFF-12 AC3 HEAD HEAD^ HEAD^2");
    assert!(l_out.stderr.is_empty(), "AC3 stderr must be empty");
    let g_out = diff08_git(gp, &["diff", "--name-only", "HEAD", "HEAD^", "HEAD^2"]);
    assert!(g_out.status.success());
    assert_eq!(l_out.stdout, g_out.stdout, "AC3 must match Git tree order");
    assert_eq!(
        String::from_utf8_lossy(&l_out.stdout),
        "a.h\nb.c\nc/Makefile\nd.txt\n"
    );
}

/// DIFF-13 (V1 / AC1, AC2, AC4–AC7; #809): multi-revision `--cc --raw` and
/// `--raw` emit Git-identical combined raw records while deferred `--cc` forms
/// continue failing closed with `LBR-UNSUPPORTED-001`.
#[test]
fn combined_raw_for_multiple_revisions() {
    let (libra_repo, lm, lp1, lp2, git_repo, gm, gp1, gp2) = build_f12_merge_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1: `libra diff --cc --raw M P1 P2` matches Git (`::` prefix).
    let l_ac1 = run_libra_command(&["diff", "--cc", "--raw", &lm, &lp1, &lp2], lp);
    assert_cli_success(&l_ac1, "DIFF-13 AC1 --cc --raw");
    assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
    let g_ac1 = diff08_git(gp, &["diff", "--cc", "--raw", &gm, &gp1, &gp2]);
    assert!(g_ac1.status.success());
    assert_eq!(l_ac1.stdout, g_ac1.stdout, "AC1 stdout must match Git");
    assert!(
        String::from_utf8_lossy(&l_ac1.stdout).starts_with("::"),
        "AC1 must start with ::"
    );

    // AC2: `libra diff --raw M P1 P2` (without `--cc`) matches Git.
    let l_ac2 = run_libra_command(&["diff", "--raw", &lm, &lp1, &lp2], lp);
    assert_cli_success(&l_ac2, "DIFF-13 AC2 --raw");
    assert!(l_ac2.stderr.is_empty(), "AC2 stderr must be empty");
    let g_ac2 = diff08_git(gp, &["diff", "--raw", &gm, &gp1, &gp2]);
    assert!(g_ac2.status.success());
    assert_eq!(l_ac2.stdout, g_ac2.stdout, "AC2 stdout must match Git");

    // AC4: `libra diff --cc M P1 P2` (without `--raw`, dense combined patch) -> LBR-UNSUPPORTED-001.
    let l_ac4 = run_libra_command(&["diff", "--cc", &lm, &lp1, &lp2], lp);
    assert!(!l_ac4.status.success(), "AC4 must reject --cc M P1 P2");
    assert!(l_ac4.stdout.is_empty(), "AC4 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac4.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC4 stderr: {}",
        String::from_utf8_lossy(&l_ac4.stderr)
    );

    // AC5: `libra diff --cc --raw HEAD~1 HEAD` (2 revisions) -> LBR-UNSUPPORTED-001.
    let l_ac5 = run_libra_command(&["diff", "--cc", "--raw", "HEAD~1", "HEAD"], lp);
    assert!(!l_ac5.status.success(), "AC5 must reject 2-rev --cc --raw");
    assert!(l_ac5.stdout.is_empty(), "AC5 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac5.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC5 stderr: {}",
        String::from_utf8_lossy(&l_ac5.stderr)
    );

    // AC6: `libra diff --cc HEAD` (1 revision vs worktree) -> LBR-UNSUPPORTED-001.
    let l_ac6 = run_libra_command(&["diff", "--cc", "HEAD"], lp);
    assert!(!l_ac6.status.success(), "AC6 must reject 1-rev --cc");
    assert!(l_ac6.stdout.is_empty(), "AC6 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac6.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC6 stderr: {}",
        String::from_utf8_lossy(&l_ac6.stderr)
    );

    // AC7: unmerged index with `libra diff --cc` -> LBR-UNSUPPORTED-001.
    let conflict_repo = tempdir().expect("DIFF-13 AC7 tempdir");
    let cp = conflict_repo.path();
    init_repo_via_cli(cp);
    configure_identity_via_cli(cp);
    fs::write(cp.join("u.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "u.txt"], cp), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], cp),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["switch", "-c", "r"], cp), "switch r");
    fs::write(cp.join("u.txt"), "right\n").expect("write right");
    assert_cli_success(&run_libra_command(&["add", "u.txt"], cp), "add right");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "right", "--no-verify"], cp),
        "commit right",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], cp), "switch main");
    fs::write(cp.join("u.txt"), "left\n").expect("write left");
    assert_cli_success(&run_libra_command(&["add", "u.txt"], cp), "add left");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "left", "--no-verify"], cp),
        "commit left",
    );
    let m = run_libra_command(&["merge", "r"], cp);
    assert!(!m.status.success(), "AC7 merge must conflict");
    let l_ac7 = run_libra_command(&["diff", "--cc"], cp);
    assert!(!l_ac7.status.success(), "AC7 must reject unmerged --cc");
    assert!(l_ac7.stdout.is_empty(), "AC7 stdout must be empty");
    assert!(
        String::from_utf8_lossy(&l_ac7.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC7 stderr: {}",
        String::from_utf8_lossy(&l_ac7.stderr)
    );
}

/// DIFF-13 (V2 / AC3; #809): 5 revisions (`T1 T2 T3 T4 B`) produce combined raw
/// records prefixed with `::::` matching upstream `t4038-diff-combined.sh:106-121`.
#[test]
fn combined_raw_four_parents_t4038() {
    let libra_repo = tempdir().expect("libra t4038 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    let git_repo = tempdir().expect("git t4038 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );

    let commit_pair = |branch: &str, content: &str| -> (String, String) {
        if branch != "main" {
            assert_cli_success(
                &run_libra_command(&["switch", "--orphan", branch], lp),
                &format!("libra orphan {branch}"),
            );
            assert!(
                diff08_git(gp, &["checkout", "-q", "--orphan", branch])
                    .status
                    .success()
            );
            let _ = diff08_git(gp, &["rm", "-rfq", "."]);
        }
        fs::write(lp.join("file"), content).expect("libra write file");
        assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add file");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", branch, "--no-verify"], lp),
            &format!("libra commit {branch}"),
        );
        let l_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();

        fs::write(gp.join("file"), content).expect("git write file");
        assert!(diff08_git(gp, &["add", "file"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", branch])
                .status
                .success()
        );
        let g_oid = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        (l_oid, g_oid)
    };

    let (lb, gb) = commit_pair("main", "file\n");
    let (lt1, gt1) = commit_pair("t1", "file1\n");
    let (lt2, gt2) = commit_pair("t2", "file2\n");
    let (lt3, gt3) = commit_pair("t3", "file3\n");
    let (lt4, gt4) = commit_pair("t4", "file4\n");

    let l_out = run_libra_command(&["diff", "--cc", "--raw", &lt1, &lt2, &lt3, &lt4, &lb], lp);
    assert_cli_success(&l_out, "DIFF-13 AC3 5-rev --cc --raw");
    assert!(l_out.stderr.is_empty(), "AC3 stderr must be empty");

    let g_out = diff08_git(gp, &["diff", "--cc", "--raw", &gt1, &gt2, &gt3, &gt4, &gb]);
    assert!(g_out.status.success());

    assert_eq!(l_out.stdout, g_out.stdout, "AC3 stdout must match Git");
    let stdout = String::from_utf8_lossy(&l_out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 combined raw line: {stdout}");
    assert!(
        lines[0].starts_with("::::") && !lines[0].starts_with(":::::"),
        "expected exactly four leading colons (`^::::[^:]`), got: {}",
        lines[0]
    );
}

type DiffP5ReadonlySnapshot = (Vec<u8>, Vec<u8>, Vec<(String, Vec<u8>)>);

fn diff_p5_readonly_snapshot(repo_root: &Path) -> DiffP5ReadonlySnapshot {
    let refs = run_libra_command(&["show-ref", "--head"], repo_root).stdout;
    let index = run_libra_command(&["ls-files", "--stage"], repo_root).stdout;
    let mut files = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            if name == ".libra" || name == ".libra-test-home" {
                continue;
            }
            if p.is_dir() {
                walk(base, &p, out);
            } else if p.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .into_owned();
                out.push((rel, fs::read(&p).unwrap_or_default()));
            }
        }
    }
    walk(repo_root, repo_root, &mut files);
    files.sort_by(|a, b| a.0.cmp(&b.0));
    (refs, index, files)
}

fn diff_p5_run_clean_env(args: &[&str], cwd: &Path) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let _ = fs::create_dir_all(&home);
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .env_remove("LIBRA_ERROR_JSON");
    cmd.output().expect("run libra diff")
}

/// DIFF-14 (V1 / AC1-AC3, AC5-AC7; #785): bare `-B` / `--break-rewrites` uses
/// Git default thresholds (50%/60%/400B) and emits `dissimilarity index` +
/// rewrite `--stat`; explicit thresholds (`-B50%`, `-B/70%`,
/// `--break-rewrites=50%/70%`) remain `LBR-UNSUPPORTED-001` (DEFER-DIFF-10).
#[test]
fn break_rewrites_b_flag() {
    let old_body: String = (101..=200).map(|i| format!("{i}\n")).collect();
    let new_body: String = (200..=300).map(|i| format!("{i}\n")).collect();

    let libra_repo = tempdir().expect("libra f14 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), &old_body).expect("libra write old a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit",
    );
    fs::write(lp.join("a.txt"), &new_body).expect("libra write new a.txt");

    let git_repo = tempdir().expect("git f14 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), &old_body).expect("git write old a.txt");
    assert!(diff08_git(gp, &["add", "a.txt"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), &new_body).expect("git write new a.txt");

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC1: --break-rewrites -- a.txt
    let l_ac1 = diff_p5_run_clean_env(&["diff", "--break-rewrites", "--", "a.txt"], lp);
    assert_cli_success(&l_ac1, "DIFF-14 AC1");
    assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
    let g_ac1 = diff08_git(gp, &["diff", "--break-rewrites", "--", "a.txt"]);
    assert!(g_ac1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "AC1 stdout must match Git byte-for-byte"
    );

    // AC2: -B -- a.txt (single `diff --git` header + `dissimilarity index`)
    let l_ac2 = diff_p5_run_clean_env(&["diff", "-B", "--", "a.txt"], lp);
    assert_cli_success(&l_ac2, "DIFF-14 AC2");
    assert!(l_ac2.stderr.is_empty(), "AC2 stderr must be empty");
    let g_ac2 = diff08_git(gp, &["diff", "-B", "--", "a.txt"]);
    assert!(g_ac2.status.success());
    let ac2_stdout = String::from_utf8_lossy(&l_ac2.stdout);
    assert_eq!(
        ac2_stdout,
        String::from_utf8_lossy(&g_ac2.stdout),
        "AC2 stdout must match Git byte-for-byte"
    );
    assert_eq!(
        ac2_stdout.matches("diff --git ").count(),
        1,
        "AC2 must emit exactly one diff --git header"
    );
    assert!(
        ac2_stdout.contains("dissimilarity index "),
        "AC2 must include dissimilarity index"
    );

    // AC3: --stat --break-rewrites -- a.txt (distinct from plain --stat)
    let l_ac3 = diff_p5_run_clean_env(&["diff", "--stat", "--break-rewrites", "--", "a.txt"], lp);
    assert_cli_success(&l_ac3, "DIFF-14 AC3");
    assert!(l_ac3.stderr.is_empty(), "AC3 stderr must be empty");
    let g_ac3 = diff08_git(gp, &["diff", "--stat", "--break-rewrites", "--", "a.txt"]);
    let g_plain_stat = diff08_git(gp, &["diff", "--stat", "--", "a.txt"]);
    assert!(g_ac3.status.success());
    assert_ne!(
        g_ac3.stdout, g_plain_stat.stdout,
        "F14 fixture must distinguish --stat --break-rewrites from plain --stat"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_ac3.stdout),
        String::from_utf8_lossy(&g_ac3.stdout),
        "AC3 stdout must match Git byte-for-byte"
    );

    // DFP-04 AC1: explicit thresholds (-B50%, -B/70%, --break-rewrites=50%/70%)
    // are accepted and match Git byte-for-byte; malformed thresholds exit 129.
    for (label, argv) in [
        ("AC5 -B50%", vec!["diff", "-B50%", "--", "a.txt"]),
        ("AC6 -B/70%", vec!["diff", "-B/70%", "--", "a.txt"]),
        (
            "AC7 --break-rewrites=50%/70%",
            vec!["diff", "--break-rewrites=50%/70%", "--", "a.txt"],
        ),
    ] {
        let l_out = diff_p5_run_clean_env(&argv, lp);
        assert_cli_success(&l_out, label);
        assert!(l_out.stderr.is_empty(), "{label} stderr must be empty");
        let g_out = diff08_git(gp, &argv);
        assert!(g_out.status.success(), "git {label}");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "{label} stdout must match Git byte-for-byte"
        );
    }

    let bad_b = diff_p5_run_clean_env(&["diff", "-Babc", "--", "a.txt"], lp);
    assert_eq!(bad_b.status.code(), Some(129));
    assert!(bad_b.stdout.is_empty());

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-14 must be read-only"
    );
}

/// DIFF-14 (V2 / AC4; #785): `-B -M` pairs the old content of a rewritten file
/// with a newly added file carrying that content, matching `git diff --cached -B -M`.
#[test]
fn break_rewrites_rename_pairing() {
    let orig: String = (1..=40).map(|i| format!("rename line {i:02}\n")).collect();
    let fresh: String = (1..=40).map(|i| format!("fresh line {i:02}\n")).collect();

    let libra_repo = tempdir().expect("libra f14r tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("r.txt"), &orig).expect("libra write r.txt");
    assert_cli_success(&run_libra_command(&["add", "r.txt"], lp), "libra add r");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit",
    );
    fs::write(lp.join("n.txt"), &orig).expect("libra write n.txt");
    fs::write(lp.join("r.txt"), &fresh).expect("libra rewrite r.txt");
    assert_cli_success(
        &run_libra_command(&["add", "n.txt", "r.txt"], lp),
        "libra add n r",
    );

    let git_repo = tempdir().expect("git f14r tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("r.txt"), &orig).expect("git write r.txt");
    assert!(diff08_git(gp, &["add", "r.txt"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    fs::write(gp.join("n.txt"), &orig).expect("git write n.txt");
    fs::write(gp.join("r.txt"), &fresh).expect("git rewrite r.txt");
    assert!(diff08_git(gp, &["add", "n.txt", "r.txt"]).status.success());

    let snap_before = diff_p5_readonly_snapshot(lp);
    let l_out = diff_p5_run_clean_env(&["diff", "--cached", "-B", "-M"], lp);
    assert_cli_success(&l_out, "DIFF-14 AC4");
    assert!(l_out.stderr.is_empty(), "AC4 stderr must be empty");
    let g_out = diff08_git(gp, &["diff", "--cached", "-B", "-M"]);
    assert!(g_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_out.stdout),
        String::from_utf8_lossy(&g_out.stdout),
        "AC4 stdout must match Git byte-for-byte"
    );
    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-14 AC4 must be read-only"
    );
}

/// DIFF-15 (V1 / AC1-AC6; #813): bare `-M` / `--find-renames` never swallows a
/// separate following revision or numeric pathspec (`HEAD`, `HEAD~1`, `50`),
/// while glued `-M90%` and `--find-renames=90%` continue parsing thresholds.
#[test]
fn find_renames_does_not_consume_revision() {
    // --- AC1 dedicated repo (t4016-diff-quote.sh:59 without HT/LF) ---
    {
        let libra_repo = tempdir().expect("libra f15 ac1 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("pathname.0"), "P0.0\n").unwrap();
        fs::write(lp.join("pathname.2"), "P0.2\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "pathname.0", "pathname.2"], lp),
            "libra add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c0", "--no-verify"], lp),
            "libra commit",
        );
        assert_cli_success(
            &run_libra_command(&["mv", "pathname.0", "Rpathname.0"], lp),
            "libra mv 0",
        );
        assert_cli_success(
            &run_libra_command(&["mv", "pathname.2", "Rpathname with SP.0"], lp),
            "libra mv 2",
        );

        let git_repo = tempdir().expect("git f15 ac1 tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        fs::write(gp.join("pathname.0"), "P0.0\n").unwrap();
        fs::write(gp.join("pathname.2"), "P0.2\n").unwrap();
        assert!(
            diff08_git(gp, &["add", "pathname.0", "pathname.2"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c0"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["mv", "pathname.0", "Rpathname.0"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["mv", "pathname.2", "Rpathname with SP.0"])
                .status
                .success()
        );

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p5_run_clean_env(&["diff", "--numstat", "-M", "HEAD"], lp);
        assert_cli_success(&l_ac1, "DIFF-15 AC1");
        assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
        let g_ac1 = diff08_git(gp, &["diff", "--numstat", "-M", "HEAD"]);
        assert!(g_ac1.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "AC1 stdout must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_before);
    }

    // --- F15 main repo (AC2-AC6) ---
    let orig: String = (1..=20)
        .map(|i| format!("content line number {i:02}\n"))
        .collect();
    let mut modified: String = (1..=14)
        .map(|i| format!("content line number {i:02}\n"))
        .collect();
    for i in 15..=20 {
        modified.push_str(&format!("changed text {i:02}\n"));
    }

    let libra_repo = tempdir().expect("libra f15 main tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("a.txt"), &orig).unwrap();
    fs::write(lp.join("50"), "x\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "50"], lp),
        "libra add c0",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c0", "--no-verify"], lp),
        "libra commit c0",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "a.txt", "b.txt"], lp),
        "libra mv",
    );
    fs::write(lp.join("b.txt"), &modified).unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    fs::write(lp.join("50"), "y\n").unwrap();

    let git_repo = tempdir().expect("git f15 main tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), &orig).unwrap();
    fs::write(gp.join("50"), "x\n").unwrap();
    assert!(diff08_git(gp, &["add", "a.txt", "50"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c0"])
            .status
            .success()
    );
    assert!(diff08_git(gp, &["mv", "a.txt", "b.txt"]).status.success());
    fs::write(gp.join("b.txt"), &modified).unwrap();
    assert!(diff08_git(gp, &["add", "b.txt"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    fs::write(gp.join("50"), "y\n").unwrap();

    let snap_before = diff_p5_readonly_snapshot(lp);
    for (label, argv) in [
        ("AC2 -M HEAD~1 HEAD", vec!["diff", "-M", "HEAD~1", "HEAD"]),
        ("AC3 -M90% HEAD~1", vec!["diff", "-M90%", "HEAD~1"]),
        ("AC4 -M 50", vec!["diff", "-M", "50"]),
        (
            "AC5 --find-renames=90% HEAD~1",
            vec!["diff", "--find-renames=90%", "HEAD~1"],
        ),
        (
            "AC6 --find-renames HEAD~1 HEAD",
            vec!["diff", "--find-renames", "HEAD~1", "HEAD"],
        ),
    ] {
        let l_out = diff_p5_run_clean_env(&argv, lp);
        assert_cli_success(&l_out, label);
        assert!(l_out.stderr.is_empty(), "{label} stderr must be empty");
        let g_out = diff08_git(gp, &argv);
        assert!(g_out.status.success(), "{label} git failed");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "{label} stdout must match Git byte-for-byte"
        );
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap_before);
}

/// DIFF-16 (V1 / AC1-AC4; #821): `rename_display` allows common prefix and
/// suffix to share a `/` separator (`d/e` -> `d/f/e` prints `d/{ => f}/e`;
/// `d/f/e` -> `d/f/f/e` prints `d/f/{ => f}/e`), matching Git `pprint_rename`.
#[test]
fn rename_pretty_print_factors_common_prefix_and_suffix() {
    let libra_repo = tempdir().expect("libra f16 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    let git_repo = tempdir().expect("git f16 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );

    // Initial commit: a/b/c (empty file)
    fs::create_dir_all(lp.join("a/b")).unwrap();
    fs::write(lp.join("a/b/c"), "").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a/b/c"], lp), "libra add c0");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c0", "--no-verify"], lp),
        "libra commit c0",
    );

    fs::create_dir_all(gp.join("a/b")).unwrap();
    fs::write(gp.join("a/b/c"), "").unwrap();
    assert!(diff08_git(gp, &["add", "a/b/c"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c0"])
            .status
            .success()
    );

    let step_mv = |old: &str, new: &str| {
        if let Some(parent) = lp.join(new).parent() {
            fs::create_dir_all(parent).unwrap();
        }
        assert_cli_success(
            &run_libra_command(&["mv", old, new], lp),
            &format!("libra mv {old} -> {new}"),
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("{old} -> {new}"), "--no-verify"],
                lp,
            ),
            &format!("libra commit {old} -> {new}"),
        );
        if let Some(parent) = gp.join(new).parent() {
            fs::create_dir_all(parent).unwrap();
        }
        assert!(diff08_git(gp, &["mv", old, new]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", &format!("{old} -> {new}")])
                .status
                .success()
        );
    };

    // Step 1: a/b/c -> c/b/a (AC4: no common prefix or suffix)
    step_mv("a/b/c", "c/b/a");
    {
        let snap = diff_p5_readonly_snapshot(lp);
        let l_out =
            diff_p5_run_clean_env(&["diff", "-M", "--stat", "--summary", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_out, "DIFF-16 AC4");
        assert!(l_out.stderr.is_empty());
        let g_out = diff08_git(gp, &["diff", "-M", "--stat", "--summary", "HEAD~1", "HEAD"]);
        assert!(g_out.status.success());
        let stdout = String::from_utf8_lossy(&l_out.stdout);
        assert_eq!(stdout, String::from_utf8_lossy(&g_out.stdout));
        assert!(stdout.contains(" a/b/c => c/b/a"), "AC4 stdout={stdout}");
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // Step 2 & 3: c/b/a -> c/d/e -> d/e
    step_mv("c/b/a", "c/d/e");
    step_mv("c/d/e", "d/e");

    // Step 4: d/e -> d/f/e (AC1 --summary, AC2 --stat)
    step_mv("d/e", "d/f/e");
    {
        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p5_run_clean_env(&["diff", "-M", "--summary", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_ac1, "DIFF-16 AC1");
        assert!(l_ac1.stderr.is_empty());
        let g_ac1 = diff08_git(gp, &["diff", "-M", "--summary", "HEAD~1", "HEAD"]);
        assert!(g_ac1.status.success());
        let ac1_stdout = String::from_utf8_lossy(&l_ac1.stdout);
        assert_eq!(ac1_stdout, String::from_utf8_lossy(&g_ac1.stdout));
        assert!(
            ac1_stdout.contains("d/{ => f}/e"),
            "AC1 stdout={ac1_stdout}"
        );

        let l_ac2 = diff_p5_run_clean_env(&["diff", "-M", "--stat", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_ac2, "DIFF-16 AC2");
        assert!(l_ac2.stderr.is_empty());
        let g_ac2 = diff08_git(gp, &["diff", "-M", "--stat", "HEAD~1", "HEAD"]);
        assert!(g_ac2.status.success());
        let ac2_stdout = String::from_utf8_lossy(&l_ac2.stdout);
        assert_eq!(ac2_stdout, String::from_utf8_lossy(&g_ac2.stdout));
        assert!(
            ac2_stdout.contains(" d/{ => f}/e"),
            "AC2 stdout={ac2_stdout}"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // Step 5: d/f/e -> d/f/f/e (AC3: prefix/suffix overlap)
    step_mv("d/f/e", "d/f/f/e");
    {
        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac3 =
            diff_p5_run_clean_env(&["diff", "-M", "--stat", "--summary", "HEAD~1", "HEAD"], lp);
        assert_cli_success(&l_ac3, "DIFF-16 AC3");
        assert!(l_ac3.stderr.is_empty());
        let g_ac3 = diff08_git(gp, &["diff", "-M", "--stat", "--summary", "HEAD~1", "HEAD"]);
        assert!(g_ac3.status.success());
        let ac3_stdout = String::from_utf8_lossy(&l_ac3.stdout);
        assert_eq!(ac3_stdout, String::from_utf8_lossy(&g_ac3.stdout));
        assert!(
            ac3_stdout.contains(" d/f/{ => f}/e"),
            "AC3 stdout={ac3_stdout}"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-18 (V1 / AC1, AC4; #845): `libra diff -w -M --cached` (and
/// `--full-index -w -M --cached`) emits `similarity index`, `rename from/to`,
/// and `index <old>..<new> <mode>` with no hunk body on whitespace-only
/// renames, matching Git `t4015-diff-whitespace.sh:967`.
#[test]
fn ignore_all_space_rename_keeps_index_line() {
    let old_body = "111111\n222222\n333333\n444444\n555555\n666666\n777777\n888888\n999999\n";
    let new_body = "111111\n222222\n333333\n444444\n 555555\n666666\n777777\n888888\n999999\n";

    let libra_repo = tempdir().expect("libra f18 main tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("x"), old_body).expect("libra write x");
    assert_cli_success(&run_libra_command(&["add", "x"], lp), "libra add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    assert_cli_success(&run_libra_command(&["rm", "x"], lp), "libra rm x");
    fs::write(lp.join("z"), new_body).expect("libra write z");
    assert_cli_success(&run_libra_command(&["add", "z"], lp), "libra add z");

    let git_repo = tempdir().expect("git f18 main tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("x"), old_body).expect("git write x");
    assert!(diff08_git(gp, &["add", "x"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    assert!(diff08_git(gp, &["rm", "-q", "x"]).status.success());
    fs::write(gp.join("z"), new_body).expect("git write z");
    assert!(diff08_git(gp, &["add", "z"]).status.success());

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC1: `libra diff -w -M --cached`
    let l_ac1 = diff_p5_run_clean_env(&["diff", "-w", "-M", "--cached"], lp);
    assert_cli_success(&l_ac1, "DIFF-18 AC1");
    assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
    let g_ac1 = diff08_git(gp, &["diff", "-w", "-M", "--cached"]);
    assert!(g_ac1.status.success());
    let ac1_stdout = String::from_utf8_lossy(&l_ac1.stdout);
    assert_eq!(
        ac1_stdout,
        String::from_utf8_lossy(&g_ac1.stdout),
        "AC1 stdout must match Git byte-for-byte"
    );
    assert!(
        ac1_stdout.contains("similarity index ")
            && ac1_stdout.contains("rename from x\nrename to z\nindex ")
            && !ac1_stdout.contains("@@"),
        "AC1 must keep rename + index header with no hunk body: {ac1_stdout}"
    );

    // AC4: `libra diff --full-index -w -M --cached`
    let l_ac4 = diff_p5_run_clean_env(&["diff", "--full-index", "-w", "-M", "--cached"], lp);
    assert_cli_success(&l_ac4, "DIFF-18 AC4");
    assert!(l_ac4.stderr.is_empty(), "AC4 stderr must be empty");
    let g_ac4 = diff08_git(gp, &["diff", "--full-index", "-w", "-M", "--cached"]);
    assert!(g_ac4.status.success());
    let ac4_stdout = String::from_utf8_lossy(&l_ac4.stdout);
    assert_eq!(
        ac4_stdout,
        String::from_utf8_lossy(&g_ac4.stdout),
        "AC4 stdout must match Git byte-for-byte"
    );
    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-18 V1 must be read-only"
    );
}

/// DIFF-18 (V2 / AC2, AC3; #845): `-b -M --cached` and
/// `--ignore-space-at-eol -M --cached` preserve `index <old>..<new> <mode>`
/// headers with no hunk body on whitespace-only renames.
#[test]
fn ignore_space_change_and_eol_rename_keep_index_line() {
    // AC2: Subcase B (`-b -M --cached`, separate repo)
    {
        let old_body = "111111\n222222\n333333\n444444\n555 555\n666666\n777777\n888888\n999999\n";
        let new_body =
            "111111\n222222\n333333\n444444\n555   555\n666666\n777777\n888888\n999999\n";

        let libra_repo = tempdir().expect("libra f18 subcase B tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("bx"), old_body).expect("libra write bx");
        assert_cli_success(&run_libra_command(&["add", "bx"], lp), "libra add bx");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit bx",
        );
        assert_cli_success(&run_libra_command(&["rm", "bx"], lp), "libra rm bx");
        fs::write(lp.join("bz"), new_body).expect("libra write bz");
        assert_cli_success(&run_libra_command(&["add", "bz"], lp), "libra add bz");

        let git_repo = tempdir().expect("git f18 subcase B tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        fs::write(gp.join("bx"), old_body).expect("git write bx");
        assert!(diff08_git(gp, &["add", "bx"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        assert!(diff08_git(gp, &["rm", "-q", "bx"]).status.success());
        fs::write(gp.join("bz"), new_body).expect("git write bz");
        assert!(diff08_git(gp, &["add", "bz"]).status.success());

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac2 = diff_p5_run_clean_env(&["diff", "-b", "-M", "--cached"], lp);
        assert_cli_success(&l_ac2, "DIFF-18 AC2");
        assert!(l_ac2.stderr.is_empty(), "AC2 stderr must be empty");
        let g_ac2 = diff08_git(gp, &["diff", "-b", "-M", "--cached"]);
        assert!(g_ac2.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "AC2 stdout must match Git byte-for-byte"
        );
        assert_eq!(
            diff_p5_readonly_snapshot(lp),
            snap_before,
            "DIFF-18 AC2 must be read-only"
        );
    }

    // AC3: Subcase E (`--ignore-space-at-eol -M --cached`, separate repo)
    {
        let old_body = "111111\n222222\n333333\n444444\n555555\n666666\n777777\n888888\n999999\n";
        let new_body = "111111\n222222\n333333\n444444\n555555  \n666666\n777777\n888888\n999999\n";

        let libra_repo = tempdir().expect("libra f18 subcase E tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("ex"), old_body).expect("libra write ex");
        assert_cli_success(&run_libra_command(&["add", "ex"], lp), "libra add ex");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit ex",
        );
        assert_cli_success(&run_libra_command(&["rm", "ex"], lp), "libra rm ex");
        fs::write(lp.join("ez"), new_body).expect("libra write ez");
        assert_cli_success(&run_libra_command(&["add", "ez"], lp), "libra add ez");

        let git_repo = tempdir().expect("git f18 subcase E tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        fs::write(gp.join("ex"), old_body).expect("git write ex");
        assert!(diff08_git(gp, &["add", "ex"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        assert!(diff08_git(gp, &["rm", "-q", "ex"]).status.success());
        fs::write(gp.join("ez"), new_body).expect("git write ez");
        assert!(diff08_git(gp, &["add", "ez"]).status.success());

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac3 = diff_p5_run_clean_env(&["diff", "--ignore-space-at-eol", "-M", "--cached"], lp);
        assert_cli_success(&l_ac3, "DIFF-18 AC3");
        assert!(l_ac3.stderr.is_empty(), "AC3 stderr must be empty");
        let g_ac3 = diff08_git(gp, &["diff", "--ignore-space-at-eol", "-M", "--cached"]);
        assert!(g_ac3.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "AC3 stdout must match Git byte-for-byte"
        );
        assert_eq!(
            diff_p5_readonly_snapshot(lp),
            snap_before,
            "DIFF-18 AC3 must be read-only"
        );
    }
}

/// DIFF-19 (V1 / AC1-AC4; #822): `-O <orderfile>` (attached `-O<file>` and
/// separated `-O <file>`) orders diff output by orderfile patterns (unmatched
/// last), matching Git `t4056-diff-order.sh:82`, and rejects missing/special
/// orderfiles with `LBR-IO-001`.
#[test]
fn orderfile_option_t4056() {
    let write_tree = |root: &Path, body: &str| {
        fs::create_dir_all(root.join("c")).expect("mkdir c");
        fs::write(root.join("a.h"), body).expect("write a.h");
        fs::write(root.join("b.c"), body).expect("write b.c");
        fs::write(root.join("c/Makefile"), body).expect("write c/Makefile");
        fs::write(root.join("d.txt"), body).expect("write d.txt");
    };

    let libra_repo = tempdir().expect("libra f19 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    write_tree(lp, "1\n");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    write_tree(lp, "2\n");
    assert_cli_success(
        &run_libra_command(&["add", "a.h", "b.c", "c/Makefile", "d.txt"], lp),
        "libra add c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    fs::write(lp.join("order_file_1"), "*Makefile\n*.txt\n*.h\n").expect("write order_file_1");
    fs::write(lp.join("order_file_2"), "*Makefile\n*.h\n*.c\n").expect("write order_file_2");
    fs::write(
        lp.join("order_file_comments"),
        "# comment line\n\n*Makefile\n# second comment\n*.txt\n",
    )
    .expect("write order_file_comments");

    let git_repo = tempdir().expect("git f19 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    write_tree(gp, "1\n");
    assert!(
        diff08_git(gp, &["add", "a.h", "b.c", "c/Makefile", "d.txt"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    write_tree(gp, "2\n");
    assert!(
        diff08_git(gp, &["add", "a.h", "b.c", "c/Makefile", "d.txt"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    fs::write(gp.join("order_file_1"), "*Makefile\n*.txt\n*.h\n").expect("git write order_file_1");
    fs::write(gp.join("order_file_2"), "*Makefile\n*.h\n*.c\n").expect("git write order_file_2");
    fs::write(
        gp.join("order_file_comments"),
        "# comment line\n\n*Makefile\n# second comment\n*.txt\n",
    )
    .expect("git write order_file_comments");

    let g_default = diff08_git(gp, &["diff", "--name-only", "HEAD^..HEAD"]);
    assert!(g_default.status.success());
    let g_default_stdout = String::from_utf8_lossy(&g_default.stdout);

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC1: attached `-Oorder_file_1`
    let l_ac1 = diff_p5_run_clean_env(
        &["diff", "-Oorder_file_1", "--name-only", "HEAD^..HEAD"],
        lp,
    );
    assert_cli_success(&l_ac1, "DIFF-19 AC1");
    assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
    let g_ac1 = diff08_git(
        gp,
        &["diff", "-Oorder_file_1", "--name-only", "HEAD^..HEAD"],
    );
    assert!(g_ac1.status.success());
    let g_ac1_stdout = String::from_utf8_lossy(&g_ac1.stdout);
    assert_ne!(
        g_ac1_stdout, g_default_stdout,
        "AC1 fixture validity control: order_file_1 must differ from default order"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        g_ac1_stdout,
        "AC1 stdout must match Git byte-for-byte"
    );

    // AC2: attached `-Oorder_file_2`
    let l_ac2 = diff_p5_run_clean_env(
        &["diff", "-Oorder_file_2", "--name-only", "HEAD^..HEAD"],
        lp,
    );
    assert_cli_success(&l_ac2, "DIFF-19 AC2");
    assert!(l_ac2.stderr.is_empty(), "AC2 stderr must be empty");
    let g_ac2 = diff08_git(
        gp,
        &["diff", "-Oorder_file_2", "--name-only", "HEAD^..HEAD"],
    );
    assert!(g_ac2.status.success());
    let g_ac2_stdout = String::from_utf8_lossy(&g_ac2.stdout);
    assert_ne!(
        g_ac2_stdout, g_default_stdout,
        "AC2 fixture validity control: order_file_2 must differ from default order"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_ac2.stdout),
        g_ac2_stdout,
        "AC2 stdout must match Git byte-for-byte"
    );

    // AC3: missing orderfile rejected with `LBR-IO-001` (separated `-O bogus_file`)
    let l_ac3 = diff_p5_run_clean_env(
        &["diff", "-O", "bogus_file", "--name-only", "HEAD^..HEAD"],
        lp,
    );
    assert!(
        !l_ac3.status.success(),
        "AC3 must fail on missing orderfile"
    );
    assert!(l_ac3.stdout.is_empty(), "AC3 stdout must be empty");
    let ac3_stderr = String::from_utf8_lossy(&l_ac3.stderr);
    assert!(
        ac3_stderr.contains("LBR-IO-001"),
        "AC3 stderr must include LBR-IO-001, got: {ac3_stderr}"
    );

    // AC4: separated `-O order_file_1` matches Git byte-for-byte
    let l_ac4 = diff_p5_run_clean_env(
        &["diff", "-O", "order_file_1", "--name-only", "HEAD^..HEAD"],
        lp,
    );
    assert_cli_success(&l_ac4, "DIFF-19 AC4");
    assert!(l_ac4.stderr.is_empty(), "AC4 stderr must be empty");
    let g_ac4 = diff08_git(
        gp,
        &["diff", "-O", "order_file_1", "--name-only", "HEAD^..HEAD"],
    );
    assert!(g_ac4.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ac4.stdout),
        String::from_utf8_lossy(&g_ac4.stdout),
        "AC4 stdout must match Git byte-for-byte"
    );

    // Comments and blank lines match Git `orderfile.c`
    let l_comments = diff_p5_run_clean_env(
        &[
            "diff",
            "-Oorder_file_comments",
            "--name-only",
            "HEAD^..HEAD",
        ],
        lp,
    );
    assert_cli_success(&l_comments, "DIFF-19 comments");
    assert!(l_comments.stderr.is_empty());
    let g_comments = diff08_git(
        gp,
        &[
            "diff",
            "-Oorder_file_comments",
            "--name-only",
            "HEAD^..HEAD",
        ],
    );
    assert!(g_comments.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_comments.stdout),
        String::from_utf8_lossy(&g_comments.stdout),
        "comments/blanks orderfile must match Git byte-for-byte"
    );

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-19 must be read-only"
    );
}

/// DIFF-20 (V1 / AC1-AC3; #824): `--rotate-to=<file>` rotates diff output to
/// start at `<file>` (moving preceding files to the end) across `--name-only`,
/// `--stat`, and patches, and rejects missing targets with `LBR-CLI-002`.
#[test]
fn rotate_to_rotates_file_order() {
    // AC1: upstream `t4056-diff-order.sh:145` fixture (`sample1.t`..`sample4.t`)
    {
        let libra_repo = tempdir().expect("libra f20 ac1 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        for i in 1..=4 {
            fs::write(lp.join(format!("sample{i}.t")), format!("v1 {i}\n")).expect("write sample");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit c1",
        );
        for i in 1..=4 {
            fs::write(lp.join(format!("sample{i}.t")), format!("v2 {i}\n")).expect("write sample2");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
            "libra commit c2",
        );

        let git_repo = tempdir().expect("git f20 ac1 tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        for i in 1..=4 {
            fs::write(gp.join(format!("sample{i}.t")), format!("v1 {i}\n")).expect("git sample");
        }
        assert!(diff08_git(gp, &["add", "-A"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        for i in 1..=4 {
            fs::write(gp.join(format!("sample{i}.t")), format!("v2 {i}\n")).expect("git sample2");
        }
        assert!(diff08_git(gp, &["add", "-A"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c2"])
                .status
                .success()
        );

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p5_run_clean_env(
            &["diff", "--rotate-to=sample2.t", "--name-only", "HEAD^"],
            lp,
        );
        assert_cli_success(&l_ac1, "DIFF-20 AC1");
        assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
        let g_ac1 = diff08_git(
            gp,
            &["diff", "--rotate-to=sample2.t", "--name-only", "HEAD^"],
        );
        assert!(g_ac1.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "AC1 stdout must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_before);
    }

    // AC2 & AC3: F20 main fixture (`a`, `b`, `c`, `d` C1 -> C2)
    let libra_repo = tempdir().expect("libra f20 main tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    for name in ["a", "b", "c", "d"] {
        fs::write(lp.join(name), format!("{name}1\n")).expect("write c1");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    for name in ["a", "b", "c", "d"] {
        fs::write(lp.join(name), format!("{name}2\n")).expect("write c2");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();

    let git_repo = tempdir().expect("git f20 main tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    for name in ["a", "b", "c", "d"] {
        fs::write(gp.join(name), format!("{name}1\n")).expect("git write c1");
    }
    assert!(diff08_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    let g_c1 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    for name in ["a", "b", "c", "d"] {
        fs::write(gp.join(name), format!("{name}2\n")).expect("git write c2");
    }
    assert!(diff08_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    let g_c2 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC2: missing path rejected with `LBR-CLI-002`
    let l_ac2 = diff_p5_run_clean_env(
        &["diff", "--rotate-to=nope", "--name-only", &l_c1, &l_c2],
        lp,
    );
    assert!(!l_ac2.status.success(), "AC2 must fail on missing path");
    assert!(l_ac2.stdout.is_empty(), "AC2 stdout must be empty");
    let ac2_stderr = String::from_utf8_lossy(&l_ac2.stderr);
    assert!(
        ac2_stderr.contains("LBR-CLI-002"),
        "AC2 stderr must include LBR-CLI-002, got: {ac2_stderr}"
    );

    // AC3: `--rotate-to=c --stat C1 C2`
    let l_ac3 = diff_p5_run_clean_env(&["diff", "--rotate-to=c", "--stat", &l_c1, &l_c2], lp);
    assert_cli_success(&l_ac3, "DIFF-20 AC3");
    assert!(l_ac3.stderr.is_empty(), "AC3 stderr must be empty");
    let g_ac3 = diff08_git(gp, &["diff", "--rotate-to=c", "--stat", &g_c1, &g_c2]);
    assert!(g_ac3.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ac3.stdout),
        String::from_utf8_lossy(&g_ac3.stdout),
        "AC3 stdout must match Git byte-for-byte"
    );

    // Also verify rotated patch output matches Git byte-for-byte.
    let l_patch = diff_p5_run_clean_env(&["diff", "--rotate-to=c", &l_c1, &l_c2], lp);
    assert_cli_success(&l_patch, "DIFF-20 patch");
    assert!(l_patch.stderr.is_empty());
    let g_patch = diff08_git(gp, &["diff", "--rotate-to=c", &g_c1, &g_c2]);
    assert!(g_patch.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_patch.stdout),
        String::from_utf8_lossy(&g_patch.stdout),
        "rotated patch output must match Git byte-for-byte"
    );

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-20 must be read-only"
    );
}

/// DIFF-21 (V1 / AC1-AC3; #825): `--skip-to=<file>` omits files preceding
/// `<file>` across `--name-only`, `--stat`, and patches, rejects missing
/// targets with `LBR-CLI-002`, and uses last-wins precedence with `--rotate-to`.
#[test]
fn skip_to_omits_preceding_files() {
    // AC1: upstream `t4056-diff-order.sh:151` fixture (`sample1.t`..`sample4.t`)
    {
        let libra_repo = tempdir().expect("libra f21 ac1 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        for i in 1..=4 {
            fs::write(lp.join(format!("sample{i}.t")), format!("v1 {i}\n")).expect("write sample");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit c1",
        );
        for i in 1..=4 {
            fs::write(lp.join(format!("sample{i}.t")), format!("v2 {i}\n")).expect("write sample2");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
            "libra commit c2",
        );

        let git_repo = tempdir().expect("git f21 ac1 tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        for i in 1..=4 {
            fs::write(gp.join(format!("sample{i}.t")), format!("v1 {i}\n")).expect("git sample");
        }
        assert!(diff08_git(gp, &["add", "-A"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        for i in 1..=4 {
            fs::write(gp.join(format!("sample{i}.t")), format!("v2 {i}\n")).expect("git sample2");
        }
        assert!(diff08_git(gp, &["add", "-A"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c2"])
                .status
                .success()
        );

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac1 =
            diff_p5_run_clean_env(&["diff", "--skip-to=sample2.t", "--name-only", "HEAD^"], lp);
        assert_cli_success(&l_ac1, "DIFF-21 AC1");
        assert!(l_ac1.stderr.is_empty(), "AC1 stderr must be empty");
        let g_ac1 = diff08_git(gp, &["diff", "--skip-to=sample2.t", "--name-only", "HEAD^"]);
        assert!(g_ac1.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "AC1 stdout must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_before);
    }

    // AC2 & AC3: F21 main fixture (`a`, `b`, `c`, `d` C1 -> C2)
    let libra_repo = tempdir().expect("libra f21 main tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    for name in ["a", "b", "c", "d"] {
        fs::write(lp.join(name), format!("{name}1\n")).expect("write c1");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    for name in ["a", "b", "c", "d"] {
        fs::write(lp.join(name), format!("{name}2\n")).expect("write c2");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();

    let git_repo = tempdir().expect("git f21 main tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    for name in ["a", "b", "c", "d"] {
        fs::write(gp.join(name), format!("{name}1\n")).expect("git write c1");
    }
    assert!(diff08_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    let g_c1 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    for name in ["a", "b", "c", "d"] {
        fs::write(gp.join(name), format!("{name}2\n")).expect("git write c2");
    }
    assert!(diff08_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    let g_c2 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC2: missing path rejected with `LBR-CLI-002`
    let l_ac2 = diff_p5_run_clean_env(&["diff", "--skip-to=nope", "--name-only", &l_c1, &l_c2], lp);
    assert!(!l_ac2.status.success(), "AC2 must fail on missing path");
    assert!(l_ac2.stdout.is_empty(), "AC2 stdout must be empty");
    let ac2_stderr = String::from_utf8_lossy(&l_ac2.stderr);
    assert!(
        ac2_stderr.contains("LBR-CLI-002"),
        "AC2 stderr must include LBR-CLI-002, got: {ac2_stderr}"
    );

    // AC3: `--skip-to=c --stat C1 C2`
    let l_ac3 = diff_p5_run_clean_env(&["diff", "--skip-to=c", "--stat", &l_c1, &l_c2], lp);
    assert_cli_success(&l_ac3, "DIFF-21 AC3");
    assert!(l_ac3.stderr.is_empty(), "AC3 stderr must be empty");
    let g_ac3 = diff08_git(gp, &["diff", "--skip-to=c", "--stat", &g_c1, &g_c2]);
    assert!(g_ac3.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ac3.stdout),
        String::from_utf8_lossy(&g_ac3.stdout),
        "AC3 stdout must match Git byte-for-byte"
    );

    // Verify skipped patch output matches Git byte-for-byte.
    let l_patch = diff_p5_run_clean_env(&["diff", "--skip-to=c", &l_c1, &l_c2], lp);
    assert_cli_success(&l_patch, "DIFF-21 patch");
    assert!(l_patch.stderr.is_empty());
    let g_patch = diff08_git(gp, &["diff", "--skip-to=c", &g_c1, &g_c2]);
    assert!(g_patch.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_patch.stdout),
        String::from_utf8_lossy(&g_patch.stdout),
        "skipped patch output must match Git byte-for-byte"
    );

    // Verify Git last-wins interaction between `--rotate-to` and `--skip-to`.
    let l_rot_then_skip = diff_p5_run_clean_env(
        &[
            "diff",
            "--rotate-to=b",
            "--skip-to=c",
            "--name-only",
            &l_c1,
            &l_c2,
        ],
        lp,
    );
    assert_cli_success(&l_rot_then_skip, "DIFF-21 rotate then skip");
    let g_rot_then_skip = diff08_git(
        gp,
        &[
            "diff",
            "--rotate-to=b",
            "--skip-to=c",
            "--name-only",
            &g_c1,
            &g_c2,
        ],
    );
    assert!(g_rot_then_skip.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_rot_then_skip.stdout),
        String::from_utf8_lossy(&g_rot_then_skip.stdout),
        "--rotate-to followed by --skip-to must match Git (last wins)"
    );

    let l_skip_then_rot = diff_p5_run_clean_env(
        &[
            "diff",
            "--skip-to=b",
            "--rotate-to=c",
            "--name-only",
            &l_c1,
            &l_c2,
        ],
        lp,
    );
    assert_cli_success(&l_skip_then_rot, "DIFF-21 skip then rotate");
    let g_skip_then_rot = diff08_git(
        gp,
        &[
            "diff",
            "--skip-to=b",
            "--rotate-to=c",
            "--name-only",
            &g_c1,
            &g_c2,
        ],
    );
    assert!(g_skip_then_rot.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_skip_then_rot.stdout),
        String::from_utf8_lossy(&g_skip_then_rot.stdout),
        "--skip-to followed by --rotate-to must match Git (last wins)"
    );

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-21 must be read-only"
    );
}

#[test]
fn lf08a_icase_conservative_regression() {
    let repo = super::case_sensitive_tempdir();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo")).expect("mkdir fOo");
    fs::create_dir_all(root.join("foo")).expect("mkdir foo");
    fs::write(root.join("fOo/BAR.txt"), "base-mixed\n").expect("write fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "base-lower\n").expect("write foo/BAR.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    fs::write(root.join("fOo/BAR.txt"), "changed-mixed\n").expect("modify fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "changed-lower\n").expect("modify foo/BAR.txt");

    let sub = root.join("fOo");
    // plain_positive_prefixes() returns None for :(icase), so diff conservatively
    // filters through the full PathspecSet matcher with literal cwd boundary.
    let sub_spec = libra::utils::pathspec::PathspecSet::from_workdir(
        &[":(icase)bar.txt".to_string()],
        &sub,
        root,
    )
    .expect("compile icase pathspec");
    assert_eq!(
        sub_spec.plain_positive_prefixes(),
        None,
        "plain_positive_prefixes must remain None for :(icase) specs"
    );

    let diff_sub = run_libra_command(&["diff", "--name-only", "--", ":(icase)bar.txt"], &sub);
    assert_cli_success(&diff_sub, "diff :(icase)bar.txt from fOo");
    let lines: Vec<&str> = std::str::from_utf8(&diff_sub.stdout)
        .expect("utf8 diff stdout")
        .lines()
        .collect();
    assert_eq!(
        lines,
        vec!["fOo/BAR.txt"],
        "diff :(icase)bar.txt from fOo must report only fOo/BAR.txt"
    );

    let diff_top = run_libra_command(
        &["diff", "--name-only", "--", ":(icase,top)foo/bar.txt"],
        &sub,
    );
    assert_cli_success(&diff_top, "diff :(icase,top)foo/bar.txt from fOo");
    let mut top_lines: Vec<&str> = std::str::from_utf8(&diff_top.stdout)
        .expect("utf8 diff top stdout")
        .lines()
        .collect();
    top_lines.sort();
    assert_eq!(
        top_lines,
        vec!["fOo/BAR.txt", "foo/BAR.txt"],
        "diff :(icase,top)foo/bar.txt must conservatively match both casings"
    );
}

fn diff_p5_run_clean_env_with_stdin(
    args: &[&str],
    cwd: &Path,
    stdin_bytes: &[u8],
) -> std::process::Output {
    use std::{io::Write as _, process::Stdio};
    let home = cwd.join(".libra-test-home");
    let _ = fs::create_dir_all(&home);
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .env_remove("LIBRA_ERROR_JSON")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra with stdin");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_bytes)
            .expect("write stdin bytes to libra");
    }
    child.wait_with_output().expect("wait for libra")
}

fn diff08_git_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> std::process::Output {
    use std::{io::Write as _, process::Stdio};
    let mut child = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git with stdin");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_bytes)
            .expect("write stdin bytes to git");
    }
    child.wait_with_output().expect("wait for git")
}

/// Build fixture F22 (mirrors Git `t4013-diff-various.sh:612-662`) in paired
/// Libra and Git tempdirs:
/// - `file0`: committed `1..=50`, then modified in worktree (`13` -> `ten and
///   three`, lines ending in `7` deleted, trailing blank line appended; line 37
///   remains an unsuppressed change under `-I'ten.*e' -I'^[124-9]'`).
/// - `file1`: staged `1..=50`, then modified in worktree (`13` -> `ten and
///   three`, lines matching `^[124-9]` suffixed with a space; every changed
///   line matches at least one `-I` pattern).
fn setup_f22_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let seq50: String = (1..=50).map(|n| format!("{n}\n")).collect();
    let mut file0_mod = String::new();
    for n in 1..=50 {
        let s = n.to_string();
        if s == "13" {
            file0_mod.push_str("ten and three\n");
        } else if !s.ends_with('7') {
            file0_mod.push_str(&s);
            file0_mod.push('\n');
        }
    }
    file0_mod.push('\n');

    let mut file1_mod = String::new();
    for n in 1..=50 {
        let s = n.to_string();
        if s == "13" {
            file1_mod.push_str("ten and three\n");
        } else if matches!(s.as_bytes().first(), Some(b'1' | b'2' | b'4'..=b'9')) {
            file1_mod.push_str(&s);
            file1_mod.push_str(" \n");
        } else {
            file1_mod.push_str(&s);
            file1_mod.push('\n');
        }
    }

    let libra_repo = tempdir().expect("libra f22 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("file0"), &seq50).expect("libra write file0");
    assert_cli_success(&run_libra_command(&["add", "file0"], lp), "libra add file0");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
        "libra commit initial",
    );
    fs::write(lp.join("file0"), &file0_mod).expect("libra modify file0");
    fs::write(lp.join("file1"), &seq50).expect("libra write file1");
    assert_cli_success(&run_libra_command(&["add", "file1"], lp), "libra add file1");
    fs::write(lp.join("file1"), &file1_mod).expect("libra modify file1");

    let git_repo = tempdir().expect("git f22 tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("file0"), &seq50).expect("git write file0");
    assert!(diff08_git(gp, &["add", "file0"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "initial"])
            .status
            .success()
    );
    fs::write(gp.join("file0"), &file0_mod).expect("git modify file0");
    fs::write(gp.join("file1"), &seq50).expect("git write file1");
    assert!(diff08_git(gp, &["add", "file1"]).status.success());
    fs::write(gp.join("file1"), &file1_mod).expect("git modify file1");

    (libra_repo, git_repo)
}

/// DIFF-22 (V1 / AC1–AC2; #811): repeatable `-I <regex>` accumulates patterns
/// and suppresses fully-matching hunks (`t4013-diff-various.sh:619`), while an
/// invalid `-I` / `--ignore-matching-lines` regex fails with `LBR-CLI-002`.
#[test]
fn ignore_matching_lines_repeated_and_suppresses_hunks() {
    let (libra_repo, git_repo) = setup_f22_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC1: repeated `-I` with `--ignore-blank-lines` matches Git byte-for-byte.
    let ac1_args = [
        "diff",
        "--ignore-blank-lines",
        "-Iten.*e",
        "-I^[124-9]",
        "--",
        "file0",
    ];
    let l_ac1 = diff_p5_run_clean_env(&ac1_args, lp);
    assert_cli_success(&l_ac1, "DIFF-22 AC1");
    assert!(
        l_ac1.stderr.is_empty(),
        "AC1 stderr must be empty: {}",
        String::from_utf8_lossy(&l_ac1.stderr)
    );
    let g_ac1 = diff08_git(gp, &ac1_args);
    assert!(g_ac1.status.success());
    let l_ac1_stdout = String::from_utf8_lossy(&l_ac1.stdout);
    let g_ac1_stdout = String::from_utf8_lossy(&g_ac1.stdout);
    assert_eq!(
        l_ac1_stdout, g_ac1_stdout,
        "DIFF-22 AC1 stdout must match Git byte-for-byte"
    );
    assert!(
        l_ac1_stdout.contains("@@ -34,7 +31,6 @@") && l_ac1_stdout.contains("\n-37\n"),
        "AC1 must retain only the unsuppressed -37 hunk: {l_ac1_stdout}"
    );

    // AC2: invalid `--ignore-matching-lines` regex fails with `LBR-CLI-002` and empty stdout.
    let l_ac2 = diff_p5_run_clean_env(&["diff", "--ignore-matching-lines=^[124-9"], lp);
    assert!(
        !l_ac2.status.success(),
        "AC2 invalid regex must exit non-zero"
    );
    assert!(
        l_ac2.stdout.is_empty(),
        "AC2 stdout must be empty: {}",
        String::from_utf8_lossy(&l_ac2.stdout)
    );
    let ac2_stderr = String::from_utf8_lossy(&l_ac2.stderr);
    assert!(
        ac2_stderr.contains("LBR-CLI-002"),
        "AC2 stderr must contain LBR-CLI-002: {ac2_stderr}"
    );

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-22 V1 must be read-only"
    );
}

/// DIFF-22 (V2 / AC3–AC4; #811): a modified file (`file1`) whose hunks are all
/// suppressed by `-I` disappears from both unified diff and `--stat`.
#[test]
fn ignore_matching_lines_suppresses_modified_hunks() {
    let (libra_repo, git_repo) = setup_f22_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC3: unified diff keeps `file0` and omits `file1`, matching Git byte-for-byte.
    let ac3_args = ["diff", "--ignore-blank-lines", "-Iten.*e", "-I^[124-9]"];
    let l_ac3 = diff_p5_run_clean_env(&ac3_args, lp);
    assert_cli_success(&l_ac3, "DIFF-22 AC3");
    assert!(
        l_ac3.stderr.is_empty(),
        "AC3 stderr must be empty: {}",
        String::from_utf8_lossy(&l_ac3.stderr)
    );
    let g_ac3 = diff08_git(gp, &ac3_args);
    assert!(g_ac3.status.success());
    let l_ac3_stdout = String::from_utf8_lossy(&l_ac3.stdout);
    let g_ac3_stdout = String::from_utf8_lossy(&g_ac3.stdout);
    assert_eq!(
        l_ac3_stdout, g_ac3_stdout,
        "DIFF-22 AC3 stdout must match Git byte-for-byte"
    );
    assert!(l_ac3_stdout.contains("diff --git a/file0 b/file0"));
    assert!(!l_ac3_stdout.contains("file1"));

    // AC4: `--stat` lists only `file0` and omits `file1`.
    // Note: `render.rs::format_diff_stat` currently retains `, 0 insertions(+)`
    // (omitting zero clauses in `--stat`/`--shortstat` is tracked in DIFF-24
    // and pinned by existing `diff_test.rs:305`); compare the file lines
    // verbatim against Git and verify the summary matches after normalizing
    // that pre-existing `, 0 insertions(+)` clause.
    let ac4_args = [
        "diff",
        "--stat",
        "--ignore-blank-lines",
        "-Iten.*e",
        "-I^[124-9]",
    ];
    let l_ac4 = diff_p5_run_clean_env(&ac4_args, lp);
    assert_cli_success(&l_ac4, "DIFF-22 AC4");
    assert!(
        l_ac4.stderr.is_empty(),
        "AC4 stderr must be empty: {}",
        String::from_utf8_lossy(&l_ac4.stderr)
    );
    let g_ac4 = diff08_git(gp, &ac4_args);
    assert!(g_ac4.status.success());
    let l_ac4_stdout = String::from_utf8_lossy(&l_ac4.stdout);
    let g_ac4_stdout = String::from_utf8_lossy(&g_ac4.stdout);
    assert!(
        !l_ac4_stdout.contains("file1"),
        "AC4 --stat must omit fully suppressed file1: {l_ac4_stdout}"
    );
    assert_eq!(
        l_ac4_stdout.lines().next(),
        g_ac4_stdout.lines().next(),
        "AC4 --stat file line must match Git byte-for-byte"
    );
    assert_eq!(
        l_ac4_stdout.replace(", 0 insertions(+)", ""),
        g_ac4_stdout,
        "AC4 --stat output must match Git (modulo DIFF-24 zero-insertion summary clause)"
    );

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-22 V2 must be read-only"
    );
}

/// DIFF-22 (V3 / AC5–AC8; #811): a modified file whose hunks are all
/// suppressed by `-I` disappears from `--raw`, `--name-only`, `--name-status`
/// (`t4013-diff-various.sh:651`), and exits 0 under `--exit-code` when no other
/// changes remain.
#[test]
fn ignore_matching_lines_ignore_matching_file_t4013() {
    let (libra_repo, git_repo) = setup_f22_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap_before = diff_p5_readonly_snapshot(lp);

    for (label, flag) in [
        ("AC5 --raw", "--raw"),
        ("AC6 --name-only", "--name-only"),
        ("AC7 --name-status", "--name-status"),
    ] {
        let args = [
            "diff",
            flag,
            "--ignore-blank-lines",
            "-Iten.*e",
            "-I^[124-9]",
        ];
        let l_out = diff_p5_run_clean_env(&args, lp);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} stderr must be empty: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = diff08_git(gp, &args);
        assert!(g_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-22 {label} stdout must match Git byte-for-byte"
        );
    }

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-22 AC5-AC7 must be read-only"
    );

    // AC8: restore `file0` so only the fully-suppressed `file1` differs;
    // `--exit-code` must exit 0 with empty stdout.
    let seq50: String = (1..=50).map(|n| format!("{n}\n")).collect();
    fs::write(lp.join("file0"), &seq50).expect("restore libra file0");
    let snap_ac8 = diff_p5_readonly_snapshot(lp);
    let l_ac8 = diff_p5_run_clean_env(
        &[
            "diff",
            "--ignore-blank-lines",
            "-Iten.*e",
            "-I^[124-9]",
            "--exit-code",
        ],
        lp,
    );
    assert_eq!(
        l_ac8.status.code(),
        Some(0),
        "DIFF-22 AC8 --exit-code must exit 0 when only suppressed modifications remain: stderr={}",
        String::from_utf8_lossy(&l_ac8.stderr)
    );
    assert!(
        l_ac8.stdout.is_empty(),
        "DIFF-22 AC8 stdout must be empty: {}",
        String::from_utf8_lossy(&l_ac8.stdout)
    );
    assert!(l_ac8.stderr.is_empty());
    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_ac8,
        "DIFF-22 AC8 must be read-only"
    );
}

/// Build fixture F49 subcase A in paired Libra and Git repos:
/// committed `old.txt` (`y1\ny2\n`), staged addition `new.txt` (`x1\nx2\n`),
/// staged deletion `old.txt`.
fn setup_f49a_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("libra f49a tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("old.txt"), "y1\ny2\n").expect("libra write old.txt");
    assert_cli_success(
        &run_libra_command(&["add", "old.txt"], lp),
        "libra add old.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
        "libra commit initial",
    );
    fs::write(lp.join("new.txt"), "x1\nx2\n").expect("libra write new.txt");
    assert_cli_success(
        &run_libra_command(&["add", "new.txt"], lp),
        "libra add new.txt",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "old.txt"], lp),
        "libra rm old.txt",
    );

    let git_repo = tempdir().expect("git f49a tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("old.txt"), "y1\ny2\n").expect("git write old.txt");
    assert!(diff08_git(gp, &["add", "old.txt"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "initial"])
            .status
            .success()
    );
    fs::write(gp.join("new.txt"), "x1\nx2\n").expect("git write new.txt");
    assert!(diff08_git(gp, &["add", "new.txt"]).status.success());
    assert!(diff08_git(gp, &["rm", "-q", "old.txt"]).status.success());

    (libra_repo, git_repo)
}

/// DIFF-49 (V1 / AC1–AC2; #853/#811): an added file whose every added line
/// matches `-I` is still retained in `--stat` and `--name-only`, matching Git.
#[test]
fn ignore_matching_lines_keeps_added_file_in_stat_and_name_only() {
    let (libra_repo, git_repo) = setup_f49a_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap_before = diff_p5_readonly_snapshot(lp);

    for (label, flag) in [("AC1 --stat", "--stat"), ("AC2 --name-only", "--name-only")] {
        let args = ["diff", "--cached", flag, "-I^[xy]", "--", "new.txt"];
        let l_out = diff_p5_run_clean_env(&args, lp);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} stderr must be empty: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = diff08_git(gp, &args);
        assert!(g_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-49 {label} stdout must match Git byte-for-byte"
        );
    }

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-49 V1 must be read-only"
    );
}

/// DIFF-49 (V2 / AC3–AC4; #853/#811): a deleted file whose every deleted line
/// matches `-I` is still retained in `--stat` and `--name-only`, matching Git.
#[test]
fn ignore_matching_lines_keeps_deleted_file_in_stat_and_name_only() {
    let (libra_repo, git_repo) = setup_f49a_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap_before = diff_p5_readonly_snapshot(lp);

    for (label, flag) in [("AC3 --stat", "--stat"), ("AC4 --name-only", "--name-only")] {
        let args = ["diff", "--cached", flag, "-I^[xy]", "--", "old.txt"];
        let l_out = diff_p5_run_clean_env(&args, lp);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} stderr must be empty: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = diff08_git(gp, &args);
        assert!(g_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-49 {label} stdout must match Git byte-for-byte"
        );
    }

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-49 V2 must be read-only"
    );
}

/// DIFF-49 (V3 / AC5–AC8; #853): replicates Git `t4013-diff-various.sh:664`
/// (`ignore all content changes`): deleted `file1`, file-to-dir `file2/`, and
/// unmerged `file3` (stage 1=`A\n`, stage 2=`B\n`, worktree=`B\n`) stay visible
/// under `--raw`, `--name-only`, `--name-status` with `-I'.*'` and exit 1 under
/// `--quiet -I'.*'`.
#[test]
fn ignore_matching_lines_ignore_all_content_changes_t4013() {
    let libra_repo = tempdir().expect("libra f49u tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    fs::write(lp.join("init"), "init\n").expect("libra write init");
    assert_cli_success(&run_libra_command(&["add", "init"], lp), "libra add init");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "libra commit init",
    );
    fs::write(lp.join("file1"), "").expect("libra write file1");
    fs::write(lp.join("file2"), "").expect("libra write file2");
    fs::write(lp.join("file3"), "").expect("libra write file3");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2", "file3"], lp),
        "libra add files",
    );
    fs::remove_file(lp.join("file1")).expect("libra rm file1");
    fs::remove_file(lp.join("file2")).expect("libra rm file2");
    fs::create_dir(lp.join("file2")).expect("libra mkdir file2");
    fs::write(lp.join("file3"), "B\n").expect("libra write file3 B");
    let l_hash_a_out =
        diff_p5_run_clean_env_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"A\n");
    assert_cli_success(&l_hash_a_out, "libra hash-object A");
    let l_hash_a = String::from_utf8_lossy(&l_hash_a_out.stdout)
        .trim()
        .to_string();
    let l_hash_b_out =
        diff_p5_run_clean_env_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"B\n");
    assert_cli_success(&l_hash_b_out, "libra hash-object B");
    let l_hash_b = String::from_utf8_lossy(&l_hash_b_out.stdout)
        .trim()
        .to_string();
    let index_info = format!(
        "0 0000000000000000000000000000000000000000\tfile3\n100644 {l_hash_a} 1\tfile3\n100644 {l_hash_b} 2\tfile3\n"
    );
    let l_ui = diff_p5_run_clean_env_with_stdin(
        &["update-index", "--index-info"],
        lp,
        index_info.as_bytes(),
    );
    assert_cli_success(&l_ui, "libra update-index --index-info");

    let git_repo = tempdir().expect("git f49u tempdir");
    let gp = git_repo.path();
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(gp.join("init"), "init\n").expect("git write init");
    assert!(diff08_git(gp, &["add", "init"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    fs::write(gp.join("file1"), "").expect("git write file1");
    fs::write(gp.join("file2"), "").expect("git write file2");
    fs::write(gp.join("file3"), "").expect("git write file3");
    assert!(
        diff08_git(gp, &["add", "file1", "file2", "file3"])
            .status
            .success()
    );
    fs::remove_file(gp.join("file1")).expect("git rm file1");
    fs::remove_file(gp.join("file2")).expect("git rm file2");
    fs::create_dir(gp.join("file2")).expect("git mkdir file2");
    fs::write(gp.join("file3"), "B\n").expect("git write file3 B");
    let g_hash_a_out = diff08_git_with_stdin(gp, &["hash-object", "-w", "--stdin"], b"A\n");
    assert!(g_hash_a_out.status.success());
    let g_hash_a = String::from_utf8_lossy(&g_hash_a_out.stdout)
        .trim()
        .to_string();
    let g_hash_b_out = diff08_git_with_stdin(gp, &["hash-object", "-w", "--stdin"], b"B\n");
    assert!(g_hash_b_out.status.success());
    let g_hash_b = String::from_utf8_lossy(&g_hash_b_out.stdout)
        .trim()
        .to_string();
    let git_index_info = format!(
        "0 0000000000000000000000000000000000000000\tfile3\n100644 {g_hash_a} 1\tfile3\n100644 {g_hash_b} 2\tfile3\n"
    );
    let g_ui = diff08_git_with_stdin(
        gp,
        &["update-index", "--index-info"],
        git_index_info.as_bytes(),
    );
    assert!(g_ui.status.success());

    let snap_before = diff_p5_readonly_snapshot(lp);

    // AC5-AC7: --raw, --name-only, --name-status match Git byte-for-byte.
    for (label, flag) in [
        ("AC5 --raw", "--raw"),
        ("AC6 --name-only", "--name-only"),
        ("AC7 --name-status", "--name-status"),
    ] {
        let args = ["diff", flag, "--ignore-blank-lines", "-I.*"];
        let l_out = diff_p5_run_clean_env(&args, lp);
        assert_cli_success(&l_out, label);
        assert!(
            l_out.stderr.is_empty(),
            "{label} stderr must be empty: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        let g_out = diff08_git(gp, &args);
        assert!(g_out.status.success());
        let l_stdout = String::from_utf8_lossy(&l_out.stdout);
        let g_stdout = String::from_utf8_lossy(&g_out.stdout);
        assert_eq!(
            l_stdout, g_stdout,
            "DIFF-49 {label} stdout must match Git byte-for-byte"
        );
        if flag == "--raw" {
            assert_eq!(l_stdout.lines().count(), 3);
            assert!(!l_stdout.contains("diff --git"));
        }
    }

    // AC8: `--quiet -I'.*'` exits 1 with empty stdout.
    let l_ac8 = diff_p5_run_clean_env(&["diff", "--quiet", "-I.*"], lp);
    let g_ac8 = diff08_git(gp, &["diff", "--quiet", "-I.*"]);
    assert_eq!(g_ac8.status.code(), Some(1));
    assert_eq!(
        l_ac8.status.code(),
        Some(1),
        "DIFF-49 AC8 --quiet -I'.*' must exit 1: stderr={}",
        String::from_utf8_lossy(&l_ac8.stderr)
    );
    assert!(
        l_ac8.stdout.is_empty(),
        "DIFF-49 AC8 stdout must be empty: {}",
        String::from_utf8_lossy(&l_ac8.stdout)
    );
    assert!(l_ac8.stderr.is_empty());

    assert_eq!(
        diff_p5_readonly_snapshot(lp),
        snap_before,
        "DIFF-49 V3 must be read-only"
    );
}

/// DIFF-23 (V1 / AC1–AC4; #826): `--pickaxe-regex` makes `-S <pattern>` match
/// as a regex instead of a literal string, rejects invalid regexes with
/// `LBR-CLI-002`, preserves literal `-S` without the flag, and matches Git
/// `t4062-diff-pickaxe.sh:24` on the 4096-zeroes fixture.
#[test]
fn pickaxe_regex_modifies_s_search() {
    // AC1-AC3 fixture: C1 -> C2
    {
        let libra_repo = tempdir().expect("libra f23 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("a.txt"), "foo1\nx\n").expect("libra write a.txt c1");
        fs::write(lp.join("b.txt"), "y\n").expect("libra write b.txt c1");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit c1",
        );
        let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        fs::write(lp.join("a.txt"), "foo1\nfoo2\nx\n").expect("libra write a.txt c2");
        fs::write(lp.join("b.txt"), "y\nfoo[0-9]+\n").expect("libra write b.txt c2");
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
            "libra commit c2",
        );
        let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();

        let git_repo = tempdir().expect("git f23 tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        fs::write(gp.join("a.txt"), "foo1\nx\n").expect("git write a.txt c1");
        fs::write(gp.join("b.txt"), "y\n").expect("git write b.txt c1");
        assert!(diff08_git(gp, &["add", "."]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        let g_c1 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
        fs::write(gp.join("a.txt"), "foo1\nfoo2\nx\n").expect("git write a.txt c2");
        fs::write(gp.join("b.txt"), "y\nfoo[0-9]+\n").expect("git write b.txt c2");
        assert!(diff08_git(gp, &["add", "."]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "c2"])
                .status
                .success()
        );
        let g_c2 = String::from_utf8_lossy(&diff08_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        let snap_before = diff_p5_readonly_snapshot(lp);

        // AC1: `-S'foo[0-9]+' --pickaxe-regex` matches `a.txt` only.
        let l_ac1 = diff_p5_run_clean_env(
            &[
                "diff",
                "-Sfoo[0-9]+",
                "--pickaxe-regex",
                "--name-only",
                &l_c1,
                &l_c2,
            ],
            lp,
        );
        assert_cli_success(&l_ac1, "DIFF-23 AC1");
        assert!(l_ac1.stderr.is_empty());
        let g_ac1 = diff08_git(
            gp,
            &[
                "diff",
                "-Sfoo[0-9]+",
                "--pickaxe-regex",
                "--name-only",
                &g_c1,
                &g_c2,
            ],
        );
        assert!(g_ac1.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-23 AC1 stdout must match Git byte-for-byte"
        );
        assert_eq!(String::from_utf8_lossy(&l_ac1.stdout), "a.txt\n");

        // AC2: invalid regex with `--pickaxe-regex` fails with `LBR-CLI-002` and empty stdout.
        let l_ac2 = diff_p5_run_clean_env(&["diff", "-Sfoo[", "--pickaxe-regex", &l_c1, &l_c2], lp);
        assert!(!l_ac2.status.success());
        assert!(l_ac2.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&l_ac2.stderr).contains("LBR-CLI-002"),
            "AC2 stderr must contain LBR-CLI-002: {}",
            String::from_utf8_lossy(&l_ac2.stderr)
        );

        // AC3: without `--pickaxe-regex`, `-S'foo[0-9]+'` matches literal `b.txt` only.
        let l_ac3 =
            diff_p5_run_clean_env(&["diff", "-Sfoo[0-9]+", "--name-only", &l_c1, &l_c2], lp);
        assert_cli_success(&l_ac3, "DIFF-23 AC3");
        assert!(l_ac3.stderr.is_empty());
        let g_ac3 = diff08_git(gp, &["diff", "-Sfoo[0-9]+", "--name-only", &g_c1, &g_c2]);
        assert!(g_ac3.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-23 AC3 stdout must match Git byte-for-byte"
        );
        assert_eq!(String::from_utf8_lossy(&l_ac3.stdout), "b.txt\n");

        assert_eq!(
            diff_p5_readonly_snapshot(lp),
            snap_before,
            "DIFF-23 AC1-AC3 must be read-only"
        );
    }

    // AC4: replicate Git `t4062-diff-pickaxe.sh:24` (4096 zeroes).
    {
        let zeroes = "0".repeat(4096);
        let libra_repo = tempdir().expect("libra f23 t4062 tempdir");
        let lp = libra_repo.path();
        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        fs::write(lp.join("initial"), "initial\n").expect("libra write initial");
        assert_cli_success(
            &run_libra_command(&["add", "initial"], lp),
            "libra add initial",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
            "libra commit initial",
        );
        fs::write(lp.join("4096-zeroes.txt"), &zeroes).expect("libra write 4096-zeroes.txt");
        assert_cli_success(
            &run_libra_command(&["add", "4096-zeroes.txt"], lp),
            "libra add 4096-zeroes.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "4096 zeroes", "--no-verify"], lp),
            "libra commit 4096 zeroes",
        );

        let git_repo = tempdir().expect("git f23 t4062 tempdir");
        let gp = git_repo.path();
        assert!(
            diff08_git(gp, &["init", "-q", "-b", "main"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.name", "T"])
                .status
                .success()
        );
        assert!(
            diff08_git(gp, &["config", "user.email", "t@e"])
                .status
                .success()
        );
        fs::write(gp.join("initial"), "initial\n").expect("git write initial");
        assert!(diff08_git(gp, &["add", "initial"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "initial"])
                .status
                .success()
        );
        fs::write(gp.join("4096-zeroes.txt"), &zeroes).expect("git write 4096-zeroes.txt");
        assert!(diff08_git(gp, &["add", "4096-zeroes.txt"]).status.success());
        assert!(
            diff08_git(gp, &["commit", "-q", "-m", "4096 zeroes"])
                .status
                .success()
        );

        let snap_before = diff_p5_readonly_snapshot(lp);
        let l_ac4 = diff_p5_run_clean_env(
            &["diff", "--name-only", "-S0", "--pickaxe-regex", "HEAD^"],
            lp,
        );
        assert_cli_success(&l_ac4, "DIFF-23 AC4");
        assert!(l_ac4.stderr.is_empty());
        let g_ac4 = diff08_git(
            gp,
            &["diff", "--name-only", "-S0", "--pickaxe-regex", "HEAD^"],
        );
        assert!(g_ac4.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_ac4.stdout),
            String::from_utf8_lossy(&g_ac4.stdout),
            "DIFF-23 AC4 stdout must match Git byte-for-byte"
        );
        assert_eq!(String::from_utf8_lossy(&l_ac4.stdout), "4096-zeroes.txt\n");
        assert_eq!(
            diff_p5_readonly_snapshot(lp),
            snap_before,
            "DIFF-23 AC4 must be read-only"
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-diff Phase 6 & 7 (DIFF-24 .. DIFF-32)
// ---------------------------------------------------------------------------

fn diff_p6_git(root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
        .expect("spawn git")
}

fn diff_p6_git_with_stdin(root: &Path, args: &[&str], stdin_bytes: &[u8]) -> std::process::Output {
    use std::io::Write as _;
    let mut child = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git stdin");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write git stdin");
    }
    child.wait_with_output().expect("wait git stdin")
}

fn diff_p6_init_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("libra p6 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    let git_repo = tempdir().expect("git p6 tempdir");
    let gp = git_repo.path();
    assert!(
        diff_p6_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );
    (libra_repo, git_repo)
}

#[cfg(unix)]
fn diff_p6_chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// Replicate upstream Git `t4047-diff-dirstat.sh` setup verbatim in paired
/// Libra and Git repos, including `diff.renames = false`.
fn setup_t4047_dirstat_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    fn write_ten_lines(
        root: &Path,
        rel: &str,
        prefix: &str,
        swap_first_two: bool,
        first_override: Option<&str>,
    ) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        let mut lines: Vec<String> = (0..10).map(|i| format!("{prefix} line #{i}\n")).collect();
        if let Some(first) = first_override {
            lines[0] = format!("{first}\n");
        }
        if swap_first_two {
            lines.swap(0, 1);
        }
        fs::write(&full, lines.concat()).expect("write t4047 file");
    }

    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        write_ten_lines(root, "unchanged/text", "unchanged      ", false, None);
        write_ten_lines(root, "changed/text", "changed        ", false, None);
        write_ten_lines(root, "rearranged/text", "rearranged     ", false, None);
        write_ten_lines(
            root,
            "src/copy/unchanged/text",
            "copy  unchanged",
            false,
            None,
        );
        write_ten_lines(
            root,
            "src/copy/changed/text",
            "copy    changed",
            false,
            None,
        );
        write_ten_lines(
            root,
            "src/copy/rearranged/text",
            "copy rearranged",
            false,
            None,
        );
        write_ten_lines(
            root,
            "src/move/unchanged/text",
            "move  unchanged",
            false,
            None,
        );
        write_ten_lines(
            root,
            "src/move/changed/text",
            "move    changed",
            false,
            None,
        );
        write_ten_lines(
            root,
            "src/move/rearranged/text",
            "move rearranged",
            false,
            None,
        );
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add init");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
        "libra commit init",
    );
    assert!(diff_p6_git(gp, &["add", "."]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "initial"])
            .status
            .success()
    );

    for root in [lp, gp] {
        write_ten_lines(
            root,
            "changed/text",
            "changed        ",
            false,
            Some("CHANGED XXXXXXX line #0"),
        );
        write_ten_lines(root, "rearranged/text", "rearranged     ", true, None);
        write_ten_lines(
            root,
            "dst/copy/unchanged/text",
            "copy  unchanged",
            false,
            None,
        );
        write_ten_lines(
            root,
            "dst/copy/changed/text",
            "copy    changed",
            false,
            Some("copy XXXCHANGED line #0"),
        );
        write_ten_lines(
            root,
            "dst/copy/rearranged/text",
            "copy rearranged",
            true,
            None,
        );
        write_ten_lines(
            root,
            "dst/move/unchanged/text",
            "move  unchanged",
            false,
            None,
        );
        write_ten_lines(
            root,
            "dst/move/changed/text",
            "move    changed",
            false,
            Some("move XXXCHANGED line #0"),
        );
        write_ten_lines(
            root,
            "dst/move/rearranged/text",
            "move rearranged",
            true,
            None,
        );
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add changes");
    for rm_dir in [
        "src/move/unchanged",
        "src/move/changed",
        "src/move/rearranged",
    ] {
        assert_cli_success(
            &run_libra_command(&["rm", "-r", rm_dir], lp),
            "libra rm src/move",
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "changes", "--no-verify"], lp),
        "libra commit changes",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.renames", "false"], lp),
        "libra config diff.renames false",
    );

    assert!(diff_p6_git(gp, &["add", "."]).status.success());
    for rm_dir in [
        "src/move/unchanged",
        "src/move/changed",
        "src/move/rearranged",
    ] {
        assert!(
            diff_p6_git(gp, &["rm", "-q", "-r", rm_dir])
                .status
                .success()
        );
    }
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "changes"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(gp, &["config", "diff.renames", "false"])
            .status
            .success()
    );

    (libra_repo, git_repo)
}

/// DIFF-24 (V1 / AC1–AC4; #814): `--shortstat` omits 0-deletion when only
/// insertions exist, omits 0-insertion when only deletions exist, prints
/// `0 insertions(+), 0 deletions(-)` for mode-only changes (`t4006:44`), and
/// prints empty output when there are no changes.
#[test]
fn shortstat_zero_counts_match_git() {
    // AC1 (insertions only), AC2 (deletions only), AC4 (clean).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("a.txt"), "1\n").expect("write a.txt");
        }
        assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "libra add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
            "libra commit",
        );
        assert!(diff_p6_git(gp, &["add", "a.txt"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "init"])
                .status
                .success()
        );

        // AC4: clean worktree -> empty output.
        let snap_n = diff_p5_readonly_snapshot(lp);
        let l_n = diff_p5_run_clean_env(&["diff", "--shortstat"], lp);
        let g_n = diff_p6_git(gp, &["diff", "--shortstat"]);
        assert_cli_success(&l_n, "DIFF-24 AC4");
        assert!(g_n.status.success());
        assert!(l_n.stdout.is_empty());
        assert!(l_n.stderr.is_empty());
        assert_eq!(l_n.stdout, g_n.stdout);
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_n);

        // AC1: append one line (1 insertion, 0 deletions).
        for root in [lp, gp] {
            fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt I");
        }
        let snap_i = diff_p5_readonly_snapshot(lp);
        let l_i = diff_p5_run_clean_env(&["diff", "--shortstat"], lp);
        let g_i = diff_p6_git(gp, &["diff", "--shortstat"]);
        assert_cli_success(&l_i, "DIFF-24 AC1");
        assert!(g_i.status.success());
        assert!(l_i.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_i.stdout),
            String::from_utf8_lossy(&g_i.stdout),
            "DIFF-24 AC1 must match Git byte-for-byte"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_i.stdout),
            " 1 file changed, 1 insertion(+)\n"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_i);

        // AC2: delete one line (0 insertions, 1 deletion).
        for root in [lp, gp] {
            fs::write(root.join("a.txt"), "").expect("write a.txt D");
        }
        let snap_d = diff_p5_readonly_snapshot(lp);
        let l_d = diff_p5_run_clean_env(&["diff", "--shortstat"], lp);
        let g_d = diff_p6_git(gp, &["diff", "--shortstat"]);
        assert_cli_success(&l_d, "DIFF-24 AC2");
        assert!(g_d.status.success());
        assert!(l_d.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_d.stdout),
            String::from_utf8_lossy(&g_d.stdout),
            "DIFF-24 AC2 must match Git byte-for-byte"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_d.stdout),
            " 1 file changed, 1 deletion(-)\n"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_d);
    }

    // AC3: mode-only change (upstream t4006-diff-mode.sh:44).
    #[cfg(unix)]
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("rezrov"), "frotz\n").expect("write rezrov");
            diff_p6_chmod(&root.join("rezrov"), 0o755);
        }
        assert_cli_success(
            &run_libra_command(&["add", "rezrov"], lp),
            "libra add rezrov",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "one", "--no-verify"], lp),
            "libra commit one",
        );
        assert!(diff_p6_git(gp, &["add", "rezrov"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "one"])
                .status
                .success()
        );

        for root in [lp, gp] {
            diff_p6_chmod(&root.join("rezrov"), 0o644);
        }
        let snap_m = diff_p5_readonly_snapshot(lp);
        let l_m = diff_p5_run_clean_env(&["diff", "HEAD", "--shortstat"], lp);
        let g_m = diff_p6_git(gp, &["diff", "HEAD", "--shortstat"]);
        assert_cli_success(&l_m, "DIFF-24 AC3");
        assert!(g_m.status.success());
        assert!(l_m.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_m.stdout),
            String::from_utf8_lossy(&g_m.stdout),
            "DIFF-24 AC3 must match Git byte-for-byte"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_m.stdout),
            " 1 file changed, 0 insertions(+), 0 deletions(-)\n"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_m);
    }
}

/// DIFF-25 (V1 / AC1–AC6; #815): `--shortstat` combined with `--dirstat`
/// renders both outputs (shortstat line first, then dirstat lines) for
/// `changes`, `lines`, and `files`, including upstream `t4047-diff-dirstat.sh:978`.
#[test]
fn shortstat_and_dirstat_both_render() {
    // AC1-AC3: flat two-directory fixture.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::create_dir_all(root.join("d1")).expect("mkdir d1");
            fs::create_dir_all(root.join("d2")).expect("mkdir d2");
            fs::write(root.join("d1/a.txt"), "1\n2\n3\n4\n").expect("write d1/a");
            fs::write(root.join("d2/b.txt"), "1\n2\n").expect("write d2/b");
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit c1",
        );
        let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        let g_c1 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        for root in [lp, gp] {
            fs::write(root.join("d1/a.txt"), "1\nX\n3\nY\n").expect("write d1/a c2");
            fs::write(root.join("d2/b.txt"), "1\nZ\n").expect("write d2/b c2");
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
            "libra commit c2",
        );
        let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "c2"])
                .status
                .success()
        );
        let g_c2 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        let snap = diff_p5_readonly_snapshot(lp);
        for (label, flag) in [
            ("AC1 changes", "--dirstat=changes"),
            ("AC2 lines", "--dirstat=lines"),
            ("AC3 files", "--dirstat=files"),
        ] {
            let l_out = diff_p5_run_clean_env(&["diff", "--shortstat", flag, &l_c1, &l_c2], lp);
            let g_out = diff_p6_git(gp, &["diff", "--shortstat", flag, &g_c1, &g_c2]);
            assert_cli_success(&l_out, label);
            assert!(g_out.status.success());
            assert!(l_out.stderr.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
                "DIFF-25 {label} must match Git byte-for-byte"
            );
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC4-AC6: upstream t4047-diff-dirstat.sh:978.
    {
        let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let snap = diff_p5_readonly_snapshot(lp);

        for (label, flag) in [
            ("AC4 changes", "--dirstat=changes"),
            ("AC5 lines", "--dirstat=lines"),
            ("AC6 files", "--dirstat=files"),
        ] {
            let l_out = diff_p5_run_clean_env(&["diff", "--shortstat", flag, "HEAD^..HEAD"], lp);
            let g_out = diff_p6_git(gp, &["diff", "--shortstat", flag, "HEAD^..HEAD"]);
            assert_cli_success(&l_out, label);
            assert!(g_out.status.success());
            assert!(l_out.stderr.is_empty());
            let l_text = String::from_utf8_lossy(&l_out.stdout);
            let g_text = String::from_utf8_lossy(&g_out.stdout);
            let l_matches = l_text
                .lines()
                .filter(|line| line.ends_with(" dst/copy/changed/"))
                .count();
            let g_matches = g_text
                .lines()
                .filter(|line| line.ends_with(" dst/copy/changed/"))
                .count();
            assert_eq!(g_matches, 1);
            assert_eq!(
                l_matches, 1,
                "DIFF-25 {label} must emit exactly 1 dst/copy/changed/ line: {l_text}"
            );
            assert_eq!(l_text, g_text, "DIFF-25 {label} full output matches Git");
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-26 (V1 / AC1–AC8; #830): `--stat` marks added, modified, deleted,
/// exact-renamed, modified-renamed, and chmod-only (`t4006:50`) binary files
/// with `Bin`, excludes binary files from shortstat line counts, and diffs as
/// text under `-a`.
#[test]
fn stat_marks_binary_files_as_bin() {
    // AC1-AC7: commit-to-commit binary fixture F26.
    {
        let mut m_c1 = vec![0u8];
        m_c1.extend(std::iter::repeat_n(b'm', 200));
        let mut m_c2 = vec![0u8];
        m_c2.extend(std::iter::repeat_n(b'm', 250));

        let mut d_c1 = vec![0u8];
        d_c1.extend(std::iter::repeat_n(b'd', 300));

        let mut r_bytes = vec![0u8];
        r_bytes.extend(std::iter::repeat_n(b'x', 500));

        let mut rc_c1 = vec![0u8];
        for i in 0..100u32 {
            rc_c1.extend_from_slice(format!("binary block {i:04}\n").as_bytes());
        }
        assert_eq!(rc_c1.len(), 1801);
        let mut rc_c2 = vec![0u8];
        for i in 0..90u32 {
            rc_c2.extend_from_slice(format!("binary block {i:04}\n").as_bytes());
        }
        for i in 90..100u32 {
            rc_c2.extend_from_slice(format!("changed  block {i:04}\n").as_bytes());
        }
        assert_eq!(rc_c2.len(), 1821);

        let mut c_bytes = vec![0u8];
        c_bytes.extend(std::iter::repeat_n(b'c', 50));

        let mut n_c2 = vec![0u8];
        n_c2.extend(std::iter::repeat_n(b'n', 120));

        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("m.bin"), &m_c1).expect("write m.bin c1");
            fs::write(root.join("d.bin"), &d_c1).expect("write d.bin c1");
            fs::write(root.join("r.bin"), &r_bytes).expect("write r.bin c1");
            fs::write(root.join("rc.bin"), &rc_c1).expect("write rc.bin c1");
            fs::write(root.join("c.bin"), &c_bytes).expect("write c.bin c1");
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
            "libra commit c1",
        );
        let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "c1"])
                .status
                .success()
        );
        let g_c1 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        for root in [lp, gp] {
            fs::write(root.join("n.bin"), &n_c2).expect("write n.bin c2");
            fs::write(root.join("m.bin"), &m_c2).expect("write m.bin c2");
            fs::remove_file(root.join("d.bin")).expect("rm d.bin");
            fs::remove_file(root.join("r.bin")).expect("rm r.bin");
            fs::write(root.join("r2.bin"), &r_bytes).expect("write r2.bin");
            fs::remove_file(root.join("rc.bin")).expect("rm rc.bin");
            fs::write(root.join("rc2.bin"), &rc_c2).expect("write rc2.bin");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
            "libra commit c2",
        );
        let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
            .trim()
            .to_string();
        assert!(diff_p6_git(gp, &["add", "-A"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "c2"])
                .status
                .success()
        );
        let g_c2 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();

        let snap = diff_p5_readonly_snapshot(lp);
        let cases: &[(&str, Vec<&str>, Vec<&str>)] = &[
            (
                "AC1 added bin",
                vec!["diff", "--stat", &l_c1, &l_c2, "--", "n.bin"],
                vec!["diff", "--stat", &g_c1, &g_c2, "--", "n.bin"],
            ),
            (
                "AC2 modified bin",
                vec!["diff", "--stat", &l_c1, &l_c2, "--", "m.bin"],
                vec!["diff", "--stat", &g_c1, &g_c2, "--", "m.bin"],
            ),
            (
                "AC3 deleted bin",
                vec!["diff", "--stat", &l_c1, &l_c2, "--", "d.bin"],
                vec!["diff", "--stat", &g_c1, &g_c2, "--", "d.bin"],
            ),
            (
                "AC4 exact rename bin",
                vec![
                    "diff", "--stat", "-M", &l_c1, &l_c2, "--", "r.bin", "r2.bin",
                ],
                vec![
                    "diff", "--stat", "-M", &g_c1, &g_c2, "--", "r.bin", "r2.bin",
                ],
            ),
            (
                "AC5 modified rename bin",
                vec![
                    "diff", "--stat", "-M", &l_c1, &l_c2, "--", "rc.bin", "rc2.bin",
                ],
                vec![
                    "diff", "--stat", "-M", &g_c1, &g_c2, "--", "rc.bin", "rc2.bin",
                ],
            ),
            (
                "AC6 shortstat binary",
                vec!["diff", "--shortstat", &l_c1, &l_c2],
                vec!["diff", "--shortstat", &g_c1, &g_c2],
            ),
        ];
        for (label, l_args, g_args) in cases {
            let l_out = diff_p5_run_clean_env(l_args, lp);
            let g_out = diff_p6_git(gp, g_args);
            assert_cli_success(&l_out, label);
            assert!(
                g_out.status.success(),
                "git failed for {label}: {}",
                String::from_utf8_lossy(&g_out.stderr)
            );
            assert!(l_out.stderr.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
                "DIFF-26 {label} must match Git byte-for-byte"
            );
        }

        // AC7: `-a`/`--text` counts lines as text without marking `Bin`.
        // Note: Upstream Git's `builtin_diffstat` (`diff.c:4192`) does not check
        // `o->flags.text` (only `builtin_diff` at `diff.c:3943` does), so real
        // `git diff --stat -a` still prints `Bin`. Libra honors AC7 & its `-a`
        // contract consistently across patch/stat/numstat/JSON.
        for flag in ["-a", "--text"] {
            let l_out =
                diff_p5_run_clean_env(&["diff", "--stat", flag, &l_c1, &l_c2, "--", "m.bin"], lp);
            assert_cli_success(&l_out, &format!("DIFF-26 AC7 {flag}"));
            assert!(l_out.stderr.is_empty());
            let stdout = String::from_utf8_lossy(&l_out.stdout);
            assert!(
                !stdout.contains("Bin"),
                "DIFF-26 AC7 {flag} must not contain Bin: {stdout:?}"
            );
            assert_eq!(
                stdout, " m.bin | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n",
                "DIFF-26 AC7 {flag} must report text line counts"
            );
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC8: upstream t4006-diff-mode.sh:50 (chmod on text + binary file).
    #[cfg(unix)]
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("rezrov"), "frotz\n").expect("write rezrov");
            diff_p6_chmod(&root.join("rezrov"), 0o755);
        }
        assert_cli_success(
            &run_libra_command(&["add", "rezrov"], lp),
            "libra add rezrov",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "one", "--no-verify"], lp),
            "libra commit one",
        );
        assert!(diff_p6_git(gp, &["add", "rezrov"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "one"])
                .status
                .success()
        );

        let bin_data: &[u8] = &[0, 1, 2, 3, 4, 5, 6];
        for root in [lp, gp] {
            fs::write(root.join("binbin"), bin_data).expect("write binbin");
            diff_p6_chmod(&root.join("binbin"), 0o644);
        }
        assert_cli_success(
            &run_libra_command(&["add", "binbin"], lp),
            "libra add binbin",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "two", "--no-verify"], lp),
            "libra commit two",
        );
        assert!(diff_p6_git(gp, &["add", "binbin"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "two"])
                .status
                .success()
        );

        for root in [lp, gp] {
            diff_p6_chmod(&root.join("rezrov"), 0o644);
            diff_p6_chmod(&root.join("binbin"), 0o755);
        }
        let snap = diff_p5_readonly_snapshot(lp);
        let l_out = diff_p5_run_clean_env(&["diff", "HEAD", "--stat"], lp);
        let g_out = diff_p6_git(gp, &["diff", "HEAD", "--stat"]);
        assert_cli_success(&l_out, "DIFF-26 AC8");
        assert!(g_out.status.success());
        assert!(l_out.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-26 AC8 must match Git t4006:50 byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-27 (V1 / AC1–AC3; #832): `--stat` renders `<path> | Unmerged` and
/// `0 files changed` for unmerged entries in both `--cached --stat` (`t4046:90`)
/// and worktree `diff --stat`, and restores normal counts once resolved & staged.
#[test]
fn stat_includes_unmerged_entries() {
    // AC1 & AC2: replicate upstream t4046-diff-unmerged.sh setup verbatim.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let hash_for = |is_libra: bool, i: u8| -> String {
            let input = format!("{i}\n");
            let out = if is_libra {
                diff_p5_run_clean_env_with_stdin(&["hash-object", "--stdin"], lp, input.as_bytes())
            } else {
                diff_p6_git_with_stdin(gp, &["hash-object", "--stdin"], input.as_bytes())
            };
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        for is_libra in [true, false] {
            let b1 = hash_for(is_libra, 1);
            let b2 = hash_for(is_libra, 2);
            let b3 = hash_for(is_libra, 3);
            let mut index_info = String::new();
            for b in ['o', 'x'] {
                for o in ['o', 'x'] {
                    for t in ['o', 'x'] {
                        let path = format!("{b}{o}{t}");
                        if path == "ooo" {
                            continue;
                        }
                        if b == 'x' {
                            index_info.push_str(&format!("100644 {b1} 1\t{path}\n"));
                        }
                        if o == 'x' {
                            index_info.push_str(&format!("100644 {b2} 2\t{path}\n"));
                        }
                        if t == 'x' {
                            index_info.push_str(&format!("100644 {b3} 3\t{path}\n"));
                        }
                    }
                }
            }
            let out = if is_libra {
                diff_p5_run_clean_env_with_stdin(
                    &["update-index", "--index-info"],
                    lp,
                    index_info.as_bytes(),
                )
            } else {
                diff_p6_git_with_stdin(gp, &["update-index", "--index-info"], index_info.as_bytes())
            };
            assert!(
                out.status.success(),
                "update-index failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let snap = diff_p5_readonly_snapshot(lp);
        // AC1: exact t4046:90 (`hash-object --stdin` without `-w`, no stage blobs in ODB).
        let l_ac1 = diff_p5_run_clean_env(&["diff", "--cached", "--stat"], lp);
        let g_ac1 = diff_p6_git(gp, &["diff", "--cached", "--stat"]);
        assert_cli_success(&l_ac1, "DIFF-27 AC1 --cached --stat");
        assert!(
            g_ac1.status.success(),
            "git AC1 failed: {}",
            String::from_utf8_lossy(&g_ac1.stderr)
        );
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-27 AC1 --cached --stat must match Git t4046:90 byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);

        // AC2: worktree `diff --stat` on the same 7-path unmerged index.
        // Write the stage blobs (`hash-object -w`) and stage-2 worktree files
        // so Git's `run_diff_files` stage-2 check does not die on missing ODB
        // objects, then verify both Git and Libra emit only `| Unmerged` + `0 files changed`.
        for is_libra in [true, false] {
            for i in [1u8, 2, 3] {
                let input = format!("{i}\n");
                let out = if is_libra {
                    diff_p5_run_clean_env_with_stdin(
                        &["hash-object", "-w", "--stdin"],
                        lp,
                        input.as_bytes(),
                    )
                } else {
                    diff_p6_git_with_stdin(gp, &["hash-object", "-w", "--stdin"], input.as_bytes())
                };
                assert!(out.status.success());
            }
        }
        for root in [lp, gp] {
            for path in ["oxo", "oxx", "xxo", "xxx"] {
                fs::write(root.join(path), "2\n").expect("write stage-2 worktree file");
            }
        }
        let snap2 = diff_p5_readonly_snapshot(lp);
        let l_ac2 = diff_p5_run_clean_env(&["diff", "--stat"], lp);
        let g_ac2 = diff_p6_git(gp, &["diff", "--stat"]);
        assert_cli_success(&l_ac2, "DIFF-27 AC2 worktree --stat");
        assert!(
            g_ac2.status.success(),
            "git AC2 failed: {}",
            String::from_utf8_lossy(&g_ac2.stderr)
        );
        assert!(l_ac2.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "DIFF-27 AC2 worktree --stat must match Git byte-for-byte"
        );
        assert!(
            String::from_utf8_lossy(&l_ac2.stdout).ends_with(" 0 files changed\n"),
            "DIFF-27 AC2 must not inflate file counts: {}",
            String::from_utf8_lossy(&l_ac2.stdout)
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap2);
    }

    // AC3 (subcase R): resolve unmerged conflict and stage -> normal --cached --stat.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("conflict.txt"), "base\n").expect("write base");
        }
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], lp),
            "libra add base",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
            "libra commit base",
        );
        assert!(diff_p6_git(gp, &["add", "conflict.txt"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "base"])
                .status
                .success()
        );

        // Plant stages 1/2/3 on conflict.txt, confirm Unmerged, then resolve + add.
        for is_libra in [true, false] {
            let hash_blob = |data: &[u8]| -> String {
                let out = if is_libra {
                    diff_p5_run_clean_env_with_stdin(&["hash-object", "-w", "--stdin"], lp, data)
                } else {
                    diff_p6_git_with_stdin(gp, &["hash-object", "-w", "--stdin"], data)
                };
                assert!(out.status.success());
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            let h1 = hash_blob(b"base\n");
            let h2 = hash_blob(b"ours\n");
            let h3 = hash_blob(b"theirs\n");
            let info = format!(
                "0 0000000000000000000000000000000000000000\tconflict.txt\n\
                 100644 {h1} 1\tconflict.txt\n\
                 100644 {h2} 2\tconflict.txt\n\
                 100644 {h3} 3\tconflict.txt\n"
            );
            let out = if is_libra {
                diff_p5_run_clean_env_with_stdin(
                    &["update-index", "--index-info"],
                    lp,
                    info.as_bytes(),
                )
            } else {
                diff_p6_git_with_stdin(gp, &["update-index", "--index-info"], info.as_bytes())
            };
            assert!(out.status.success());
        }
        let l_pre = diff_p5_run_clean_env(&["diff", "--cached", "--stat"], lp);
        assert!(String::from_utf8_lossy(&l_pre.stdout).contains("conflict.txt | Unmerged"));

        for root in [lp, gp] {
            fs::write(root.join("conflict.txt"), "base\nresolved\n").expect("write resolved");
        }
        assert_cli_success(
            &run_libra_command(&["add", "conflict.txt"], lp),
            "libra add resolved",
        );
        assert!(diff_p6_git(gp, &["add", "conflict.txt"]).status.success());

        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac3 = diff_p5_run_clean_env(&["diff", "--cached", "--stat"], lp);
        let g_ac3 = diff_p6_git(gp, &["diff", "--cached", "--stat"]);
        assert_cli_success(&l_ac3, "DIFF-27 AC3");
        assert!(g_ac3.status.success());
        assert!(l_ac3.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-27 AC3 must match Git byte-for-byte after resolving conflict"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-28 (V1 / AC1–AC5; #835): `--stat-count=<N>` caps displayed files and
/// appends ` ...` when omitted files remain, leaves all files when `N >= len`
/// or `N == 0`, keeps full summary totals, and matches upstream `t4049:17`.
#[test]
fn stat_count_limits_displayed_files() {
    // AC1-AC4: 3 modified files `a`, `b`, `c`.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            for f in ["a", "b", "c"] {
                fs::write(root.join(f), "1\n").expect("write f");
            }
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
            "libra commit",
        );
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "init"])
                .status
                .success()
        );

        for root in [lp, gp] {
            for f in ["a", "b", "c"] {
                fs::write(root.join(f), "2\n").expect("modify f");
            }
        }
        let snap = diff_p5_readonly_snapshot(lp);
        for (label, flag) in [
            ("AC1 count=2", "--stat-count=2"),
            ("AC2 count=3", "--stat-count=3"),
            ("AC3 count=5", "--stat-count=5"),
            ("AC4 count=0", "--stat-count=0"),
        ] {
            let l_out = diff_p5_run_clean_env(&["diff", "--stat", flag], lp);
            let g_out = diff_p6_git(gp, &["diff", "--stat", flag]);
            assert_cli_success(&l_out, label);
            assert!(g_out.status.success());
            assert!(l_out.stderr.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
                "DIFF-28 {label} must match Git byte-for-byte"
            );
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC5: upstream t4049-diff-stat-count.sh:17 (mode-only changes + content edits).
    #[cfg(unix)]
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            for f in ["a", "b", "c", "d"] {
                fs::write(root.join(f), "").expect("write empty");
                diff_p6_chmod(&root.join(f), 0o644);
            }
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], lp),
            "libra commit",
        );
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "initial"])
                .status
                .success()
        );

        for root in [lp, gp] {
            diff_p6_chmod(&root.join("b"), 0o755);
            diff_p6_chmod(&root.join("d"), 0o755);
            fs::write(root.join("a"), "a\n").expect("write a");
            fs::write(root.join("c"), "c\n").expect("write c");
        }
        let snap = diff_p5_readonly_snapshot(lp);
        let l_out = diff_p5_run_clean_env(&["diff", "--stat", "--stat-count=2", "HEAD"], lp);
        let g_out = diff_p6_git(gp, &["diff", "--stat", "--stat-count=2", "HEAD"]);
        assert_cli_success(&l_out, "DIFF-28 AC5");
        assert!(g_out.status.success());
        assert!(l_out.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-28 AC5 must match Git t4049:17 byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-29 (V1 / AC1–AC4; #836): `--stat-name-width=<N>` is implemented (no
/// longer `LBR-UNSUPPORTED-001`), left-truncates long paths with `...`, handles
/// multi-byte UTF-8 display widths (`t4073`), and appears in `libra diff --help`.
#[test]
fn stat_name_width_truncates_long_paths() {
    // AC1: long ASCII path + short path with `--stat-name-width=15`.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let long_rel = "aaaaaaaa/bbbbbbbb/cccccccc.txt";
        for root in [lp, gp] {
            fs::create_dir_all(root.join("aaaaaaaa/bbbbbbbb")).expect("mkdir");
            fs::write(root.join(long_rel), "1\n").expect("write long");
            fs::write(root.join("x.txt"), "1\n").expect("write x");
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
            "libra commit",
        );
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "init"])
                .status
                .success()
        );

        for root in [lp, gp] {
            fs::write(root.join(long_rel), "2\n").expect("modify long");
            fs::write(root.join("x.txt"), "2\n").expect("modify x");
        }
        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p5_run_clean_env(&["diff", "--stat", "--stat-name-width=15"], lp);
        let g_ac1 = diff_p6_git(gp, &["diff", "--stat", "--stat-name-width=15"]);
        assert_cli_success(&l_ac1, "DIFF-29 AC1");
        assert!(g_ac1.status.success());
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-29 AC1 must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC2 & AC3: upstream t4073-diff-stat-name-width.sh UTF-8 display widths.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.quotepath", "false"], lp),
            "libra quotepath",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    "Initial commit",
                    "--allow-empty",
                    "--no-verify",
                ],
                lp,
            ),
            "libra empty commit",
        );
        assert!(
            diff_p6_git(gp, &["config", "core.quotepath", "off"])
                .status
                .success()
        );
        assert!(
            diff_p6_git(
                gp,
                &["commit", "-q", "-m", "Initial commit", "--allow-empty"]
            )
            .status
            .success()
        );

        for root in [lp, gp] {
            fs::create_dir_all(root.join("d你好")).expect("mkdir utf8");
            fs::write(root.join("d你好/f再见"), "").expect("write utf8");
        }
        assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add utf8");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "Added files", "--no-verify"], lp),
            "libra commit utf8",
        );
        assert!(diff_p6_git(gp, &["add", "."]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "Added files"])
                .status
                .success()
        );

        // Git fixed UTF-8 display-width truncation of --stat-name-width in
        // f85b49f3d4af and covered it with t4073 in 04f5d95ef771 (first
        // released in Git 2.54.0). Older host Git binaries still emit the
        // pre-fix output (` .../f再见` at width 8), so compare against the live
        // oracle only when the host has the fixed behavior.
        let version_out = diff_p6_git(gp, &["--version"]);
        assert!(
            version_out.status.success(),
            "git --version failed: {}",
            String::from_utf8_lossy(&version_out.stderr)
        );
        let version_text = String::from_utf8_lossy(&version_out.stdout);
        let version = version_text
            .split_whitespace()
            .nth(2)
            .expect("git --version must include a version number");
        let mut version_parts = version.split('.');
        let git_major = version_parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .expect("git --version major must be numeric");
        let git_minor = version_parts
            .next()
            .and_then(|part| part.parse::<u32>().ok())
            .expect("git --version minor must be numeric");
        let live_git_has_t4073_fix = (git_major, git_minor) >= (2, 54);

        let snap = diff_p5_readonly_snapshot(lp);
        for width in [12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1] {
            let flag = format!("--stat-name-width={width}");
            let l_out = diff_p5_run_clean_env(&["diff", "HEAD~1", "HEAD", "--stat", &flag], lp);
            let g_out = diff_p6_git(gp, &["diff", "HEAD~1", "HEAD", "--stat", &flag]);
            assert_cli_success(&l_out, &flag);
            assert!(g_out.status.success());
            assert!(l_out.stderr.is_empty());
            let expected_line = match width {
                12 | 11 => " d你好/f再见 | 0\n",
                10 => " .../f再见  | 0\n",
                9 => " .../f再见 | 0\n",
                8 => " ...f再见 | 0\n",
                7 => " ...再见 | 0\n",
                6 => " ...见  | 0\n",
                5 => " ...见 | 0\n",
                4 => " ...  | 0\n",
                1..=3 => " ... | 0\n",
                _ => unreachable!("width table is exhaustive"),
            };
            let expected =
                format!("{expected_line} 1 file changed, 0 insertions(+), 0 deletions(-)\n");
            assert_eq!(
                l_out.stdout,
                expected.as_bytes(),
                "DIFF-29 t4073 width={width} must match the normative upstream output"
            );
            if live_git_has_t4073_fix {
                assert_eq!(
                    l_out.stdout, g_out.stdout,
                    "DIFF-29 t4073 width={width} must match Git >= 2.54 byte-for-byte"
                );
            }
            if width >= 11 {
                assert!(String::from_utf8_lossy(&l_out.stdout).contains("d你好/f再见 |"));
            }
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC4: `libra diff --help` mentions `--stat-name-width`.
    let repo = tempdir().expect("help tempdir");
    let help = diff_p5_run_clean_env(&["diff", "--help"], repo.path());
    assert_cli_success(&help, "DIFF-29 AC4 --help");
    assert!(
        String::from_utf8_lossy(&help.stdout).contains("--stat-name-width"),
        "libra diff --help must list --stat-name-width"
    );
}

/// DIFF-30 (V1 / AC1–AC2; #846): default `noncumulative` `--dirstat` rolls
/// sibling subdirs below the 3% threshold into their parent directory, while
/// `cumulative` adds child percentages into ancestors.
#[test]
fn dirstat_rollup_respects_threshold_and_cumulative() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let write_lines = |root: &Path, rel: &str, line: &str, count: usize| {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&full, line.repeat(count)).expect("write lines");
    };

    for root in [lp, gp] {
        write_lines(root, "a/b/x.txt", "old-line\n", 48);
        write_lines(root, "a/c/y.txt", "old-line\n", 2);
        write_lines(root, "a/d/z.txt", "old-line\n", 2);
        write_lines(root, "e/w.txt", "old-line\n", 48);
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    let l_c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    assert!(diff_p6_git(gp, &["add", "."]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    let g_c1 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    for root in [lp, gp] {
        write_lines(root, "a/b/x.txt", "new-line\n", 48);
        write_lines(root, "a/c/y.txt", "new-line\n", 2);
        write_lines(root, "a/d/z.txt", "new-line\n", 2);
        write_lines(root, "e/w.txt", "new-line\n", 48);
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    assert!(diff_p6_git(gp, &["add", "."]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    let g_c2 = String::from_utf8_lossy(&diff_p6_git(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let snap = diff_p5_readonly_snapshot(lp);
    // AC1: noncumulative rollup.
    let l_ac1 = diff_p5_run_clean_env(&["diff", "--dirstat", &l_c1, &l_c2], lp);
    let g_ac1 = diff_p6_git(gp, &["diff", "--dirstat", &g_c1, &g_c2]);
    assert_cli_success(&l_ac1, "DIFF-30 AC1");
    assert!(g_ac1.status.success());
    assert!(l_ac1.stderr.is_empty());
    let l_ac1_str = String::from_utf8_lossy(&l_ac1.stdout);
    assert_eq!(
        l_ac1_str,
        String::from_utf8_lossy(&g_ac1.stdout),
        "DIFF-30 AC1 must match Git byte-for-byte"
    );
    assert!(l_ac1_str.contains("a/b/") && l_ac1_str.contains("a/") && l_ac1_str.contains("e/"));
    assert!(!l_ac1_str.contains("a/c/") && !l_ac1_str.contains("a/d/"));

    // AC2: cumulative.
    let l_ac2 = diff_p5_run_clean_env(&["diff", "--dirstat=cumulative", &l_c1, &l_c2], lp);
    let g_ac2 = diff_p6_git(gp, &["diff", "--dirstat=cumulative", &g_c1, &g_c2]);
    assert_cli_success(&l_ac2, "DIFF-30 AC2");
    assert!(g_ac2.status.success());
    assert!(l_ac2.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac2.stdout),
        String::from_utf8_lossy(&g_ac2.stdout),
        "DIFF-30 AC2 must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-30 (V2 / AC3; #846): upstream `t4047-diff-dirstat.sh:337`
/// (`vanilla --dirstat`) outputs the exact 9 leaf directories at 10.8% without
/// spurious `changed/` or `rearranged/` lines.
#[test]
fn dirstat_noncumulative_rolls_low_children_into_parent() {
    let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap = diff_p5_readonly_snapshot(lp);

    let l_out = diff_p5_run_clean_env(&["diff", "--dirstat", "HEAD^..HEAD"], lp);
    let g_out = diff_p6_git(gp, &["diff", "--dirstat", "HEAD^..HEAD"]);
    assert_cli_success(&l_out, "DIFF-30 AC3");
    assert!(g_out.status.success());
    assert!(l_out.stderr.is_empty());
    let l_text = String::from_utf8_lossy(&l_out.stdout);
    let g_text = String::from_utf8_lossy(&g_out.stdout);
    assert_eq!(
        l_text, g_text,
        "DIFF-30 AC3 vanilla --dirstat must match Git t4047:337 byte-for-byte"
    );
    assert_eq!(l_text.lines().count(), 9);
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-31 (V1 / AC1–AC5; #847): short `-X<param>` accepts glued parameters
/// (`-Xchanges,10`, `-Xcumulative`, `-Xchanges,noncumulative,3` per `t4047:364`),
/// bare `-X` does not swallow a following revision or pathspec, and
/// `--dirstat=<param>` keeps working.
#[test]
fn dirstat_short_x_attached_params() {
    let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap = diff_p5_readonly_snapshot(lp);

    let cases: &[(&str, Vec<&str>)] = &[
        (
            "AC1 -Xchanges,10",
            vec!["diff", "-Xchanges,10", "HEAD^..HEAD"],
        ),
        (
            "AC2 -Xcumulative",
            vec!["diff", "-Xcumulative", "HEAD^..HEAD"],
        ),
        (
            "AC3 bare -X with rev and pathspec",
            vec!["diff", "-X", "HEAD^..HEAD", "--", "dst"],
        ),
        (
            "AC4 --dirstat=files,5",
            vec!["diff", "--dirstat=files,5", "HEAD^..HEAD"],
        ),
        (
            "AC5 -Xchanges,noncumulative,3 (t4047:364)",
            vec!["diff", "-Xchanges,noncumulative,3", "HEAD^..HEAD"],
        ),
    ];

    for (label, args) in cases {
        let l_out = diff_p5_run_clean_env(args, lp);
        let g_out = diff_p6_git(gp, args);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success());
        assert!(l_out.stderr.is_empty());
        let l_text = String::from_utf8_lossy(&l_out.stdout);
        let g_text = String::from_utf8_lossy(&g_out.stdout);
        assert_eq!(
            l_text, g_text,
            "DIFF-31 {label} must match Git byte-for-byte"
        );
        if label.starts_with("AC3") {
            assert!(!l_text.is_empty());
            assert!(l_text.lines().all(|line| line.contains(" dst/")));
        }
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-32 (V1 / AC1–AC5; #816): `libra diff --check --exit-code` exits 0 when
/// clean, 1 for clean differences, and 3 with Git-identical warning + offending
/// `+` line stdout for whitespace errors (`t4015-diff-whitespace.sh:668`).
#[test]
fn check_exit_code_and_output_match_git() {
    // AC1-AC4: F32 worktree clean (N), clean diff (L), whitespace error (W).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("f"), "a\n").expect("write f");
        }
        assert_cli_success(&run_libra_command(&["add", "f"], lp), "libra add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
            "libra commit f",
        );
        assert!(diff_p6_git(gp, &["add", "f"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "init"])
                .status
                .success()
        );

        // AC1 (subcase N): no changes -> exit 0, empty stdout.
        let snap_n = diff_p5_readonly_snapshot(lp);
        let l_n = diff_p5_run_clean_env(&["diff", "--check", "--exit-code"], lp);
        let g_n = diff_p6_git(gp, &["diff", "--check", "--exit-code"]);
        assert_eq!(l_n.status.code(), Some(0));
        assert_eq!(g_n.status.code(), Some(0));
        assert!(l_n.stdout.is_empty());
        assert!(l_n.stderr.is_empty());
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_n);

        // AC2 (subcase L): clean modification -> exit 1, empty stdout.
        for root in [lp, gp] {
            fs::write(root.join("f"), "b\n").expect("write f L");
        }
        let snap_l = diff_p5_readonly_snapshot(lp);
        let l_l = diff_p5_run_clean_env(&["diff", "--check", "--exit-code"], lp);
        let g_l = diff_p6_git(gp, &["diff", "--check", "--exit-code"]);
        assert_eq!(l_l.status.code(), Some(1));
        assert_eq!(g_l.status.code(), Some(1));
        assert!(l_l.stdout.is_empty());
        assert!(l_l.stderr.is_empty());

        // AC4 (subcase L): `--exit-code` without `--check` -> exit 1.
        let l_ec = diff_p5_run_clean_env(&["diff", "--exit-code"], lp);
        let g_ec = diff_p6_git(gp, &["diff", "--exit-code"]);
        assert_eq!(l_ec.status.code(), Some(1));
        assert_eq!(g_ec.status.code(), Some(1));
        assert!(l_ec.stderr.is_empty());
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_l);

        // AC3 (subcase W): trailing whitespace -> exit 3, stdout matches Git verbatim.
        for root in [lp, gp] {
            fs::write(root.join("f"), "b \n").expect("write f W");
        }
        let snap_w = diff_p5_readonly_snapshot(lp);
        let l_w = diff_p5_run_clean_env(&["diff", "--check", "--exit-code"], lp);
        let g_w = diff_p6_git(gp, &["diff", "--check", "--exit-code"]);
        assert_eq!(l_w.status.code(), Some(3));
        assert_eq!(g_w.status.code(), Some(3));
        assert!(l_w.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_w.stdout),
            String::from_utf8_lossy(&g_w.stdout),
            "DIFF-32 AC3 stdout must match Git byte-for-byte"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_w.stdout),
            "f:1: trailing whitespace.\n+b \n"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap_w);
    }

    // AC5: upstream t4015-diff-whitespace.sh:668 (`--check and --exit-code are not exclusive`).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("x"), "foo();\n").expect("write x");
        }
        assert_cli_success(&run_libra_command(&["add", "x"], lp), "libra add x");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "snapshot", "--no-verify"], lp),
            "libra commit snapshot",
        );
        assert!(diff_p6_git(gp, &["add", "x"]).status.success());
        assert!(
            diff_p6_git(gp, &["commit", "-q", "-m", "snapshot"])
                .status
                .success()
        );

        let snap = diff_p5_readonly_snapshot(lp);
        let l_t4015 = diff_p5_run_clean_env(&["diff", "--check", "--exit-code"], lp);
        let g_t4015 = diff_p6_git(gp, &["diff", "--check", "--exit-code"]);
        assert_eq!(l_t4015.status.code(), g_t4015.status.code());
        assert_eq!(l_t4015.status.code(), Some(0));
        assert!(l_t4015.stdout.is_empty());
        assert!(l_t4015.stderr.is_empty());
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// Regression for Codex finding #9: combined unmerged diff (`diff --cc`) must
/// emit parent lines deleted from the worktree (`- `, ` -`, `--`) alongside
/// accurate `@@@` hunk header counts, matching Git.
#[test]
fn unmerged_combined_diff_emits_parent_deletions_matching_git() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let base = "top\nshared_del\nmid\nbot\n";
    let theirs = "top\nshared_del\ntheirs_only\nbot\n";
    let ours = "top\nshared_del\nours_only\nbot\n";

    // Base commit in both repos.
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), base).expect("write base");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], lp),
        "libra add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit base",
    );
    assert!(diff_p6_git(gp, &["add", "conflict.txt"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );

    // Side branch (`theirs`).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], lp),
        "libra switch side",
    );
    assert!(
        diff_p6_git(gp, &["switch", "-q", "-c", "side"])
            .status
            .success()
    );
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), theirs).expect("write theirs");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], lp),
        "libra add side",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], lp),
        "libra commit side",
    );
    assert!(diff_p6_git(gp, &["add", "conflict.txt"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "side"])
            .status
            .success()
    );

    // Main branch (`ours`).
    assert_cli_success(
        &run_libra_command(&["switch", "main"], lp),
        "libra switch main",
    );
    assert!(diff_p6_git(gp, &["switch", "-q", "main"]).status.success());
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), ours).expect("write ours");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], lp),
        "libra add main",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], lp),
        "libra commit main",
    );
    assert!(diff_p6_git(gp, &["add", "conflict.txt"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "main"])
            .status
            .success()
    );

    // Trigger content conflict in both repos.
    let l_merge = run_libra_command(&["merge", "side"], lp);
    assert!(!l_merge.status.success(), "libra merge must conflict");
    let g_merge = diff_p6_git(gp, &["merge", "side"]);
    assert!(!g_merge.status.success(), "git merge must conflict");

    // Case 1: delete shared_del (both), ours_only (ours), theirs_only (theirs), add resolved.
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), "top\nresolved\nbot\n").expect("write resolved");
    }
    let l_resolved = diff_p5_run_clean_env(&["diff"], lp);
    assert_cli_success(&l_resolved, "libra diff resolved conflict");
    let g_resolved = diff_p6_git(gp, &["diff"]);
    assert!(g_resolved.status.success());
    let l_resolved_out = String::from_utf8_lossy(&l_resolved.stdout);
    let g_resolved_out = String::from_utf8_lossy(&g_resolved.stdout);
    assert_eq!(
        l_resolved_out, g_resolved_out,
        "combined diff with deleted shared/ours/theirs lines must match Git byte-for-byte"
    );
    assert!(l_resolved_out.contains("@@@ -1,4 -1,4 +1,3 @@@\n"));
    assert!(l_resolved_out.contains("\n--shared_del\n- ours_only\n -theirs_only\n++resolved\n"));

    // Case 2: empty worktree deletes all lines from both parents.
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), "").expect("write empty worktree");
    }
    let l_empty = diff_p5_run_clean_env(&["diff"], lp);
    assert_cli_success(&l_empty, "libra diff empty worktree conflict");
    let g_empty = diff_p6_git(gp, &["diff"]);
    assert!(g_empty.status.success());
    let l_empty_out = String::from_utf8_lossy(&l_empty.stdout);
    let g_empty_out = String::from_utf8_lossy(&g_empty.stdout);
    assert_eq!(
        l_empty_out, g_empty_out,
        "combined diff with empty worktree must match Git byte-for-byte"
    );
    assert!(l_empty_out.contains("@@@ -1,4 -1,4 +1,0 @@@\n"));
    assert!(l_empty_out.contains("\n--top\n--shared_del\n- ours_only\n -theirs_only\n--bot\n"));

    // Case 3: keep ours_only while deleting shared_del and theirs_only.
    for root in [lp, gp] {
        fs::write(root.join("conflict.txt"), "top\nours_only\nbot\n").expect("write partial keep");
    }
    let l_partial = diff_p5_run_clean_env(&["diff"], lp);
    assert_cli_success(&l_partial, "libra diff partial keep conflict");
    let g_partial = diff_p6_git(gp, &["diff"]);
    assert!(g_partial.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_partial.stdout),
        String::from_utf8_lossy(&g_partial.stdout),
        "combined diff deleting shared_del + theirs_only while keeping ours_only must match Git"
    );
}

/// Regression for Codex finding #10: unmerged diff headers must quote/escape
/// control bytes such as ESC (`\x1b`) and newline (`\n`) so terminal escape
/// sequences cannot be injected when rendering patches or unmerged notices.
#[cfg(unix)]
#[test]
fn unmerged_diff_headers_quote_esc_and_newline_paths() {
    let repo = tempdir().expect("create unmerged quoting tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    let dangerous = "esc\x1b[31mred\nline.txt";
    let expected_quoted = "\"esc\\033[31mred\\nline.txt\"";
    let expected_a = "\"a/esc\\033[31mred\\nline.txt\"";
    let expected_b = "\"b/esc\\033[31mred\\nline.txt\"";

    fs::write(root.join(dangerous), "base\n").expect("write dangerous base");
    assert_cli_success(
        &run_libra_command(&["add", "--", dangerous], root),
        "add dangerous base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit dangerous base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch side",
    );
    fs::write(root.join(dangerous), "side\n").expect("write dangerous side");
    assert_cli_success(
        &run_libra_command(&["add", "--", dangerous], root),
        "add dangerous side",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], root),
        "commit dangerous side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    fs::write(root.join(dangerous), "main\n").expect("write dangerous main");
    assert_cli_success(
        &run_libra_command(&["add", "--", dangerous], root),
        "add dangerous main",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], root),
        "commit dangerous main",
    );

    let merge = run_libra_command(&["merge", "side"], root);
    assert!(!merge.status.success(), "merge must stop on conflict");

    // Combined diff header (`libra diff`) must escape ESC and newline.
    let diff = diff_p5_run_clean_env(&["diff"], root);
    assert_cli_success(&diff, "libra diff on dangerous unmerged path");
    assert!(
        !diff.stdout.contains(&0x1b),
        "libra diff stdout must never contain raw ESC bytes: {:?}",
        String::from_utf8_lossy(&diff.stdout)
    );
    let diff_text = String::from_utf8(diff.stdout).expect("diff stdout utf8");
    let lines: Vec<&str> = diff_text.lines().collect();
    assert!(
        lines.len() >= 4,
        "expected combined diff headers, got:\n{diff_text}"
    );
    assert_eq!(lines[0], format!("diff --cc {expected_quoted}"));
    assert!(
        lines[1].starts_with("index ") && lines[1].ends_with("..0000000"),
        "expected combined index line, got: {}",
        lines[1]
    );
    assert_eq!(lines[2], format!("--- {expected_a}"));
    assert_eq!(lines[3], format!("+++ {expected_b}"));

    // Unmerged notice (`libra diff --staged`) must also escape ESC and newline.
    let staged = diff_p5_run_clean_env(&["diff", "--staged"], root);
    assert_cli_success(&staged, "libra diff --staged on dangerous unmerged path");
    assert!(
        !staged.stdout.contains(&0x1b),
        "libra diff --staged stdout must never contain raw ESC bytes: {:?}",
        String::from_utf8_lossy(&staged.stdout)
    );
    let staged_text = String::from_utf8(staged.stdout).expect("staged diff stdout utf8");
    assert_eq!(staged_text, format!("* Unmerged path {expected_quoted}\n"));
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-32): `diff` core.fileMode `-c` override acceptance
// ---------------------------------------------------------------------------

#[test]
fn cfg32_diff_mode() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Invalid override fails closed before emitting diff output.
    let invalid = run_libra_command(&["-c", "core.fileMode=notabool", "diff"], root);
    assert!(
        !invalid.status.success(),
        "invalid core.fileMode must fail diff closed"
    );
    assert!(invalid.stdout.is_empty(), "failed diff must emit no stdout");
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let script = root.join("diff_mode.sh");
        std::fs::write(&script, "#!/bin/sh\necho diff\n").expect("write diff_mode.sh");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 644");
        assert_cli_success(
            &run_libra_command(&["add", "diff_mode.sh"], root),
            "add diff_mode.sh",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "track diff_mode", "--no-verify"], root),
            "commit diff_mode.sh",
        );

        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");

        // `-c core.fileMode=false` suppresses mode-only diff.
        let diff_false = run_libra_command(&["-c", "core.fileMode=false", "diff"], root);
        assert_cli_success(&diff_false, "-c core.fileMode=false diff");
        assert!(
            diff_false.stdout.is_empty(),
            "mode-only diff must be empty with -c core.fileMode=false, got: {}",
            String::from_utf8_lossy(&diff_false.stdout)
        );

        // Persisted `false` is overridden by `-c core.filemode=true`.
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
            "persist core.fileMode=false",
        );
        let diff_true = run_libra_command(&["-c", "core.filemode=true", "diff"], root);
        assert_cli_success(&diff_true, "-c core.filemode=true diff");
        let stdout = String::from_utf8_lossy(&diff_true.stdout);
        assert!(
            stdout.contains("old mode 100644") && stdout.contains("new mode 100755"),
            "expected mode diff with -c core.filemode=true, got:\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// plan-20261117-diff Phase 7 & 8 (DIFF-33 .. DIFF-48, DIFF-50)
// ---------------------------------------------------------------------------

fn diff_p7_run_libra(
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let home_dir = tempdir().expect("isolated libra home");
    let home = home_dir.path();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system.db"))
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .env_remove("LIBRA_ERROR_JSON")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run libra diff")
}

fn diff_p7_git(root: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env_remove("GIT_EXTERNAL_DIFF");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn git")
}

fn diff_p7_init_pair(lp: &Path, gp: &Path) {
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        diff_p7_git(gp, &["init", "-q", "-b", "main"], &[])
            .status
            .success()
    );
    assert!(
        diff_p7_git(gp, &["config", "user.name", "Tester"], &[])
            .status
            .success()
    );
    assert!(
        diff_p7_git(gp, &["config", "user.email", "tester@example.com"], &[])
            .status
            .success()
    );
}

fn diff_p7_commit_pair(lp: &Path, gp: &Path, msg: &str) {
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", msg, "--no-verify"], lp),
        "libra commit",
    );
    assert!(diff_p6_git(gp, &["add", "-A"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", msg])
            .status
            .success()
    );
}

fn diff_p7_strip_index_lines(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.contains("index "))
        .collect()
}

fn diff_p7_strip_index_and_file_headers(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| {
            let plain = strip_ansi_codes(line);
            !plain.starts_with("diff --git ")
                && !plain.starts_with("index ")
                && !plain.starts_with("--- ")
                && !plain.starts_with("+++ ")
        })
        .collect()
}

fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut bytes = input.as_bytes().iter().copied().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            bytes.next();
            for c in bytes.by_ref() {
                if (0x40..=0x7e).contains(&c) {
                    break;
                }
            }
        } else {
            out.push(b as char);
        }
    }
    out
}

/// DIFF-33 (V1 / AC1-AC4; #818): `diff --check` honors `core.whitespace`
/// `indent-with-non-tab` and `tabwidth=<n>` (both persisted config and `-c`
/// CLI override per #557) while retaining default `blank-at-eol`,
/// `space-before-tab`, and `blank-at-eof`.
#[test]
fn check_honors_core_whitespace_indent_with_non_tab() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(root.join("x"), "a\n").expect("write base x");
    }
    diff_p7_commit_pair(lp, gp, "init");

    // AC1: I8 (`        foo(); `) with core.whitespace=indent-with-non-tab.
    for root in [lp, gp] {
        fs::write(root.join("x"), "a\n        foo(); \n").expect("write I8");
    }
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "core.whitespace", "indent-with-non-tab"],
            lp,
        ),
        "set core.whitespace=indent-with-non-tab",
    );
    let snap = diff_p5_readonly_snapshot(lp);
    let l_ac1 = diff_p7_run_libra(&["diff", "--check"], lp, &[]);
    let g_ac1 = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "diff",
            "--check",
        ],
        &[],
    );
    let g_ctrl = diff_p7_git(gp, &["diff", "--check"], &[]);
    assert_ne!(
        g_ac1.stdout, g_ctrl.stdout,
        "fixture control: indent-with-non-tab must change Git --check output"
    );
    assert_eq!(l_ac1.status.code(), Some(2));
    assert_eq!(g_ac1.status.code(), Some(2));
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "DIFF-33 AC1 must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    // #557 `-c` override check: unset persisted key and pass via `-c`.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "core.whitespace"], lp),
        "unset core.whitespace",
    );
    let l_cli_c = diff_p7_run_libra(
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "diff",
            "--check",
        ],
        lp,
        &[],
    );
    assert_eq!(l_cli_c.status.code(), Some(2));
    assert!(l_cli_c.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_cli_c.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "DIFF-33 `-c core.whitespace=indent-with-non-tab` must match Git"
    );

    // AC2: I7 (7 spaces, below default tabwidth=8) -> clean exit 0.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "core.whitespace", "indent-with-non-tab"],
            lp,
        ),
        "re-set core.whitespace=indent-with-non-tab",
    );
    for root in [lp, gp] {
        fs::write(root.join("x"), "a\n       foo();\n").expect("write I7");
    }
    let l_ac2 = diff_p7_run_libra(&["diff", "--check"], lp, &[]);
    let g_ac2 = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "diff",
            "--check",
        ],
        &[],
    );
    assert_eq!(l_ac2.status.code(), Some(0));
    assert_eq!(g_ac2.status.code(), Some(0));
    assert!(l_ac2.stdout.is_empty());
    assert!(l_ac2.stderr.is_empty());

    // AC3: W4 (4 spaces) with tabwidth=4 -> exit 2 matching Git.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "core.whitespace",
                "indent-with-non-tab,tabwidth=4",
            ],
            lp,
        ),
        "set tabwidth=4",
    );
    for root in [lp, gp] {
        fs::write(root.join("x"), "a\n    foo();\n").expect("write W4");
    }
    let l_ac3 = diff_p7_run_libra(&["diff", "--check"], lp, &[]);
    let g_ac3 = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=indent-with-non-tab,tabwidth=4",
            "diff",
            "--check",
        ],
        &[],
    );
    assert_eq!(l_ac3.status.code(), Some(2));
    assert_eq!(g_ac3.status.code(), Some(2));
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac3.stdout),
        String::from_utf8_lossy(&g_ac3.stdout),
        "DIFF-33 AC3 tabwidth=4 must match Git"
    );

    // AC4: D (` \tbar();\n\n`) with indent-with-non-tab keeps space-before-tab and blank-at-eof.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "core.whitespace", "indent-with-non-tab"],
            lp,
        ),
        "set indent-with-non-tab for AC4",
    );
    for root in [lp, gp] {
        fs::write(root.join("x"), "a\n \tbar();\n\n").expect("write D");
    }
    let l_ac4 = diff_p7_run_libra(&["diff", "--check"], lp, &[]);
    let g_ac4 = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "diff",
            "--check",
        ],
        &[],
    );
    assert_eq!(l_ac4.status.code(), Some(2));
    assert_eq!(g_ac4.status.code(), Some(2));
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac4.stdout),
        String::from_utf8_lossy(&g_ac4.stdout),
        "DIFF-33 AC4 default rules must stay active"
    );
}

/// DIFF-34 (V1 / AC1-AC6; #819): `diff --check` honors `.gitattributes`
/// `conflict-marker-size=<n>` across both stages of upstream `t4017:124`.
#[test]
fn check_honors_conflict_marker_size_attribute() {
    // Stage 1 (AC1-AC3): 6-char `======` on `a`, 7-char `>>>>>>> boo` on `b`.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("a"), "1\n").expect("write a");
            fs::write(root.join("b"), "2\nbinary\n").expect("write b");
        }
        diff_p7_commit_pair(lp, gp, "side");

        for root in [lp, gp] {
            fs::write(root.join("a"), "1\n======\n").expect("append 6 =");
            fs::write(root.join("b"), "2\nbinary\n>>>>>>> boo\n").expect("append 7 >");
        }

        // AC1: 6 '=' is not a conflict marker.
        let snap1 = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p7_run_libra(&["diff", "--check", "a"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--check", "a"], &[]);
        assert_eq!(l_ac1.status.code(), Some(0));
        assert_eq!(g_ac1.status.code(), Some(0));
        assert!(l_ac1.stdout.is_empty());
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(diff_p5_readonly_snapshot(lp), snap1);

        // AC2: 7 '>' is reported on b.
        let l_ac2 = diff_p7_run_libra(&["diff", "--check", "b"], lp, &[]);
        let g_ac2 = diff_p7_git(gp, &["diff", "--check", "b"], &[]);
        assert_eq!(l_ac2.status.code(), Some(2));
        assert_eq!(g_ac2.status.code(), Some(2));
        assert!(l_ac2.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "DIFF-34 AC2 must match Git"
        );

        // AC3: conflict-marker-size=0 falls back to default 7.
        for root in [lp, gp] {
            fs::write(root.join(".gitattributes"), "b conflict-marker-size=0\n")
                .expect("write attrs 0");
        }
        let l_ac3 = diff_p7_run_libra(&["diff", "--check", "b"], lp, &[]);
        let g_ac3 = diff_p7_git(gp, &["diff", "--check", "b"], &[]);
        assert_eq!(l_ac3.status.code(), Some(2));
        assert_eq!(g_ac3.status.code(), Some(2));
        assert!(l_ac3.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-34 AC3 non-positive marker size must fall back to 7"
        );
    }

    // Stage 2 (AC4-AC6): 8-char markers on `a` and `b`.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("a"), "1\n").expect("write a");
            fs::write(root.join("b"), "2\nbinary\n").expect("write b");
        }
        diff_p7_commit_pair(lp, gp, "side");

        for root in [lp, gp] {
            fs::write(root.join("a"), "1\n========\n").expect("append 8 =");
            fs::write(root.join("b"), "2\nbinary\n>>>>>>>> boo\n").expect("append 8 >");
        }

        // AC4: no .gitattributes -> default size 7 ignores 8-char markers.
        let l_ac4 = diff_p7_run_libra(&["diff", "--check"], lp, &[]);
        let g_ac4 = diff_p7_git(gp, &["diff", "--check"], &[]);
        assert_eq!(l_ac4.status.code(), Some(0));
        assert_eq!(g_ac4.status.code(), Some(0));
        assert!(l_ac4.stdout.is_empty());
        assert!(l_ac4.stderr.is_empty());

        // AC5: b conflict-marker-size=8 reports b's 8-char marker.
        for root in [lp, gp] {
            fs::write(root.join(".gitattributes"), "b conflict-marker-size=8\n")
                .expect("write attrs 8");
        }
        let l_ac5 = diff_p7_run_libra(&["diff", "--check", "b"], lp, &[]);
        let g_ac5 = diff_p7_git(gp, &["diff", "--check", "b"], &[]);
        assert_eq!(l_ac5.status.code(), Some(2));
        assert_eq!(g_ac5.status.code(), Some(2));
        assert!(l_ac5.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac5.stdout),
            String::from_utf8_lossy(&g_ac5.stdout),
            "DIFF-34 AC5 must report 8-char marker on b"
        );

        // AC6: attribute only applies to b, so a remains clean.
        let l_ac6 = diff_p7_run_libra(&["diff", "--check", "a"], lp, &[]);
        let g_ac6 = diff_p7_git(gp, &["diff", "--check", "a"], &[]);
        assert_eq!(l_ac6.status.code(), Some(0));
        assert_eq!(g_ac6.status.code(), Some(0));
        assert!(l_ac6.stdout.is_empty());
        assert!(l_ac6.stderr.is_empty());
    }
}

/// DIFF-35 (V1 / AC1, AC3, AC6; #820): `.gitattributes` `-whitespace` disables
/// whitespace reporting in worktree `--check`, `--cached --check`, and upstream
/// `t4019-diff-wserror.sh:259` (`trailing empty lines (2)`).
#[test]
fn check_honors_gitattributes_minus_whitespace() {
    // AC1 & AC3: F35 fixture.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(
                root.join(".gitattributes"),
                "*.md -whitespace\ni.c whitespace=indent-with-non-tab\n",
            )
            .expect("write attrs");
            fs::write(root.join("a.md"), "x\n").expect("write a.md");
            fs::write(root.join("a.txt"), "x\n").expect("write a.txt");
            fs::write(root.join("i.c"), "x\n").expect("write i.c");
        }
        diff_p7_commit_pair(lp, gp, "init");

        for root in [lp, gp] {
            fs::write(root.join("a.md"), "x\ny  \n").expect("edit a.md");
            fs::write(root.join("a.txt"), "x\ny  \n").expect("edit a.txt");
        }

        // AC1: worktree diff --check ignores a.md, reports a.txt.
        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p7_run_libra(&["diff", "--check", "--", "a.md", "a.txt"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--check", "--", "a.md", "a.txt"], &[]);
        assert_eq!(l_ac1.status.code(), Some(2));
        assert_eq!(g_ac1.status.code(), Some(2));
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-35 AC1 must skip a.md and match Git"
        );
        assert!(!String::from_utf8_lossy(&l_ac1.stdout).contains("a.md"));
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);

        // AC3: staged diff --cached --check ignores a.md, reports a.txt.
        assert_cli_success(
            &run_libra_command(&["add", "a.md", "a.txt"], lp),
            "libra stage",
        );
        assert!(diff_p6_git(gp, &["add", "a.md", "a.txt"]).status.success());
        let l_ac3 = diff_p7_run_libra(
            &["diff", "--cached", "--check", "--", "a.md", "a.txt"],
            lp,
            &[],
        );
        let g_ac3 = diff_p7_git(
            gp,
            &["diff", "--cached", "--check", "--", "a.md", "a.txt"],
            &[],
        );
        assert_eq!(l_ac3.status.code(), Some(2));
        assert_eq!(g_ac3.status.code(), Some(2));
        assert!(l_ac3.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-35 AC3 --cached --check must match Git"
        );
    }

    // AC6: upstream t4019-diff-wserror.sh:259 (`trailing empty lines (2)`).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("F"), "a\n").expect("write F");
        }
        diff_p7_commit_pair(lp, gp, "init");

        for root in [lp, gp] {
            fs::write(root.join(".gitattributes"), "F -whitespace\n").expect("write F -ws");
            fs::write(root.join("F"), "a\n\n\n").expect("add trailing blanks");
        }
        let l_ac6 = diff_p7_run_libra(&["diff", "--check", "--", "F"], lp, &[]);
        let g_ac6 = diff_p7_git(gp, &["diff", "--check", "--", "F"], &[]);
        assert_eq!(l_ac6.status.code(), g_ac6.status.code());
        assert_eq!(l_ac6.status.code(), Some(0));
        assert!(l_ac6.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac6.stdout),
            String::from_utf8_lossy(&g_ac6.stdout),
            "DIFF-35 AC6 t4019:259 must match Git"
        );
    }
}

/// DIFF-35 (V2 / AC2; #820): `.gitattributes` `whitespace=indent-with-non-tab`
/// overrides `core.whitespace=-indent-with-non-tab` in both worktree and
/// `--cached` `--check`.
#[test]
fn check_whitespace_attribute_overrides_core_in_worktree_and_cached() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(
            root.join(".gitattributes"),
            "*.md -whitespace\ni.c whitespace=indent-with-non-tab\n",
        )
        .expect("write attrs");
        fs::write(root.join("i.c"), "x\n").expect("write i.c");
    }
    diff_p7_commit_pair(lp, gp, "init");

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "core.whitespace", "-indent-with-non-tab"],
            lp,
        ),
        "set core.whitespace=-indent-with-non-tab",
    );
    for root in [lp, gp] {
        fs::write(root.join("i.c"), "x\n        z();\n").expect("edit i.c");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    let l_wt = diff_p7_run_libra(&["diff", "--check", "--", "i.c"], lp, &[]);
    let g_wt = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=-indent-with-non-tab",
            "diff",
            "--check",
            "--",
            "i.c",
        ],
        &[],
    );
    assert_eq!(l_wt.status.code(), Some(2));
    assert_eq!(g_wt.status.code(), Some(2));
    assert!(l_wt.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_wt.stdout),
        String::from_utf8_lossy(&g_wt.stdout),
        "DIFF-35 AC2 worktree must match Git"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    assert_cli_success(&run_libra_command(&["add", "i.c"], lp), "stage i.c");
    assert!(diff_p6_git(gp, &["add", "i.c"]).status.success());
    let l_cached = diff_p7_run_libra(&["diff", "--cached", "--check", "--", "i.c"], lp, &[]);
    let g_cached = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=-indent-with-non-tab",
            "diff",
            "--cached",
            "--check",
            "--",
            "i.c",
        ],
        &[],
    );
    assert_eq!(l_cached.status.code(), Some(2));
    assert_eq!(g_cached.status.code(), Some(2));
    assert!(l_cached.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_cached.stdout),
        String::from_utf8_lossy(&g_cached.stdout),
        "DIFF-35 AC2 --cached must match Git"
    );
}

/// DIFF-35 (V3 / AC4-AC5; #820): `.gitattributes` `-whitespace` and
/// `whitespace=indent-with-non-tab` control ANSI whitespace error highlighting.
#[test]
fn whitespace_attribute_controls_color_highlight() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(
            root.join(".gitattributes"),
            "*.md -whitespace\ni.c whitespace=indent-with-non-tab\n",
        )
        .expect("write attrs");
        fs::write(root.join("a.md"), "x\n").expect("write a.md");
        fs::write(root.join("a.txt"), "x\n").expect("write a.txt");
        fs::write(root.join("i.c"), "x\n").expect("write i.c");
    }
    diff_p7_commit_pair(lp, gp, "init");

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "core.whitespace", "-indent-with-non-tab"],
            lp,
        ),
        "set core.whitespace=-indent-with-non-tab",
    );
    for root in [lp, gp] {
        fs::write(root.join("a.md"), "x\ny  \n").expect("edit a.md");
        fs::write(root.join("a.txt"), "x\ny  \n").expect("edit a.txt");
        fs::write(root.join("i.c"), "x\n        z();\n").expect("edit i.c");
    }

    // AC4: a.md skips highlight, a.txt highlights trailing spaces.
    let snap = diff_p5_readonly_snapshot(lp);
    let l_ac4 = diff_p7_run_libra(&["diff", "--color=always", "--", "a.md", "a.txt"], lp, &[]);
    let g_ac4 = diff_p7_git(gp, &["diff", "--color=always", "--", "a.md", "a.txt"], &[]);
    assert_cli_success(&l_ac4, "DIFF-35 AC4");
    assert!(g_ac4.status.success());
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac4.stdout),
        String::from_utf8_lossy(&g_ac4.stdout),
        "DIFF-35 AC4 color output must match Git byte-for-byte"
    );

    // AC5: i.c highlights 8-space indent despite core.whitespace=-indent-with-non-tab.
    let l_ac5 = diff_p7_run_libra(&["diff", "--color=always", "--", "i.c"], lp, &[]);
    let g_ac5 = diff_p7_git(
        gp,
        &[
            "-c",
            "core.whitespace=-indent-with-non-tab",
            "diff",
            "--color=always",
            "--",
            "i.c",
        ],
        &[],
    );
    assert_cli_success(&l_ac5, "DIFF-35 AC5");
    assert!(g_ac5.status.success());
    assert!(l_ac5.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac5.stdout),
        String::from_utf8_lossy(&g_ac5.stdout),
        "DIFF-35 AC5 color output must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-36 (V1 / AC1-AC3; #840): `--ws-error-highlight=all`, `none`, and
/// `default,old` match Git byte-for-byte on the `t4015:1166` fixture.
#[test]
fn ws_error_highlight_option() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(root.join("x"), "0. blank-at-eol \n1. blank-at-eol \n").expect("write x");
    }
    diff_p7_commit_pair(lp, gp, "init");

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.whitespace", "blank-at-eol"], lp),
        "libra config core.whitespace",
    );
    assert!(
        diff_p6_git(gp, &["config", "core.whitespace", "blank-at-eol"])
            .status
            .success()
    );
    for root in [lp, gp] {
        fs::write(
            root.join("x"),
            "0. blank-at-eol \n1. still-blank-at-eol \n2. and a new line \n3. and more",
        )
        .expect("edit x");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    for (label, mode) in [
        ("AC1 all", "--ws-error-highlight=all"),
        ("AC2 none", "--ws-error-highlight=none"),
        ("AC3 default,old", "--ws-error-highlight=default,old"),
    ] {
        let l_out = diff_p7_run_libra(&["diff", "--color=always", mode], lp, &[]);
        let g_out = diff_p7_git(gp, &["diff", "--color=always", mode], &[]);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success());
        assert!(l_out.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DIFF-36 {label} must match Git byte-for-byte"
        );
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-37 (V1 / AC1-AC4; #843): colored diff highlights trailing `\r` unless
/// `core.whitespace=cr-at-eol` is configured, respects `diff.color.whitespace`,
/// stays plain under `--color=never`, and resets before context CR (`t4019:276`).
#[test]
fn color_highlights_trailing_cr_whitespace() {
    // AC1-AC3: c.txt fixture.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("c.txt"), "a\r\nb\n").expect("write c.txt");
        }
        diff_p7_commit_pair(lp, gp, "init");

        assert_cli_success(
            &run_libra_command(
                &["config", "set", "diff.color.whitespace", "blue reverse"],
                lp,
            ),
            "libra diff.color.whitespace",
        );
        assert!(
            diff_p6_git(gp, &["config", "diff.color.whitespace", "blue reverse"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::write(root.join("c.txt"), "a\r\nb\nx\r\ny \n").expect("edit c.txt");
        }

        let snap = diff_p5_readonly_snapshot(lp);
        // AC1: default highlights trailing \r.
        let l_ac1 = diff_p7_run_libra(&["diff", "--color=always"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--color=always"], &[]);
        assert_cli_success(&l_ac1, "DIFF-37 AC1");
        assert!(g_ac1.status.success());
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-37 AC1 must match Git byte-for-byte"
        );

        // AC2: cr-at-eol suppresses CR highlight while keeping trailing-space highlight on `y `.
        let l_ac2 = diff_p7_run_libra(
            &["-c", "core.whitespace=cr-at-eol", "diff", "--color=always"],
            lp,
            &[],
        );
        let g_ac2 = diff_p7_git(
            gp,
            &["-c", "core.whitespace=cr-at-eol", "diff", "--color=always"],
            &[],
        );
        assert_ne!(
            g_ac1.stdout, g_ac2.stdout,
            "fixture control: cr-at-eol must change Git color output"
        );
        assert_cli_success(&l_ac2, "DIFF-37 AC2");
        assert!(g_ac2.status.success());
        assert!(l_ac2.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "DIFF-37 AC2 cr-at-eol must match Git byte-for-byte"
        );

        // AC3: --color=never emits no ANSI escape bytes.
        let l_ac3 = diff_p7_run_libra(&["diff", "--color=never"], lp, &[]);
        let g_ac3 = diff_p7_git(gp, &["diff", "--color=never"], &[]);
        assert_cli_success(&l_ac3, "DIFF-37 AC3");
        assert!(g_ac3.status.success());
        assert!(l_ac3.stderr.is_empty());
        assert!(!l_ac3.stdout.contains(&0x1b));
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-37 AC3 --color=never must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC4: upstream t4019-diff-wserror.sh:276 (staged G="AAA\r\n", worktree G="AAA\r\nBBB\r\n").
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "diff.color.whitespace", "blue reverse"],
                lp,
            ),
            "libra diff.color.whitespace AC4",
        );
        assert!(
            diff_p6_git(gp, &["config", "diff.color.whitespace", "blue reverse"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::write(root.join("G"), "AAA\r\n").expect("write G");
        }
        assert_cli_success(&run_libra_command(&["add", "G"], lp), "libra add G");
        assert!(diff_p6_git(gp, &["add", "G"]).status.success());
        for root in [lp, gp] {
            fs::write(root.join("G"), "AAA\r\nBBB\r\n").expect("append BBB");
        }

        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac4 = diff_p7_run_libra(&["diff", "--color=always", "G"], lp, &[]);
        let g_ac4 = diff_p7_git(gp, &["diff", "--color=always", "G"], &[]);
        assert_cli_success(&l_ac4, "DIFF-37 AC4");
        assert!(g_ac4.status.success());
        assert!(l_ac4.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac4.stdout),
            String::from_utf8_lossy(&g_ac4.stdout),
            "DIFF-37 AC4 t4019:276 must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DIFF-38 (V1 / AC1-AC3; #844): colored diff highlights new trailing blank
/// lines at EOF without `--check` (`t4019:288`), respects `-blank-at-eof`, and
/// does not highlight interior blank lines.
#[test]
fn color_highlights_new_trailing_blank_lines() {
    // AC1: upstream t4019-diff-wserror.sh:288.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("x"), "a\nb\n\n\n").expect("write x");
        }
        diff_p7_commit_pair(lp, gp, "init");
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "diff.color.whitespace", "blue reverse"],
                lp,
            ),
            "libra diff.color.whitespace",
        );
        assert!(
            diff_p6_git(gp, &["config", "diff.color.whitespace", "blue reverse"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::write(root.join("x"), "a\n\n\n\nc\n\n\n\n\n").expect("edit x");
        }

        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p7_run_libra(&["diff", "--color=always", "x"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--color=always", "x"], &[]);
        assert_cli_success(&l_ac1, "DIFF-38 AC1");
        assert!(g_ac1.status.success());
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-38 AC1 t4019:288 must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC2: subcase P with core.whitespace=-blank-at-eof.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("p"), "a\n").expect("write p");
        }
        diff_p7_commit_pair(lp, gp, "init");
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "diff.color.whitespace", "blue reverse"],
                lp,
            ),
            "libra diff.color.whitespace P",
        );
        assert!(
            diff_p6_git(gp, &["config", "diff.color.whitespace", "blue reverse"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::write(root.join("p"), "a\nb \n\n").expect("edit p");
        }

        let l_ac2 = diff_p7_run_libra(
            &[
                "-c",
                "core.whitespace=-blank-at-eof",
                "diff",
                "--color=always",
            ],
            lp,
            &[],
        );
        let g_ac2 = diff_p7_git(
            gp,
            &[
                "-c",
                "core.whitespace=-blank-at-eof",
                "diff",
                "--color=always",
            ],
            &[],
        );
        let g_ctrl = diff_p7_git(gp, &["diff", "--color=always"], &[]);
        assert_ne!(
            g_ac2.stdout, g_ctrl.stdout,
            "fixture control: -blank-at-eof must change Git output"
        );
        assert_cli_success(&l_ac2, "DIFF-38 AC2");
        assert!(g_ac2.status.success());
        assert!(l_ac2.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "DIFF-38 AC2 -blank-at-eof must match Git byte-for-byte"
        );
    }

    // AC3: subcase M (interior blank line is not highlighted).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("m"), "a\nb\n").expect("write m");
        }
        diff_p7_commit_pair(lp, gp, "init");
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "diff.color.whitespace", "blue reverse"],
                lp,
            ),
            "libra diff.color.whitespace M",
        );
        assert!(
            diff_p6_git(gp, &["config", "diff.color.whitespace", "blue reverse"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::write(root.join("m"), "a\n\nb\n").expect("edit m");
        }

        let l_ac3 = diff_p7_run_libra(&["diff", "--color=always"], lp, &[]);
        let g_ac3 = diff_p7_git(gp, &["diff", "--color=always"], &[]);
        assert_cli_success(&l_ac3, "DIFF-38 AC3");
        assert!(g_ac3.status.success());
        assert!(l_ac3.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-38 AC3 interior blank line must match Git byte-for-byte"
        );
    }
}

/// DIFF-39 (V1 / AC1-AC4; #841): `--color-moved=zebra` applies the 20-alnum
/// significance threshold, alternates adjacent blocks with `*Alternative`
/// colors from `color.diff.*`, and matches Git's BOLD headers and hunk ranges.
#[test]
fn color_moved_zebra_alternates_blocks_and_keeps_hunk_headers() {
    // AC1: subcase M (5-line significant moved function).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let block = concat!(
            "static int moved_function(int argument)\n",
            "{\n",
            "\tint local_value = argument * 2;\n",
            "\treturn local_value + 40;\n",
            "}\n",
        );
        let keeps = concat!(
            "int keep_1 = 1;\n",
            "int keep_2 = 2;\n",
            "int keep_3 = 3;\n",
            "int keep_4 = 4;\n",
            "int keep_5 = 5;\n",
            "int keep_6 = 6;\n",
            "int keep_7 = 7;\n",
            "int keep_8 = 8;\n",
        );
        for root in [lp, gp] {
            fs::write(root.join("m.c"), format!("{block}{keeps}")).expect("write m.c");
        }
        diff_p7_commit_pair(lp, gp, "init");
        for root in [lp, gp] {
            fs::write(root.join("m.c"), format!("{keeps}{block}")).expect("move block");
        }

        let snap = diff_p5_readonly_snapshot(lp);
        let l_ac1 = diff_p7_run_libra(&["diff", "--color=always", "--color-moved=zebra"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--color=always", "--color-moved=zebra"], &[]);
        assert_cli_success(&l_ac1, "DIFF-39 AC1");
        assert!(g_ac1.status.success());
        assert!(l_ac1.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac1.stdout),
            String::from_utf8_lossy(&g_ac1.stdout),
            "DIFF-39 AC1 must match Git byte-for-byte"
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC2: upstream t4015:1276 (`detect malicious moved code, inside file`) with adjacent blocks.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let before = concat!(
            "int a = 0;\n",
            "int b = 0;\n",
            "int c = 0;\n",
            "int foo(void) {\n",
            "\treturn 1234567890;\n",
            "}\n",
            "int bar(void) {\n",
            "\treturn 9876543210;\n",
            "}\n",
            "int d = 0;\n",
            "int e = 0;\n",
            "int f = 0;\n",
            "int g = 0;\n",
        );
        let after = concat!(
            "int a = 0;\n",
            "int b = 0;\n",
            "int c = 0;\n",
            "int d = 0;\n",
            "int e = 0;\n",
            "int f = 0;\n",
            "int g = 0;\n",
            "int bar(void) {\n",
            "\treturn 9876543210;\n",
            "}\n",
            "int foo(void) {\n",
            "\treturn 1234567890;\n",
            "}\n",
        );
        for root in [lp, gp] {
            fs::write(root.join("test.c"), before).expect("write test.c");
        }
        diff_p7_commit_pair(lp, gp, "init");
        for root in [lp, gp] {
            fs::write(root.join("test.c"), after).expect("edit test.c");
        }
        for (k, v) in [
            ("color.diff.oldMoved", "normal magenta"),
            ("color.diff.oldMovedAlternative", "normal blue"),
            ("color.diff.newMoved", "normal cyan"),
            ("color.diff.newMovedAlternative", "normal yellow"),
        ] {
            assert_cli_success(
                &run_libra_command(&["config", "set", k, v], lp),
                "libra set color slot",
            );
            assert!(diff_p6_git(gp, &["config", k, v]).status.success());
        }

        let l_ac2 = diff_p7_run_libra(
            &[
                "diff",
                "HEAD",
                "--no-renames",
                "--color-moved=zebra",
                "--color=always",
            ],
            lp,
            &[],
        );
        let g_ac2 = diff_p7_git(
            gp,
            &[
                "diff",
                "HEAD",
                "--no-renames",
                "--color-moved=zebra",
                "--color=always",
            ],
            &[],
        );
        assert_cli_success(&l_ac2, "DIFF-39 AC2");
        assert!(g_ac2.status.success());
        assert!(l_ac2.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac2.stdout),
            String::from_utf8_lossy(&g_ac2.stdout),
            "DIFF-39 AC2 adjacent zebra blocks must match Git byte-for-byte"
        );
    }

    // AC3: subcase S (single short moved line `x;` is NOT colored as moved under zebra).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("s.c"), "p1;\nx;\np2;\np3;\np4;\n").expect("write s.c");
        }
        diff_p7_commit_pair(lp, gp, "init");
        for root in [lp, gp] {
            fs::write(root.join("s.c"), "p1;\np2;\np3;\np4;\nx;\n").expect("edit s.c");
        }

        let l_ac3 = diff_p7_run_libra(&["diff", "--color=always", "--color-moved=zebra"], lp, &[]);
        let g_ac3 = diff_p7_git(gp, &["diff", "--color=always", "--color-moved=zebra"], &[]);
        let g_ctrl = diff_p7_git(gp, &["diff", "--color=always", "--color-moved=plain"], &[]);
        assert_ne!(
            g_ac3.stdout, g_ctrl.stdout,
            "fixture control: zebra must differ from plain on short moved line"
        );
        assert_cli_success(&l_ac3, "DIFF-39 AC3");
        assert!(g_ac3.status.success());
        assert!(l_ac3.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac3.stdout),
            String::from_utf8_lossy(&g_ac3.stdout),
            "DIFF-39 AC3 short moved line must match Git byte-for-byte"
        );
    }

    // AC4: upstream t4015:1220 (`detect moved code, complete file`).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        let content = concat!(
            "long line 1 for moved code detection\n",
            "long line 2 for moved code detection\n",
            "long line 3 for moved code detection\n",
        );
        for root in [lp, gp] {
            fs::write(root.join("text.txt"), content).expect("write text.txt");
        }
        diff_p7_commit_pair(lp, gp, "init");
        for root in [lp, gp] {
            fs::remove_file(root.join("text.txt")).expect("rm text.txt");
            fs::write(root.join("test2.txt"), content).expect("write test2.txt");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra stage move");
        assert!(diff_p6_git(gp, &["add", "-A"]).status.success());
        for (k, v) in [
            ("color.diff.oldMoved", "normal magenta"),
            ("color.diff.newMoved", "normal cyan"),
        ] {
            assert_cli_success(
                &run_libra_command(&["config", "set", k, v], lp),
                "libra set color slot AC4",
            );
            assert!(diff_p6_git(gp, &["config", k, v]).status.success());
        }

        let l_ac4 = diff_p7_run_libra(
            &[
                "diff",
                "HEAD",
                "--color-moved=zebra",
                "--color=always",
                "--no-renames",
            ],
            lp,
            &[],
        );
        let g_ac4 = diff_p7_git(
            gp,
            &[
                "diff",
                "HEAD",
                "--color-moved=zebra",
                "--color=always",
                "--no-renames",
            ],
            &[],
        );
        assert_cli_success(&l_ac4, "DIFF-39 AC4");
        assert!(g_ac4.status.success());
        assert!(l_ac4.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&l_ac4.stdout),
            String::from_utf8_lossy(&g_ac4.stdout),
            "DIFF-39 AC4 t4015:1220 must match Git byte-for-byte"
        );
    }
}

fn write_t4015_1573_fixture(root: &Path) {
    // Replicates upstream t4015-diff-whitespace.sh:1573
    // (`zebra alternate color is only used when necessary`).
    let old_txt = concat!(
        "\tfirst block line 1 with enough alnum\n",
        "\tfirst block line 2 with enough alnum\n",
        "\tsecond block line 1 with enough alnum\n",
        "\tsecond block line 2 with enough alnum\n",
        "context anchor 1\n",
        "context anchor 2\n",
        "context anchor 3\n",
        "context anchor 4\n",
        "\tthird block line 1 with enough alnum\n",
        "\tthird block line 2 with enough alnum\n",
    );
    let new_txt = concat!(
        "context anchor 1\n",
        "context anchor 2\n",
        "context anchor 3\n",
        "context anchor 4\n",
        "\t\tsecond block line 1 with enough alnum\n",
        "\t\tsecond block line 2 with enough alnum\n",
        "\t\tfirst block line 1 with enough alnum\n",
        "\t\tfirst block line 2 with enough alnum\n",
        "inserted separator line\n",
        "\t\tthird block line 1 with enough alnum\n",
        "\t\tthird block line 2 with enough alnum\n",
    );
    fs::write(root.join("old.txt"), old_txt).expect("write old.txt");
    fs::write(root.join("new.txt"), new_txt).expect("write new.txt");
}

/// DIFF-40 (V1 / AC1; #842): `--color-moved=zebra` +
/// `--color-moved-ws=allow-indentation-change` matches Git on the `t4015:1573`
/// fixture (with `index` and file header lines stripped per card AC1).
#[test]
fn color_moved_zebra_allow_indentation_change_t4015() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    write_t4015_1573_fixture(lp);
    write_t4015_1573_fixture(gp);

    let snap = diff_p5_readonly_snapshot(lp);
    let args = [
        "diff",
        "--no-index",
        "--color=always",
        "--color-moved=zebra",
        "--color-moved-ws=allow-indentation-change",
        "old.txt",
        "new.txt",
    ];
    let l_out = diff_p7_run_libra(&args, lp, &[]);
    let g_out = diff_p7_git(gp, &args, &[]);
    let g_ctrl = diff_p7_git(
        gp,
        &[
            "diff",
            "--no-index",
            "--color=always",
            "--color-moved=zebra",
            "old.txt",
            "new.txt",
        ],
        &[],
    );
    assert_ne!(
        diff_p7_strip_index_and_file_headers(&String::from_utf8_lossy(&g_out.stdout)),
        diff_p7_strip_index_and_file_headers(&String::from_utf8_lossy(&g_ctrl.stdout)),
        "fixture control: allow-indentation-change must change Git output"
    );
    assert_eq!(l_out.status.code(), Some(1));
    assert_eq!(g_out.status.code(), Some(1));
    assert!(l_out.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_and_file_headers(&String::from_utf8_lossy(&l_out.stdout)),
        diff_p7_strip_index_and_file_headers(&String::from_utf8_lossy(&g_out.stdout)),
        "DIFF-40 AC1 hunk/move colors must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-41 (V1 / AC1-AC2; #828): `--no-index` pairs a top-level file against a
/// directory's same-named child (`a.txt dir`) and properly splits a file that
/// turned into a directory (`t4053:111`: `D\td/sub` + `A\te/sub/file`).
#[test]
fn no_index_file_becomes_directory() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::write(root.join("a.txt"), "1\n").expect("write a.txt");
        fs::create_dir_all(root.join("dir")).expect("mkdir dir");
        fs::write(root.join("dir/a.txt"), "2\n").expect("write dir/a.txt");

        fs::create_dir_all(root.join("d")).expect("mkdir d");
        fs::write(root.join("d/sub"), "file\n").expect("write d/sub");
        fs::create_dir_all(root.join("e/sub")).expect("mkdir e/sub");
        fs::write(root.join("e/sub/file"), "inside\n").expect("write e/sub/file");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    // AC1: a.txt vs dir (dir/a.txt).
    let l_ac1 = diff_p7_run_libra(&["diff", "--no-index", "a.txt", "dir"], lp, &[]);
    let g_ac1 = diff_p7_git(gp, &["diff", "--no-index", "a.txt", "dir"], &[]);
    assert_eq!(l_ac1.status.code(), Some(1));
    assert_eq!(g_ac1.status.code(), Some(1));
    assert!(l_ac1.stderr.is_empty());
    let l_s1 = String::from_utf8_lossy(&l_ac1.stdout);
    let g_s1 = String::from_utf8_lossy(&g_ac1.stdout);
    let l_hunk = &l_s1[l_s1.find("@@").expect("libra hunk")..];
    let g_hunk = &g_s1[g_s1.find("@@").expect("git hunk")..];
    assert_eq!(l_hunk, g_hunk, "DIFF-41 AC1 hunk must match Git");

    // AC2: upstream t4053:111 (`turning a file into a directory`).
    let l_ac2 = diff_p7_run_libra(&["diff", "--no-index", "--name-status", "d", "e"], lp, &[]);
    let g_ac2 = diff_p7_git(gp, &["diff", "--no-index", "--name-status", "d", "e"], &[]);
    assert_eq!(l_ac2.status.code(), Some(1));
    assert_eq!(g_ac2.status.code(), Some(1));
    assert!(l_ac2.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac2.stdout),
        String::from_utf8_lossy(&g_ac2.stdout),
        "DIFF-41 AC2 t4053:111 must match Git byte-for-byte"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_ac2.stdout),
        "D\td/sub\nA\te/sub/file\n"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-42 (V1 / AC1-AC2; #829): `--no-index <dir-a> <dir-b> [--] <pathspec>...`
/// filters directory comparison (`t4053:362` and glob pathspecs).
#[test]
fn no_index_accepts_trailing_pathspec() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::create_dir_all(root.join("a")).expect("mkdir a");
        fs::create_dir_all(root.join("b")).expect("mkdir b");
        fs::write(root.join("a/1"), "one\n").expect("write a/1");
        fs::write(root.join("a/2"), "two\n").expect("write a/2");
        fs::write(root.join("b/2"), "two-diff\n").expect("write b/2");

        fs::create_dir_all(root.join("dir1")).expect("mkdir dir1");
        fs::create_dir_all(root.join("dir2")).expect("mkdir dir2");
        fs::write(root.join("dir1/x.rs"), "fn a() {}\n").expect("write dir1/x.rs");
        fs::write(root.join("dir1/y.txt"), "old\n").expect("write dir1/y.txt");
        fs::write(root.join("dir2/x.rs"), "fn b() {}\n").expect("write dir2/x.rs");
        fs::write(root.join("dir2/y.txt"), "new\n").expect("write dir2/y.txt");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    // AC1: upstream t4053:362.
    let l_ac1 = diff_p7_run_libra(
        &["diff", "--name-status", "--no-index", "a", "b", "1"],
        lp,
        &[],
    );
    let g_ac1 = diff_p7_git(
        gp,
        &["diff", "--name-status", "--no-index", "a", "b", "1"],
        &[],
    );
    assert_eq!(l_ac1.status.code(), Some(1));
    assert_eq!(g_ac1.status.code(), Some(1));
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "DIFF-42 AC1 t4053:362 must match Git byte-for-byte"
    );
    assert_eq!(String::from_utf8_lossy(&l_ac1.stdout), "D\ta/1\n");

    // AC2: `-- '*.rs'` glob filtering.
    let l_ac2 = diff_p7_run_libra(
        &[
            "diff",
            "--no-index",
            "--name-only",
            "dir1",
            "dir2",
            "--",
            "*.rs",
        ],
        lp,
        &[],
    );
    let g_ac2 = diff_p7_git(
        gp,
        &[
            "diff",
            "--no-index",
            "--name-only",
            "dir1",
            "dir2",
            "--",
            "*.rs",
        ],
        &[],
    );
    assert_eq!(l_ac2.status.code(), Some(1));
    assert_eq!(g_ac2.status.code(), Some(1));
    assert!(l_ac2.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac2.stdout),
        String::from_utf8_lossy(&g_ac2.stdout),
        "DIFF-42 AC2 glob pathspec must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-42 (V2 / AC3-AC5; #829): `--no-index` rejects fewer than 2 paths and
/// rejects trailing pathspecs when either compared root is not a directory
/// (`LBR-CLI-002`).
#[test]
fn no_index_non_directory_pathspec_rejected() {
    let (libra_repo, _git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    fs::create_dir_all(lp.join("a")).expect("mkdir a");
    fs::write(lp.join("a/1"), "1\n").expect("write a/1");
    fs::write(lp.join("f1"), "1\n").expect("write f1");
    fs::write(lp.join("f2"), "2\n").expect("write f2");

    for (label, args) in [
        ("AC3 fewer than 2 paths", vec!["diff", "--no-index", "a"]),
        (
            "AC4 two files + pathspec",
            vec!["diff", "--no-index", "f1", "f2", "1"],
        ),
        (
            "AC5 file + dir + pathspec",
            vec!["diff", "--no-index", "f1", "a", "1"],
        ),
    ] {
        let out = diff_p7_run_libra(&args, lp, &[]);
        assert!(!out.status.success(), "{label} must fail");
        assert!(out.stdout.is_empty(), "{label} must produce empty stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{label} stderr must contain LBR-CLI-002, got:\n{stderr}"
        );
    }
}

/// DIFF-43 (V1 / AC1-AC4; #856): `--no-index` emits accurate distinct source
/// and destination paths in `diff --git`/`---`/`+++` headers and honors
/// `--no-prefix`, `--src-prefix`, and `--dst-prefix`.
#[test]
fn no_index_emits_correct_source_path_in_headers() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(root.join("pre"), "a\nb\nc\n").expect("write pre");
        fs::write(root.join("post"), "c\na\nb\n").expect("write post");
    }

    let extract_headers = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| {
                l.starts_with("diff --git ") || l.starts_with("--- ") || l.starts_with("+++ ")
            })
            .map(ToOwned::to_owned)
            .collect()
    };

    let snap = diff_p5_readonly_snapshot(lp);
    for (label, args) in [
        ("AC1 default", vec!["diff", "--no-index", "pre", "post"]),
        (
            "AC2 --no-prefix",
            vec!["diff", "--no-index", "--no-prefix", "pre", "post"],
        ),
        (
            "AC3 --src-prefix",
            vec!["diff", "--no-index", "--src-prefix=x/", "pre", "post"],
        ),
        (
            "AC4 --dst-prefix",
            vec!["diff", "--no-index", "--dst-prefix=y/", "pre", "post"],
        ),
    ] {
        let l_out = diff_p7_run_libra(&args, lp, &[]);
        let g_out = diff_p7_git(gp, &args, &[]);
        assert_eq!(l_out.status.code(), Some(1), "{label} libra exit");
        assert_eq!(g_out.status.code(), Some(1), "{label} git exit");
        assert!(l_out.stderr.is_empty());
        assert_eq!(
            extract_headers(&l_out),
            extract_headers(&g_out),
            "DIFF-43 {label} headers must match Git"
        );
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-43 (V2 / AC5; #856): `--no-index --anchored=a --anchored=c pre post`
/// (`t4065:51`) emits a patch that `git apply` applies cleanly to a directory
/// containing `pre` to produce `post` byte-for-byte.
#[test]
fn no_index_patch_applies_to_expected_paths() {
    let (libra_repo, _git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    fs::write(lp.join("pre"), "a\nb\nc\n").expect("write pre");
    fs::write(lp.join("post"), "c\na\nb\n").expect("write post");

    let out = diff_p7_run_libra(
        &[
            "diff",
            "--no-index",
            "--anchored=a",
            "--anchored=c",
            "pre",
            "post",
        ],
        lp,
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.is_empty());

    let apply_dir = tempdir().expect("apply tempdir");
    fs::write(apply_dir.path().join("pre"), "a\nb\nc\n").expect("seed pre");
    let patch_path = apply_dir.path().join("anchored.patch");
    fs::write(&patch_path, &out.stdout).expect("write patch");

    let applied = diff_p7_git(
        apply_dir.path(),
        &["apply", patch_path.to_str().expect("patch path")],
        &[],
    );
    assert!(
        applied.status.success(),
        "git apply failed:\nstdout:\n{}\nstderr:\n{}\npatch:\n{}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr),
        String::from_utf8_lossy(&out.stdout),
    );
    // Git apply on a diff with `diff --git a/pre b/post` without rename header
    // updates `pre` or writes `post` depending on Git version; verify whichever
    // matches Git's own patch behavior on the exact same fixture.
    let git_patch = diff_p7_git(
        lp,
        &[
            "diff",
            "--no-index",
            "--anchored=a",
            "--anchored=c",
            "pre",
            "post",
        ],
        &[],
    );
    assert_eq!(git_patch.status.code(), Some(1));
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&out.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&git_patch.stdout)),
        "DIFF-43 AC5 patch must match Git"
    );
    let target = if apply_dir.path().join("post").exists() {
        apply_dir.path().join("post")
    } else {
        apply_dir.path().join("pre")
    };
    assert_eq!(
        fs::read(&target).expect("read applied target"),
        b"c\na\nb\n",
        "applied content must match F43 post byte-for-byte"
    );
}

/// DIFF-43 (V3 / AC6; #856): `--no-index` binary comparison preserves distinct
/// source and destination paths on `diff --git` and `Binary files … differ`.
#[test]
fn no_index_binary_headers_keep_distinct_paths() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(root.join("p.bin"), b"a\x00b").expect("write p.bin");
        fs::write(root.join("q.bin"), b"a\x00c").expect("write q.bin");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    let l_out = diff_p7_run_libra(&["diff", "--no-index", "p.bin", "q.bin"], lp, &[]);
    let g_out = diff_p7_git(gp, &["diff", "--no-index", "p.bin", "q.bin"], &[]);
    assert_eq!(l_out.status.code(), Some(1));
    assert_eq!(g_out.status.code(), Some(1));
    assert!(l_out.stderr.is_empty());
    let keep = |out: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with("diff --git ") || l.starts_with("Binary files "))
            .map(ToOwned::to_owned)
            .collect()
    };
    assert_eq!(
        keep(&l_out),
        keep(&g_out),
        "DIFF-43 AC6 binary headers must match Git"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-43 (V4 / AC7; #856 / #842): full colored `--no-index` output on the
/// `t4015:1573` zebra + `allow-indentation-change` fixture matches Git
/// byte-for-byte (including colored `diff --git`/`---`/`+++` headers) after
/// stripping `index` lines.
#[test]
fn no_index_color_headers_t4015_zebra_fixture() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    write_t4015_1573_fixture(lp);
    write_t4015_1573_fixture(gp);

    let snap = diff_p5_readonly_snapshot(lp);
    let args = [
        "diff",
        "--no-index",
        "--color=always",
        "--color-moved=zebra",
        "--color-moved-ws=allow-indentation-change",
        "old.txt",
        "new.txt",
    ];
    let l_out = diff_p7_run_libra(&args, lp, &[]);
    let g_out = diff_p7_git(gp, &args, &[]);
    assert_eq!(l_out.status.code(), Some(1));
    assert_eq!(g_out.status.code(), Some(1));
    assert!(l_out.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_out.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_out.stdout)),
        "DIFF-43 AC7 full colored output (minus index) must match Git byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-44 (V1 / AC1, AC3-AC5; #860): equal `--no-index` files exit 0 with
/// empty output; `--name-only` and `--stat` preserve full relative paths;
/// differing files with `--exit-code` exit 1 (`t4053:19`).
#[test]
fn no_index_equal_files_exit_zero_and_keep_paths() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::create_dir_all(root.join("a")).expect("mkdir a");
        fs::create_dir_all(root.join("non/git")).expect("mkdir non/git");
        fs::write(root.join("a/1"), "same\n").expect("write a/1");
        fs::write(root.join("a/2"), "diff-a2\n").expect("write a/2");
        fs::write(root.join("non/git/1"), "diff-ng1\n").expect("write non/git/1");
        fs::write(root.join("non/git/2"), "diff-ng2\n").expect("write non/git/2");
        fs::write(root.join("non/git/a"), "same\n").expect("write non/git/a");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    // AC1: identical files exit 0 with empty output.
    let l_ac1 = diff_p7_run_libra(&["diff", "--no-index", "a/1", "non/git/a"], lp, &[]);
    let g_ac1 = diff_p7_git(gp, &["diff", "--no-index", "a/1", "non/git/a"], &[]);
    assert_eq!(l_ac1.status.code(), Some(0));
    assert_eq!(g_ac1.status.code(), Some(0));
    assert!(l_ac1.stdout.is_empty());
    assert!(l_ac1.stderr.is_empty());

    // AC3: --name-only preserves full relative paths.
    let l_ac3 = diff_p7_run_libra(
        &["diff", "--no-index", "--name-only", "a", "non/git"],
        lp,
        &[],
    );
    let g_ac3 = diff_p7_git(
        gp,
        &["diff", "--no-index", "--name-only", "a", "non/git"],
        &[],
    );
    assert_eq!(l_ac3.status.code(), Some(1));
    assert_eq!(g_ac3.status.code(), Some(1));
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac3.stdout),
        String::from_utf8_lossy(&g_ac3.stdout),
        "DIFF-44 AC3 --name-only must match Git byte-for-byte"
    );

    // AC4: --stat preserves full relative paths.
    let l_ac4 = diff_p7_run_libra(&["diff", "--no-index", "--stat", "a", "non/git"], lp, &[]);
    let g_ac4 = diff_p7_git(gp, &["diff", "--no-index", "--stat", "a", "non/git"], &[]);
    assert_eq!(l_ac4.status.code(), Some(1));
    assert_eq!(g_ac4.status.code(), Some(1));
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&l_ac4.stdout),
        String::from_utf8_lossy(&g_ac4.stdout),
        "DIFF-44 AC4 --stat must match Git byte-for-byte"
    );

    // AC5: upstream t4053:19 (`--no-index --exit-code a/1 a/2` -> exit 1).
    let l_ac5 = diff_p7_run_libra(
        &["diff", "--no-index", "--exit-code", "a/1", "a/2"],
        lp,
        &[],
    );
    let g_ac5 = diff_p7_git(
        gp,
        &["diff", "--no-index", "--exit-code", "a/1", "a/2"],
        &[],
    );
    assert_eq!(l_ac5.status.code(), Some(1));
    assert_eq!(g_ac5.status.code(), Some(1));
    assert!(l_ac5.stderr.is_empty());
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-44 (V2 / AC2; #860): recursively identical `--no-index` directories
/// exit 0 with empty stdout and stderr.
#[test]
fn no_index_equal_directories_exit_zero() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::create_dir_all(root.join("dirA/s")).expect("mkdir dirA/s");
        fs::create_dir_all(root.join("dirB/s")).expect("mkdir dirB/s");
        fs::write(root.join("dirA/s/t.txt"), "equal\n").expect("write dirA/s/t.txt");
        fs::write(root.join("dirB/s/t.txt"), "equal\n").expect("write dirB/s/t.txt");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    let l_out = diff_p7_run_libra(&["diff", "--no-index", "dirA", "dirB"], lp, &[]);
    let g_out = diff_p7_git(gp, &["diff", "--no-index", "dirA", "dirB"], &[]);
    assert_eq!(l_out.status.code(), Some(0));
    assert_eq!(g_out.status.code(), Some(0));
    assert!(l_out.stdout.is_empty());
    assert!(l_out.stderr.is_empty());
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-45 (V1 / AC1-AC5; #849): `libra diff` implicitly accepts tracked vs
/// outside-repo and outside vs outside two-path comparisons (including `-w`),
/// while still rejecting a single outside path with `LBR-CLI-002`.
#[test]
fn diff_accepts_outside_repo_paths_and_tracked_vs_outside() {
    let l_parent = tempdir().expect("libra parent");
    let g_parent = tempdir().expect("git parent");
    let lp = l_parent.path().join("repo");
    let gp = g_parent.path().join("repo");
    let l_out_dir = l_parent.path().join("out");
    let g_out_dir = g_parent.path().join("out");
    fs::create_dir_all(&lp).expect("mkdir lp");
    fs::create_dir_all(&gp).expect("mkdir gp");
    fs::create_dir_all(&l_out_dir).expect("mkdir l_out");
    fs::create_dir_all(&g_out_dir).expect("mkdir g_out");

    init_repo_via_cli(&lp);
    configure_identity_via_cli(&lp);
    assert!(
        diff_p6_git(&gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(&gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(&gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );

    for (repo, out_dir) in [(&lp, &l_out_dir), (&gp, &g_out_dir)] {
        fs::write(repo.join("t.txt"), "a b\n").expect("write t.txt");
        fs::write(out_dir.join("o.txt"), "a c\n").expect("write o.txt");
        fs::write(out_dir.join("ws.txt"), "a  b\n").expect("write ws.txt");
        fs::write(out_dir.join("o2.txt"), "a d\n").expect("write o2.txt");
        fs::write(out_dir.join("nm.txt"), "a  bx\n").expect("write nm.txt");
    }
    diff_p7_commit_pair(&lp, &gp, "init");

    let snap = diff_p5_readonly_snapshot(&lp);
    // AC1: tracked vs outside.
    let l_ac1 = diff_p7_run_libra(&["diff", "t.txt", "../out/o.txt"], &lp, &[]);
    let g_ac1 = diff_p7_git(&gp, &["diff", "t.txt", "../out/o.txt"], &[]);
    assert_eq!(l_ac1.status.code(), Some(1));
    assert_eq!(g_ac1.status.code(), Some(1));
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_ac1.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_ac1.stdout)),
        "DIFF-45 AC1 tracked vs outside must match Git"
    );

    // AC2: -w whitespace-only difference with outside file -> exit 0.
    let l_ac2 = diff_p7_run_libra(&["diff", "-w", "t.txt", "../out/ws.txt"], &lp, &[]);
    let g_ac2 = diff_p7_git(&gp, &["diff", "-w", "t.txt", "../out/ws.txt"], &[]);
    assert_eq!(l_ac2.status.code(), Some(0));
    assert_eq!(g_ac2.status.code(), Some(0));
    assert!(l_ac2.stdout.is_empty());
    assert!(l_ac2.stderr.is_empty());

    // AC3: -w non-whitespace difference with outside file -> exit 1.
    let l_ac3 = diff_p7_run_libra(&["diff", "-w", "t.txt", "../out/nm.txt"], &lp, &[]);
    let g_ac3 = diff_p7_git(&gp, &["diff", "-w", "t.txt", "../out/nm.txt"], &[]);
    assert_eq!(l_ac3.status.code(), Some(1));
    assert_eq!(g_ac3.status.code(), Some(1));

    // AC4: two outside files without explicit --no-index.
    let l_ac4 = diff_p7_run_libra(&["diff", "../out/o.txt", "../out/o2.txt"], &lp, &[]);
    let g_ac4 = diff_p7_git(&gp, &["diff", "../out/o.txt", "../out/o2.txt"], &[]);
    assert_eq!(l_ac4.status.code(), Some(1));
    assert_eq!(g_ac4.status.code(), Some(1));
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_ac4.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_ac4.stdout)),
        "DIFF-45 AC4 two outside paths must match Git"
    );

    // AC5: single outside path must be rejected with LBR-CLI-002.
    let l_ac5 = diff_p7_run_libra(&["diff", "../out/o.txt"], &lp, &[]);
    assert!(!l_ac5.status.success());
    assert!(l_ac5.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&l_ac5.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "DIFF-45 AC5 single outside path must report LBR-CLI-002, got:\n{stderr}"
    );
    assert_eq!(diff_p5_readonly_snapshot(&lp), snap);
}

/// DIFF-46 (V1 / AC1-AC4; #850): `diff --quiet` exits 1 (silent) for differing
/// tracked-vs-outside, outside-vs-outside (`t4035:105`), and `--no-index`
/// untracked pairs, and exits 0 for equal outside files.
#[test]
fn quiet_outside_repo_diff_exits_one() {
    let l_parent = tempdir().expect("libra parent");
    let g_parent = tempdir().expect("git parent");
    let lp = l_parent.path().join("repo");
    let gp = g_parent.path().join("repo");
    let l_out_dir = l_parent.path().join("out");
    let g_out_dir = g_parent.path().join("out");
    fs::create_dir_all(&lp).expect("mkdir lp");
    fs::create_dir_all(&gp).expect("mkdir gp");
    fs::create_dir_all(&l_out_dir).expect("mkdir l_out");
    fs::create_dir_all(&g_out_dir).expect("mkdir g_out");

    init_repo_via_cli(&lp);
    configure_identity_via_cli(&lp);
    assert!(
        diff_p6_git(&gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(&gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(&gp, &["config", "user.email", "t@e"])
            .status
            .success()
    );

    for (repo, out_dir) in [(&lp, &l_out_dir), (&gp, &g_out_dir)] {
        fs::write(repo.join("t.txt"), "a b\n").expect("write t.txt");
        fs::write(out_dir.join("o.txt"), "a c\n").expect("write o.txt");
        fs::write(out_dir.join("a"), "1\n").expect("write a");
        fs::write(out_dir.join("matching-file"), "1\n").expect("write matching-file");
        fs::write(out_dir.join("extra-space"), "1 \n").expect("write extra-space");
    }
    diff_p7_commit_pair(&lp, &gp, "init");
    for repo in [&lp, &gp] {
        fs::write(repo.join("u1.txt"), "a c\n").expect("write u1.txt");
        fs::write(repo.join("u2.txt"), "a d\n").expect("write u2.txt");
    }

    let snap = diff_p5_readonly_snapshot(&lp);
    for (label, args, expected_code) in [
        (
            "AC1 tracked vs outside",
            vec!["diff", "--quiet", "t.txt", "../out/o.txt"],
            1,
        ),
        (
            "AC2 t4035:105 outside diff",
            vec!["diff", "--quiet", "../out/a", "../out/extra-space"],
            1,
        ),
        (
            "AC3 outside equal",
            vec!["diff", "--quiet", "../out/a", "../out/matching-file"],
            0,
        ),
        (
            "AC4 no-index quiet",
            vec!["diff", "--no-index", "--quiet", "u1.txt", "u2.txt"],
            1,
        ),
    ] {
        let l_out = diff_p7_run_libra(&args, &lp, &[]);
        let g_out = diff_p7_git(&gp, &args, &[]);
        assert_eq!(
            l_out.status.code(),
            Some(expected_code),
            "DIFF-46 {label} libra exit"
        );
        assert_eq!(
            g_out.status.code(),
            Some(expected_code),
            "DIFF-46 {label} git exit"
        );
        assert!(
            l_out.stdout.is_empty(),
            "DIFF-46 {label} stdout must be silent"
        );
        assert!(
            l_out.stderr.is_empty(),
            "DIFF-46 {label} stderr must be silent"
        );
    }
    assert_eq!(diff_p5_readonly_snapshot(&lp), snap);
}

/// DIFF-47 (V1 / AC1-AC5; #851): `--cached --quiet`, `--staged --quiet`,
/// `--cached --exit-code`, and `--cached --quiet --ignore-all-space`
/// (`t4046:104`) exit 1 when unmerged entries exist, and exit 0 when clean.
#[test]
fn cached_and_staged_quiet_unmerged_exits_one() {
    // AC1-AC4: unmerged stages 1/2/3 in index (t4046 fixture).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let hash_for = |is_libra: bool, body: &str| -> String {
            let out = if is_libra {
                diff_p5_run_clean_env_with_stdin(
                    &["hash-object", "-w", "--stdin"],
                    lp,
                    body.as_bytes(),
                )
            } else {
                diff_p6_git_with_stdin(gp, &["hash-object", "-w", "--stdin"], body.as_bytes())
            };
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        for is_libra in [true, false] {
            let b1 = hash_for(is_libra, "1\n");
            let b2 = hash_for(is_libra, "2\n");
            let b3 = hash_for(is_libra, "3\n");
            let info = format!(
                "100644 {b1} 1\tconflict.txt\n100644 {b2} 2\tconflict.txt\n100644 {b3} 3\tconflict.txt\n"
            );
            let out = if is_libra {
                diff_p5_run_clean_env_with_stdin(
                    &["update-index", "--index-info"],
                    lp,
                    info.as_bytes(),
                )
            } else {
                diff_p6_git_with_stdin(gp, &["update-index", "--index-info"], info.as_bytes())
            };
            assert!(out.status.success());
        }

        let snap = diff_p5_readonly_snapshot(lp);
        // AC1: --cached --quiet -> 1, silent.
        let l_ac1 = diff_p7_run_libra(&["diff", "--cached", "--quiet"], lp, &[]);
        let g_ac1 = diff_p7_git(gp, &["diff", "--cached", "--quiet"], &[]);
        assert_eq!(l_ac1.status.code(), Some(1));
        assert_eq!(g_ac1.status.code(), Some(1));
        assert!(l_ac1.stdout.is_empty());
        assert!(l_ac1.stderr.is_empty());

        // AC2: --staged --quiet -> 1, silent.
        let l_ac2 = diff_p7_run_libra(&["diff", "--staged", "--quiet"], lp, &[]);
        assert_eq!(l_ac2.status.code(), Some(1));
        assert!(l_ac2.stdout.is_empty());
        assert!(l_ac2.stderr.is_empty());

        // AC3: --cached --exit-code -> 1.
        let l_ac3 = diff_p7_run_libra(&["diff", "--cached", "--exit-code"], lp, &[]);
        let g_ac3 = diff_p7_git(gp, &["diff", "--cached", "--exit-code"], &[]);
        assert_eq!(l_ac3.status.code(), Some(1));
        assert_eq!(g_ac3.status.code(), Some(1));
        assert!(l_ac3.stderr.is_empty());

        // AC4: upstream t4046:104 (`--cached --quiet --ignore-all-space` -> 1, silent).
        let l_ac4 = diff_p7_run_libra(
            &["diff", "--cached", "--quiet", "--ignore-all-space"],
            lp,
            &[],
        );
        let g_ac4 = diff_p7_git(
            gp,
            &["diff", "--cached", "--quiet", "--ignore-all-space"],
            &[],
        );
        assert_eq!(l_ac4.status.code(), Some(1));
        assert_eq!(g_ac4.status.code(), Some(1));
        assert!(l_ac4.stdout.is_empty());
        assert!(l_ac4.stderr.is_empty());
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // AC5: clean repo (HEAD == index, no unmerged) -> exit 0.
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();
        for root in [lp, gp] {
            fs::write(root.join("ok.txt"), "clean\n").expect("write ok.txt");
        }
        diff_p7_commit_pair(lp, gp, "init");

        let l_ac5 = diff_p7_run_libra(&["diff", "--cached", "--quiet"], lp, &[]);
        let g_ac5 = diff_p7_git(gp, &["diff", "--cached", "--quiet"], &[]);
        assert_eq!(l_ac5.status.code(), Some(0));
        assert_eq!(g_ac5.status.code(), Some(0));
        assert!(l_ac5.stdout.is_empty());
        assert!(l_ac5.stderr.is_empty());
    }
}

/// DIFF-48 (V2 / AC1-AC4, AC6; #859): `GIT_EXTERNAL_DIFF` invokes the driver
/// using Git's 7-argument protocol, takes precedence over `diff.external`,
/// passes stripped paths under `--relative=<dir>` (`t4045:166`), is disabled
/// by `--no-ext-diff`, and emits verbatim driver stdout.
#[cfg(unix)]
#[test]
fn git_external_diff_env_runs_driver() {
    use std::os::unix::fs::PermissionsExt as _;

    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::create_dir_all(root.join("sub")).expect("mkdir sub");
        fs::write(root.join("sub/a.txt"), "a1\n").expect("write sub/a.txt");
        fs::write(root.join("b.txt"), "b1\n").expect("write b.txt");
    }
    diff_p7_commit_pair(lp, gp, "init");
    for root in [lp, gp] {
        fs::write(root.join("sub/a.txt"), "a2\n").expect("edit sub/a.txt");
        fs::write(root.join("b.txt"), "b2\n").expect("edit b.txt");
    }

    let drivers_dir = tempdir().expect("drivers tempdir");
    let calls_file = drivers_dir.path().join("calls.txt");
    let other_marker = drivers_dir.path().join("other.marker");
    let ext_sh = drivers_dir.path().join("ext.sh");
    let other_sh = drivers_dir.path().join("other.sh");

    let ext_script = format!(
        concat!(
            "#!/bin/sh\n",
            "printf 'EXT %s\\n' \"$1\"\n",
            "h2=$(sha256sum \"$2\" | awk '{{print $1}}')\n",
            "h5=$(sha256sum \"$5\" | awk '{{print $1}}')\n",
            "printf '%s\\t%s\\t%s\\t%s\\t%s\\t%s\\t%s\\t%s\\n' \"$#\" \"$1\" \"$3\" \"$4\" \"$6\" \"$7\" \"$h2\" \"$h5\" >> \"{}\"\n",
        ),
        calls_file.display()
    );
    fs::write(&ext_sh, ext_script).expect("write ext.sh");
    fs::set_permissions(&ext_sh, fs::Permissions::from_mode(0o755)).expect("chmod ext.sh");

    let other_script = format!("#!/bin/sh\necho other > \"{}\"\n", other_marker.display());
    fs::write(&other_sh, other_script).expect("write other.sh");
    fs::set_permissions(&other_sh, fs::Permissions::from_mode(0o755)).expect("chmod other.sh");

    let ext_path = ext_sh.to_str().expect("ext path");
    let other_path = other_sh.to_str().expect("other path");

    let clear_logs = || {
        let _ = fs::remove_file(&calls_file);
        let _ = fs::remove_file(&other_marker);
    };

    // AC1 & AC6: GIT_EXTERNAL_DIFF invokes driver with exact Git 7-arg protocol + verbatim stdout.
    let snap = diff_p5_readonly_snapshot(lp);
    clear_logs();
    let g_ac1 = diff_p7_git(
        gp,
        &["diff", "--", "b.txt"],
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    assert!(g_ac1.status.success());
    let g_calls1 = fs::read_to_string(&calls_file).expect("git AC1 calls");

    clear_logs();
    let l_ac1 = diff_p7_run_libra(
        &["diff", "--", "b.txt"],
        lp,
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    assert_cli_success(&l_ac1, "DIFF-48 AC1");
    assert!(l_ac1.stderr.is_empty());
    let l_calls1 = fs::read_to_string(&calls_file).expect("libra AC1 calls");
    assert_eq!(l_calls1.lines().count(), 1);
    assert_eq!(
        l_calls1, g_calls1,
        "DIFF-48 AC1 7-arg protocol fields and file SHA-256s must match Git"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_ac1.stdout),
        String::from_utf8_lossy(&g_ac1.stdout),
        "DIFF-48 AC6 verbatim stdout must match Git"
    );
    assert_eq!(String::from_utf8_lossy(&l_ac1.stdout), "EXT b.txt\n");
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    // AC2: GIT_EXTERNAL_DIFF takes precedence over diff.external.
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.external", other_path], lp),
        "set diff.external",
    );
    clear_logs();
    let l_ac2 = diff_p7_run_libra(
        &["diff", "--", "b.txt"],
        lp,
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    assert_cli_success(&l_ac2, "DIFF-48 AC2");
    assert_eq!(
        fs::read_to_string(&calls_file)
            .expect("AC2 calls")
            .lines()
            .count(),
        1
    );
    assert!(
        !other_marker.exists(),
        "DIFF-48 AC2 diff.external must not run when GIT_EXTERNAL_DIFF is set"
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.external"], lp),
        "unset diff.external",
    );

    // AC3: --relative=sub passes stripped `a.txt` to GIT_EXTERNAL_DIFF (t4045:166).
    clear_logs();
    let g_ac3 = diff_p7_git(
        gp,
        &["diff", "--relative=sub"],
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    assert!(g_ac3.status.success());
    let g_calls3 = fs::read_to_string(&calls_file).expect("git AC3 calls");

    clear_logs();
    let l_ac3 = diff_p7_run_libra(
        &["diff", "--relative=sub"],
        lp,
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    assert_cli_success(&l_ac3, "DIFF-48 AC3");
    assert!(l_ac3.stderr.is_empty());
    let l_calls3 = fs::read_to_string(&calls_file).expect("libra AC3 calls");
    assert_eq!(l_calls3.lines().count(), 1);
    assert_eq!(
        l_calls3, g_calls3,
        "DIFF-48 AC3 --relative=sub driver call must match Git (t4045:166)"
    );
    assert_eq!(String::from_utf8_lossy(&l_ac3.stdout), "EXT a.txt\n");

    // AC4: --no-ext-diff disables GIT_EXTERNAL_DIFF.
    clear_logs();
    let l_ac4 = diff_p7_run_libra(
        &["diff", "--no-ext-diff"],
        lp,
        &[("GIT_EXTERNAL_DIFF", ext_path)],
    );
    let l_plain = diff_p7_run_libra(&["diff"], lp, &[]);
    assert_cli_success(&l_ac4, "DIFF-48 AC4");
    assert!(
        !calls_file.exists(),
        "DIFF-48 AC4 --no-ext-diff must not invoke external driver"
    );
    assert_eq!(l_ac4.stdout, l_plain.stdout);
}

/// DIFF-50 (V1 / AC1-AC2; #837): `--no-index` treats `/dev/null` as an absent
/// side for both creation (`/dev/null f.txt`) and deletion (`f.txt /dev/null`).
#[test]
fn no_index_dev_null_creation_and_deletion() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    for root in [lp, gp] {
        fs::write(root.join("f.txt"), "hello\n").expect("write f.txt");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    // AC1: creation patch.
    let l_ac1 = diff_p7_run_libra(&["diff", "--no-index", "/dev/null", "f.txt"], lp, &[]);
    let g_ac1 = diff_p7_git(gp, &["diff", "--no-index", "/dev/null", "f.txt"], &[]);
    assert_eq!(l_ac1.status.code(), Some(1));
    assert_eq!(g_ac1.status.code(), Some(1));
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_ac1.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_ac1.stdout)),
        "DIFF-50 AC1 creation patch must match Git"
    );

    // AC2: deletion patch.
    let l_ac2 = diff_p7_run_libra(&["diff", "--no-index", "f.txt", "/dev/null"], lp, &[]);
    let g_ac2 = diff_p7_git(gp, &["diff", "--no-index", "f.txt", "/dev/null"], &[]);
    assert_eq!(l_ac2.status.code(), Some(1));
    assert_eq!(g_ac2.status.code(), Some(1));
    assert!(l_ac2.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_ac2.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_ac2.stdout)),
        "DIFF-50 AC2 deletion patch must match Git"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DIFF-50 (V2 / AC3-AC5; #837): `--no-index /dev/null b.bin` emits the
/// creation binary summary, and `--no-index --binary /dev/null b.bin` emits a
/// `GIT binary patch` that `git apply --binary` applies cleanly (`t4012:103`).
#[test]
fn no_index_dev_null_binary_payload_applies() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let bin_bytes: &[u8] = b"\x00\x01bin\n";
    for root in [lp, gp] {
        fs::write(root.join("b.bin"), bin_bytes).expect("write b.bin");
    }

    let snap = diff_p5_readonly_snapshot(lp);
    // AC3: non-binary summary with /dev/null.
    let l_ac3 = diff_p7_run_libra(&["diff", "--no-index", "/dev/null", "b.bin"], lp, &[]);
    let g_ac3 = diff_p7_git(gp, &["diff", "--no-index", "/dev/null", "b.bin"], &[]);
    assert_eq!(l_ac3.status.code(), Some(1));
    assert_eq!(g_ac3.status.code(), Some(1));
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_ac3.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_ac3.stdout)),
        "DIFF-50 AC3 binary creation summary must match Git"
    );

    // AC4: --binary emits GIT binary patch with literal 6.
    let l_ac4 = diff_p7_run_libra(
        &["diff", "--no-index", "--binary", "/dev/null", "b.bin"],
        lp,
        &[],
    );
    assert_eq!(l_ac4.status.code(), Some(1));
    assert!(l_ac4.stderr.is_empty());
    let patch_text = String::from_utf8_lossy(&l_ac4.stdout);
    assert!(
        patch_text.contains("new file mode 100644\n"),
        "missing new file mode:\n{patch_text}"
    );
    assert!(
        patch_text.contains("GIT binary patch\n"),
        "missing GIT binary patch:\n{patch_text}"
    );
    assert!(
        patch_text.contains("literal 6\n"),
        "missing literal 6:\n{patch_text}"
    );

    // AC5: apply AC4 patch via `git apply --binary` in an empty non-repo tempdir.
    let apply_dir = tempdir().expect("apply binary tempdir");
    let patch_path = apply_dir.path().join("bin.patch");
    fs::write(&patch_path, &l_ac4.stdout).expect("write binary patch");
    let applied = diff_p7_git(
        apply_dir.path(),
        &[
            "apply",
            "--binary",
            patch_path.to_str().expect("patch path"),
        ],
        &[],
    );
    assert!(
        applied.status.success(),
        "git apply --binary failed:\nstdout:\n{}\nstderr:\n{}\npatch:\n{}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr),
        patch_text,
    );
    let reconstructed = fs::read(apply_dir.path().join("b.bin")).expect("read reconstructed b.bin");
    assert_eq!(
        reconstructed, bin_bytes,
        "DIFF-50 AC5 reconstructed b.bin must match original byte-for-byte"
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// Finding #10: `--no-index` directory comparison propagates metadata and
/// traversal permission errors (`LBR-IO-001`) instead of silently treating
/// unreadable entries as missing files (including under `--quiet`).
#[cfg(unix)]
#[test]
fn no_index_unreadable_directory_fails_closed_instead_of_fabricating_diff() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses POSIX DAC permission checks.
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePerm(std::path::PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let (libra_repo, _git_repo) = diff_p6_init_pair();
    let root = libra_repo.path();

    // Case 1: mode 0444 (readable, unsearchable) — `readdir` succeeds, `fstatat`
    // fails with EACCES. Must fail closed rather than fabricating a deletion.
    let dir_a = root.join("dir_a");
    let dir_b = root.join("dir_b");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("file.txt"), "identical\n").unwrap();
    fs::write(dir_b.join("file.txt"), "identical\n").unwrap();
    fs::set_permissions(&dir_b, fs::Permissions::from_mode(0o444)).unwrap();
    let _restore_b = RestorePerm(dir_b.clone());

    for (label, args) in [
        ("0444 normal", vec!["diff", "--no-index", "dir_a", "dir_b"]),
        (
            "0444 quiet",
            vec!["diff", "--no-index", "--quiet", "dir_a", "dir_b"],
        ),
    ] {
        let out = diff_p7_run_libra(&args, root, &[]);
        assert_ne!(
            out.status.code(),
            Some(0),
            "{label} must not report equal (exit 0)"
        );
        assert_ne!(
            out.status.code(),
            Some(1),
            "{label} must not fabricate a diff (exit 1)"
        );
        assert!(
            out.stdout.is_empty(),
            "{label} must produce empty stdout on error, got:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-IO-001"),
            "{label} stderr must report LBR-IO-001, got:\n{stderr}"
        );
    }

    // Case 2: mode 0000 nested subdirectory — must fail closed.
    let sub_a = root.join("tree_a/sub");
    let sub_b = root.join("tree_b/sub");
    fs::create_dir_all(&sub_a).unwrap();
    fs::create_dir_all(&sub_b).unwrap();
    fs::write(sub_a.join("inside.txt"), "x\n").unwrap();
    fs::write(sub_b.join("inside.txt"), "x\n").unwrap();
    fs::set_permissions(&sub_b, fs::Permissions::from_mode(0o000)).unwrap();
    let _restore_sub = RestorePerm(sub_b.clone());

    let out = diff_p7_run_libra(
        &["diff", "--no-index", "--quiet", "tree_a", "tree_b"],
        root,
        &[],
    );
    assert_ne!(out.status.code(), Some(0));
    assert_ne!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "0000 subdir stderr must report LBR-IO-001, got:\n{stderr}"
    );
}

/// Finding #11: `--no-index` keeps symlink diff parity via pinned `readlinkat`
/// (never recursing into symlinked directories) and rejects non-regular FIFOs
/// without blocking.
#[cfg(unix)]
#[test]
fn no_index_symlink_entries_preserve_git_diff_and_reject_fifo() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::create_dir_all(root.join("d1")).unwrap();
        fs::create_dir_all(root.join("d2")).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        fs::write(root.join("outside/secret.txt"), "should not recurse\n").unwrap();
        std::os::unix::fs::symlink("../outside", root.join("d1/link")).unwrap();
        std::os::unix::fs::symlink("other-target", root.join("d2/link")).unwrap();
    }

    let l_out = diff_p7_run_libra(&["diff", "--no-index", "d1", "d2"], lp, &[]);
    let g_out = diff_p7_git(gp, &["diff", "--no-index", "d1", "d2"], &[]);
    assert_eq!(
        l_out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&l_out.stderr)
    );
    assert_eq!(g_out.status.code(), Some(1));
    assert!(l_out.stderr.is_empty());
    assert_eq!(
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&l_out.stdout)),
        diff_p7_strip_index_lines(&String::from_utf8_lossy(&g_out.stdout)),
        "--no-index symlink diff in directory must match Git byte-for-byte"
    );

    // Non-regular FIFO must fail closed immediately without blocking.
    let fifo = lp.join("stream.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated path with mode 0600.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    fs::write(lp.join("reg.txt"), "hello\n").unwrap();

    let fifo_out = diff_p7_run_libra(&["diff", "--no-index", "stream.fifo", "reg.txt"], lp, &[]);
    assert_ne!(fifo_out.status.code(), Some(0));
    assert_ne!(fifo_out.status.code(), Some(1));
    assert!(fifo_out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&fifo_out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "FIFO stderr must report LBR-IO-001, got:\n{stderr}"
    );
}

/// Finding #13: `--color-moved=zebra` (both default and
/// `--color-moved-ws=allow-indentation-change`) completes rapidly on thousands
/// of repeated moved lines without quadratic blowup.
#[test]
fn color_moved_zebra_large_repeated_lines_cli_completes_quickly() {
    let (libra_repo, _git_repo) = diff_p6_init_pair();
    let root = libra_repo.path();
    let repeated = "repeated line with enough alnum content\n".repeat(3_000);
    let indented = "\trepeated line with enough alnum content\n".repeat(3_000);
    let anchor = "anchor_line_1\nanchor_line_2\nanchor_line_3\nanchor_line_4\nanchor_line_5\n";

    fs::write(root.join("old.txt"), format!("{repeated}{anchor}")).unwrap();
    fs::write(root.join("new.txt"), format!("{anchor}{repeated}")).unwrap();
    fs::write(root.join("new_indent.txt"), format!("{anchor}{indented}")).unwrap();

    for (label, args) in [
        (
            "zebra default",
            vec![
                "diff",
                "--no-index",
                "--color=always",
                "--color-moved=zebra",
                "old.txt",
                "new.txt",
            ],
        ),
        (
            "zebra allow-indentation-change",
            vec![
                "diff",
                "--no-index",
                "--color=always",
                "--color-moved=zebra",
                "--color-moved-ws=allow-indentation-change",
                "old.txt",
                "new_indent.txt",
            ],
        ),
    ] {
        let started = std::time::Instant::now();
        let out = diff_p7_run_libra(&args, root, &[]);
        let elapsed = started.elapsed();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{label} exit code; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{label} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "{label} took {elapsed:?} (expected fast non-quadratic completion)"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        // Default oldMoved/newMoved ANSI colors: bold magenta (`\x1b[1;35m`) and
        // bold cyan (`\x1b[1;36m`).
        assert!(
            stdout.contains("\x1b[1;35m-") && stdout.contains("\x1b[1;36m+"),
            "{label} output should contain zebra moved colors"
        );
    }
}

/// DFP-13 (#830; TC-1162; `t/t4006-diff-mode.sh#6`): when worktree bytes and
/// mode match the staged index entry (as after Git's `test_chmod` = `chmod` +
/// `update-index --chmod`), `libra diff HEAD --stat` preserves the index OID so
/// a binary mode-only change prints bare `Bin` (without `7 -> 7 bytes`), while
/// bare unstaged `chmod` and genuine binary content edits still print sizes.
#[cfg(unix)]
#[test]
fn stat_marks_binary_files_as_bin_mode_only_staged_t4006() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // Commit 1: executable text file `rezrov`.
    for root in [lp, gp] {
        fs::write(root.join("rezrov"), "frotz\n").expect("write rezrov");
        diff_p6_chmod(&root.join("rezrov"), 0o755);
    }
    assert_cli_success(
        &run_libra_command(&["add", "rezrov"], lp),
        "libra add rezrov",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], lp),
        "libra commit one",
    );
    assert!(diff_p6_git(gp, &["add", "rezrov"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "one"])
            .status
            .success()
    );

    // Commit 2: non-executable 7-byte binary file `binbin`.
    let bin_data: &[u8] = &[0, 1, 2, 3, 4, 5, 6];
    for root in [lp, gp] {
        fs::write(root.join("binbin"), bin_data).expect("write binbin");
        diff_p6_chmod(&root.join("binbin"), 0o644);
    }
    assert_cli_success(
        &run_libra_command(&["add", "binbin"], lp),
        "libra add binbin",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], lp),
        "libra commit two",
    );
    assert!(diff_p6_git(gp, &["add", "binbin"]).status.success());
    assert!(
        diff_p6_git(gp, &["commit", "-q", "-m", "two"])
            .status
            .success()
    );

    // Control (AC2): bare unstaged chmod (index NOT updated) still shows byte sizes.
    for root in [lp, gp] {
        diff_p6_chmod(&root.join("rezrov"), 0o644);
        diff_p6_chmod(&root.join("binbin"), 0o755);
    }
    let l_unstaged = diff_p5_run_clean_env(&["diff", "HEAD", "--stat"], lp);
    let g_unstaged = diff_p6_git(gp, &["diff", "HEAD", "--stat"]);
    assert_cli_success(&l_unstaged, "unstaged chmod diff HEAD --stat");
    assert!(g_unstaged.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_unstaged.stdout),
        String::from_utf8_lossy(&g_unstaged.stdout),
        "bare unstaged chmod must match Git (Bin 7 -> 7 bytes)"
    );
    assert!(
        String::from_utf8_lossy(&l_unstaged.stdout).contains("Bin 7 -> 7 bytes"),
        "bare unstaged chmod must include byte sizes: {}",
        String::from_utf8_lossy(&l_unstaged.stdout)
    );

    // AC1 (t4006#6): stage mode flip via `update-index --chmod` (Git's `test_chmod`).
    assert_cli_success(
        &run_libra_command(&["update-index", "--chmod=-x", "rezrov"], lp),
        "libra update-index --chmod=-x rezrov",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--chmod=+x", "binbin"], lp),
        "libra update-index --chmod=+x binbin",
    );
    assert!(
        diff_p6_git(gp, &["update-index", "--chmod=-x", "rezrov"])
            .status
            .success()
    );
    assert!(
        diff_p6_git(gp, &["update-index", "--chmod=+x", "binbin"])
            .status
            .success()
    );

    let snap = diff_p5_readonly_snapshot(lp);
    let expected =
        " binbin | Bin\n rezrov |   0\n 2 files changed, 0 insertions(+), 0 deletions(-)\n";
    for (label, args) in [
        ("AC1 diff HEAD --stat", &["diff", "HEAD", "--stat"][..]),
        (
            "AC1 reverse diff -R HEAD --stat",
            &["diff", "-R", "HEAD", "--stat"][..],
        ),
    ] {
        let l_out = diff_p5_run_clean_env(args, lp);
        let g_out = diff_p6_git(gp, args);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success());
        assert!(l_out.stderr.is_empty());
        let l_stdout = String::from_utf8_lossy(&l_out.stdout);
        let g_stdout = String::from_utf8_lossy(&g_out.stdout);
        assert_eq!(l_stdout, expected, "{label} exact bare Bin output");
        assert_eq!(l_stdout, g_stdout, "{label} must match Git byte-for-byte");
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    // AC2 control: genuine unstaged binary content modification still shows `Bin 7 -> 8 bytes`.
    let bin_modified: &[u8] = &[0, 1, 2, 3, 4, 5, 6, 7];
    for root in [lp, gp] {
        fs::write(root.join("binbin"), bin_modified).expect("modify binbin");
    }
    let l_mod = diff_p5_run_clean_env(&["diff", "HEAD", "--stat"], lp);
    let g_mod = diff_p6_git(gp, &["diff", "HEAD", "--stat"]);
    assert_cli_success(&l_mod, "modified binary diff HEAD --stat");
    assert!(g_mod.status.success());
    assert!(l_mod.stderr.is_empty());
    let l_mod_stdout = String::from_utf8_lossy(&l_mod.stdout);
    let g_mod_stdout = String::from_utf8_lossy(&g_mod.stdout);
    assert!(
        l_mod_stdout.contains("Bin 7 -> 8 bytes"),
        "modified binary must report byte sizes: {l_mod_stdout:?}"
    );
    assert_eq!(
        l_mod_stdout, g_mod_stdout,
        "modified binary diff HEAD --stat must match Git byte-for-byte"
    );
}

/// DFP-18 (#849; TC-1257 & TC-1327; `t4035#17/#19`) & DFP-19 (#850; TC-1241;
/// `t4035#21`): `GIT_CEILING_DIRECTORIES` stops upward repository discovery,
/// outside-repo two-path `libra diff` auto-routes to `--no-index` (honoring
/// `--quiet`, `--ignore-space-at-eol`, `--ignore-all-space`), and 0/1-arg
/// outside-repo `libra diff` still exits 128 (`DiffError::NotInRepo`).
#[test]
fn outside_repo_implicit_no_index_and_ceiling_t4035() {
    let (libra_parent, git_parent) = diff_p6_init_pair();
    let l_ceiling = libra_parent.path().join("test-outside");
    let g_ceiling = git_parent.path().join("test-outside");
    let l_outside = l_ceiling.join("non/git");
    let g_outside = g_ceiling.join("non/git");
    fs::create_dir_all(&l_outside).expect("mkdir l_outside");
    fs::create_dir_all(&g_outside).expect("mkdir g_outside");

    for dir in [&l_outside, &g_outside] {
        fs::write(dir.join("a"), "1 2\n").expect("write a");
        fs::write(dir.join("matching-file"), "1 2\n").expect("write matching-file");
        fs::write(dir.join("trailing-space"), "1 2 \n").expect("write trailing-space");
        fs::write(dir.join("extra-space"), " 1  2 \n").expect("write extra-space");
        fs::write(dir.join("never-match"), "1 3\n").expect("write never-match");
    }

    let l_ceiling_str = l_ceiling.to_string_lossy().into_owned();
    let g_ceiling_str = g_ceiling.to_string_lossy().into_owned();
    let l_env = [("GIT_CEILING_DIRECTORIES", l_ceiling_str.as_str())];
    let g_env = [("GIT_CEILING_DIRECTORIES", g_ceiling_str.as_str())];

    // DFP-18 AC1: GIT_CEILING_DIRECTORIES blocks parent repo discovery from below
    // ceiling, while starting AT the ceiling directory still finds the parent repo.
    let l_rev_below = diff_p7_run_libra(&["rev-parse", "--show-toplevel"], &l_outside, &l_env);
    assert!(
        !l_rev_below.status.success(),
        "ceiling must make test-outside/non/git outside any repo"
    );
    let l_rev_at = diff_p7_run_libra(&["rev-parse", "--show-toplevel"], &l_ceiling, &l_env);
    assert_cli_success(&l_rev_at, "cwd == ceiling still discovers parent repo");

    // DFP-18 AC3: 0-arg, 1-arg, and `--staged` outside-repo diff still exit 128.
    for (label, args) in [
        ("0-arg outside diff", vec!["diff"]),
        ("1-arg outside diff", vec!["diff", "a"]),
        (
            "staged 2-arg outside diff",
            vec!["diff", "--staged", "a", "extra-space"],
        ),
    ] {
        let out = diff_p7_run_libra(&args, &l_outside, &l_env);
        assert_eq!(
            out.status.code(),
            Some(128),
            "DFP-18 AC3 {label} must exit 128, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("not a libra repository"),
            "DFP-18 AC3 {label} expected NotInRepo stderr, got:\n{stderr}"
        );
    }

    // DFP-18 AC2/AC4 (`t4035#17`, `t4035#19`) & DFP-19 AC1 (`t4035#21`):
    // implicit two-path `--no-index` with `--quiet` and whitespace flags.
    let quiet_cases: &[(&str, &[&str], i32)] = &[
        // TC-1327 (`t4035#17`, #849 Comment #4)
        (
            "t4035#17 equal",
            &["diff", "--quiet", "a", "matching-file"],
            0,
        ),
        (
            "t4035#17 differ",
            &["diff", "--quiet", "a", "extra-space"],
            1,
        ),
        (
            "t4035#17 dashdash differ",
            &["diff", "--quiet", "--", "a", "extra-space"],
            1,
        ),
        // TC-1257 (`t4035#19`, #849 Comment #2)
        (
            "t4035#19 ignore-space-at-eol trailing-space",
            &[
                "diff",
                "--quiet",
                "--ignore-space-at-eol",
                "a",
                "trailing-space",
            ],
            0,
        ),
        (
            "t4035#19 ignore-space-at-eol extra-space",
            &[
                "diff",
                "--quiet",
                "--ignore-space-at-eol",
                "a",
                "extra-space",
            ],
            1,
        ),
        // TC-1241 (`t4035#21`, #850 Body)
        (
            "t4035#21 ignore-all-space trailing-space",
            &[
                "diff",
                "--quiet",
                "--ignore-all-space",
                "a",
                "trailing-space",
            ],
            0,
        ),
        (
            "t4035#21 ignore-all-space extra-space",
            &["diff", "--quiet", "--ignore-all-space", "a", "extra-space"],
            0,
        ),
        (
            "t4035#21 ignore-all-space never-match",
            &["diff", "--quiet", "--ignore-all-space", "a", "never-match"],
            1,
        ),
    ];

    for &(label, args, expected_code) in quiet_cases {
        let l_out = diff_p7_run_libra(args, &l_outside, &l_env);
        let g_out = diff_p7_git(&g_outside, args, &g_env);
        assert_eq!(
            l_out.status.code(),
            Some(expected_code),
            "{label}: libra exit mismatch; stderr={}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        assert_eq!(
            g_out.status.code(),
            Some(expected_code),
            "{label}: git exit mismatch; stderr={}",
            String::from_utf8_lossy(&g_out.stderr)
        );
        assert!(
            l_out.stdout.is_empty(),
            "{label}: libra stdout must be empty, got: {}",
            String::from_utf8_lossy(&l_out.stdout)
        );
        assert!(
            l_out.stderr.is_empty(),
            "{label}: libra stderr must be empty, got: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
    }

    // Non-quiet implicit two-path diff outside repo emits unified patch and exits 1.
    let l_patch = diff_p7_run_libra(&["diff", "a", "never-match"], &l_outside, &l_env);
    assert_eq!(l_patch.status.code(), Some(1));
    assert!(l_patch.stderr.is_empty());
    let patch_text = String::from_utf8_lossy(&l_patch.stdout);
    assert!(
        patch_text.contains("-1 2\n+1 3\n"),
        "expected unified diff body, got:\n{patch_text}"
    );

    // Also verify from a standalone non-repo tempdir without GIT_CEILING_DIRECTORIES.
    let standalone = tempdir().expect("standalone non-repo dir");
    fs::write(standalone.path().join("left"), "alpha\n").expect("write left");
    fs::write(standalone.path().join("right"), "alpha \n").expect("write right");
    let l_plain = diff_p7_run_libra(
        &["diff", "--quiet", "left", "right"],
        standalone.path(),
        &[],
    );
    let l_ws = diff_p7_run_libra(
        &["diff", "--quiet", "--ignore-all-space", "left", "right"],
        standalone.path(),
        &[],
    );
    let l_zero = diff_p7_run_libra(&["diff"], standalone.path(), &[]);
    assert_eq!(l_plain.status.code(), Some(1));
    assert!(l_plain.stdout.is_empty() && l_plain.stderr.is_empty());
    assert_eq!(l_ws.status.code(), Some(0));
    assert!(l_ws.stdout.is_empty() && l_ws.stderr.is_empty());
    assert_eq!(l_zero.status.code(), Some(128));
}

/// GIC-10 (#817; TC-1106, TC-1108, TC-1110, TC-1116; `t/t4015-diff-whitespace.sh`
/// #75, #77, #79, #85): `libra config core.whitespace <negated-rule>` without `--`
/// persists negated whitespace rules and `libra diff --check` suppresses each
/// corresponding error while positive controls still exit 2 matching Git.
#[test]
fn issue_817_config_negated_core_whitespace_diff_check() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::write(root.join("x"), "").expect("seed empty x");
    }
    diff_p7_commit_pair(lp, gp, "init");

    // (label, content, positive_config, negated_config)
    let cases: &[(&str, &str, Option<&str>, &str)] = &[
        (
            "TC-1106 t4015#75 -trailing-space",
            "foo ();   \n",
            None,
            "-trailing-space",
        ),
        (
            "TC-1108 t4015#77 -space-before-tab",
            " \tfoo();\n",
            None,
            "-space-before-tab",
        ),
        (
            "TC-1110 t4015#79 -indent-with-non-tab",
            "        foo ();\n",
            Some("indent-with-non-tab"),
            "-indent-with-non-tab",
        ),
        (
            "TC-1116 t4015#85 -tab-in-indent",
            "\tfoo ();\n",
            Some("tab-in-indent"),
            "-tab-in-indent",
        ),
    ];

    for &(label, content, positive_cfg, negated_cfg) in cases {
        for root in [lp, gp] {
            fs::write(root.join("x"), content).expect("write x");
        }

        // Positive control: rule active -> `diff --check` exits 2 matching Git.
        if let Some(pos) = positive_cfg {
            assert_cli_success(
                &run_libra_command(&["config", "core.whitespace", pos], lp),
                &format!("{label} set positive {pos}"),
            );
            assert!(
                diff_p6_git(gp, &["config", "core.whitespace", pos])
                    .status
                    .success()
            );
        } else {
            let _ = run_libra_command(&["config", "--unset", "core.whitespace"], lp);
            let _ = diff_p6_git(gp, &["config", "--unset", "core.whitespace"]);
        }

        let l_pos = diff_p5_run_clean_env(&["diff", "--check"], lp);
        let g_pos = diff_p6_git(gp, &["diff", "--check"]);
        assert_eq!(
            l_pos.status.code(),
            Some(2),
            "{label} positive control libra must exit 2, stdout={}, stderr={}",
            String::from_utf8_lossy(&l_pos.stdout),
            String::from_utf8_lossy(&l_pos.stderr)
        );
        assert_eq!(g_pos.status.code(), Some(2), "{label} positive control git");
        assert_eq!(
            String::from_utf8_lossy(&l_pos.stdout),
            String::from_utf8_lossy(&g_pos.stdout),
            "{label} positive control stdout must match Git"
        );

        // Negated rule via bare `config core.whitespace <negated>` (NO `--` escape).
        let l_set = run_libra_command(&["config", "core.whitespace", negated_cfg], lp);
        assert_cli_success(&l_set, &format!("{label} libra config {negated_cfg}"));
        let g_set = diff_p6_git(gp, &["config", "core.whitespace", negated_cfg]);
        assert!(g_set.status.success(), "{label} git config {negated_cfg}");

        let l_neg = diff_p5_run_clean_env(&["diff", "--check"], lp);
        let g_neg = diff_p6_git(gp, &["diff", "--check"]);
        assert_eq!(
            l_neg.status.code(),
            Some(0),
            "{label} negated rule must exit 0; stdout={}, stderr={}",
            String::from_utf8_lossy(&l_neg.stdout),
            String::from_utf8_lossy(&l_neg.stderr)
        );
        assert_eq!(g_neg.status.code(), Some(0), "{label} git negated exit");
        assert!(
            l_neg.stdout.is_empty(),
            "{label} negated rule must emit empty stdout, got: {}",
            String::from_utf8_lossy(&l_neg.stdout)
        );
        assert!(
            l_neg.stderr.is_empty(),
            "{label} negated rule must emit empty stderr, got: {}",
            String::from_utf8_lossy(&l_neg.stderr)
        );
    }
}

/// DFP-06 (#807; `t4047-diff-dirstat.sh#13/#24`, `t4000-diff-format.sh#29-#39`):
/// verify `--dirstat=0 --cumulative [-M]`, `--dirstat-by-file --cumulative [-M]`,
/// reversed left-to-right option orders, and `--no-patch --$format` across all 11
/// diff output formats against Git byte-for-byte.
#[test]
fn dirstat_cumulative_and_by_file_t4047_and_no_patch_matrix() {
    let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap = diff_p5_readonly_snapshot(lp);

    let dirstat_cases: &[(&str, &[&str])] = &[
        // AC1 (TC-1222 / t4047#13): `--dirstat=0 --cumulative` plain and `-M`
        (
            "AC1 t4047#13 --dirstat=0 --cumulative",
            &["diff", "--dirstat=0", "--cumulative", "HEAD^..HEAD"],
        ),
        (
            "AC1 t4047#13 --dirstat=0 --cumulative -M",
            &["diff", "--dirstat=0", "--cumulative", "-M", "HEAD^..HEAD"],
        ),
        (
            "AC1 reversed --cumulative --dirstat=0",
            &["diff", "--cumulative", "--dirstat=0", "HEAD^..HEAD"],
        ),
        (
            "AC1 reversed --cumulative --dirstat=0 -M",
            &["diff", "--cumulative", "--dirstat=0", "-M", "HEAD^..HEAD"],
        ),
        // AC2 (TC-1229 / t4047#24): `--dirstat-by-file --cumulative` plain and `-M`
        (
            "AC2 t4047#24 --dirstat-by-file --cumulative",
            &["diff", "--dirstat-by-file", "--cumulative", "HEAD^..HEAD"],
        ),
        (
            "AC2 t4047#24 --dirstat-by-file --cumulative -M",
            &[
                "diff",
                "--dirstat-by-file",
                "--cumulative",
                "-M",
                "HEAD^..HEAD",
            ],
        ),
        (
            "AC2 reversed --cumulative --dirstat-by-file",
            &["diff", "--cumulative", "--dirstat-by-file", "HEAD^..HEAD"],
        ),
        (
            "AC2 reversed --cumulative --dirstat-by-file -M",
            &[
                "diff",
                "--cumulative",
                "--dirstat-by-file",
                "-M",
                "HEAD^..HEAD",
            ],
        ),
        // Left-to-right override ordering edge cases uncovered during DFP-06 audit.
        (
            "order --cumulative --dirstat=noncumulative",
            &[
                "diff",
                "--cumulative",
                "--dirstat=noncumulative",
                "HEAD^..HEAD",
            ],
        ),
        (
            "order --dirstat-by-file --dirstat=changes",
            &[
                "diff",
                "--dirstat-by-file",
                "--dirstat=changes",
                "HEAD^..HEAD",
            ],
        ),
    ];

    for (label, args) in dirstat_cases {
        let l_out = diff_p5_run_clean_env(args, lp);
        let g_out = diff_p6_git(gp, args);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success(), "{label} git failed");
        assert!(l_out.stderr.is_empty(), "{label} libra stderr non-empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-06 {label} must match Git byte-for-byte"
        );
    }

    // AC3 (TC-1064 / t4000#29-#39): `--no-patch --$format` matches `--$format`
    // across all 11 formats, and `--$format --no-patch` suppresses all output.
    let formats = [
        "--stat",
        "--raw",
        "--numstat",
        "--shortstat",
        "--summary",
        "--dirstat",
        "--cumulative",
        "--dirstat-by-file",
        "--patch-with-raw",
        "--patch-with-stat",
        "--compact-summary",
    ];
    for fmt in formats {
        let plain = diff_p5_run_clean_env(&["diff", fmt, "HEAD^..HEAD"], lp);
        let after_no_patch = diff_p5_run_clean_env(&["diff", "--no-patch", fmt, "HEAD^..HEAD"], lp);
        let cleared = diff_p5_run_clean_env(&["diff", fmt, "--no-patch", "HEAD^..HEAD"], lp);
        assert_cli_success(&plain, fmt);
        assert_cli_success(&after_no_patch, &format!("--no-patch {fmt}"));
        assert_cli_success(&cleared, &format!("{fmt} --no-patch"));
        assert!(
            !plain.stdout.is_empty(),
            "DFP-06 AC3 {fmt} must produce non-empty output"
        );
        assert_eq!(
            String::from_utf8_lossy(&after_no_patch.stdout),
            String::from_utf8_lossy(&plain.stdout),
            "DFP-06 AC3 --no-patch {fmt} must match {fmt}"
        );
        assert!(
            cleared.stdout.is_empty(),
            "DFP-06 AC3 {fmt} --no-patch must suppress output"
        );
    }

    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DFP-17 (#847; `t4047-diff-dirstat.sh#7/#11/#15`): verify attached `-X<param>`
/// forms (`-Xchanges,noncumulative,3`, `-X0`, `-X0,cumulative`) for plain, `-M`,
/// and `-C -C` invocations against Git byte-for-byte.
#[test]
fn dirstat_short_x_attached_params_with_renames_t4047() {
    let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap = diff_p5_readonly_snapshot(lp);

    let cases: &[(&str, &[&str])] = &[
        // AC1 (TC-1218 / t4047#7)
        (
            "AC1 t4047#7 -Xchanges,noncumulative,3",
            &["diff", "-Xchanges,noncumulative,3", "HEAD^..HEAD"],
        ),
        (
            "AC1 t4047#7 -Xchanges,noncumulative,3 -M",
            &["diff", "-Xchanges,noncumulative,3", "-M", "HEAD^..HEAD"],
        ),
        (
            "AC1 t4047#7 -Xchanges,noncumulative,3 -C -C",
            &[
                "diff",
                "-Xchanges,noncumulative,3",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
        // AC2 (TC-1221 / t4047#11)
        ("AC2 t4047#11 -X0", &["diff", "-X0", "HEAD^..HEAD"]),
        ("AC2 t4047#11 -X0 -M", &["diff", "-X0", "-M", "HEAD^..HEAD"]),
        (
            "AC2 t4047#11 -X0 -C -C",
            &["diff", "-X0", "-C", "-C", "HEAD^..HEAD"],
        ),
        // AC3 (TC-1224 / t4047#15)
        (
            "AC3 t4047#15 -X0,cumulative",
            &["diff", "-X0,cumulative", "HEAD^..HEAD"],
        ),
        (
            "AC3 t4047#15 -X0,cumulative -M",
            &["diff", "-X0,cumulative", "-M", "HEAD^..HEAD"],
        ),
        (
            "AC3 t4047#15 -X0,cumulative -C -C",
            &["diff", "-X0,cumulative", "-C", "-C", "HEAD^..HEAD"],
        ),
    ];

    for (label, args) in cases {
        let l_out = diff_p5_run_clean_env(args, lp);
        let g_out = diff_p6_git(gp, args);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success(), "{label} git failed");
        assert!(l_out.stderr.is_empty(), "{label} libra stderr non-empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-17 {label} must match Git byte-for-byte"
        );
    }

    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DFP-16 (#846; `t4047-diff-dirstat.sh#4/#5/#6/#8/#10/#14/#21/#22`) and
/// DFP-09 (#813; `t4047#2/#18/#19/#25/#27/#29/#32/#33/#34/#36`):
/// verify repeated `--dirstat` left-to-right accumulation and full `--dirstat` /
/// `--dirstat-by-file` / `--numstat` parity with plain, `-M`, and `-C -C`.
#[test]
fn dirstat_repeated_flags_and_copy_detection_t4047() {
    let (libra_repo, git_repo) = setup_t4047_dirstat_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();
    let snap = diff_p5_readonly_snapshot(lp);

    // Every DFP-16 case across plain, `-M`, and `-C -C`.
    let dfp16_prefixes: &[(&str, &[&str])] = &[
        ("t4047#4 --dirstat", &["--dirstat"]),
        ("t4047#5 -X", &["-X"]),
        (
            "t4047#6 --dirstat=changes,noncumulative,3",
            &["--dirstat=changes,noncumulative,3"],
        ),
        (
            "t4047#8 repeated --dirstat left-to-right",
            &[
                "--dirstat=files",
                "--dirstat=10",
                "--dirstat=cumulative",
                "--dirstat=changes",
                "--dirstat=noncumulative",
                "-X3",
            ],
        ),
        ("t4047#10 --dirstat=0", &["--dirstat=0"]),
        (
            "t4047#14 --dirstat=0,cumulative",
            &["--dirstat=0,cumulative"],
        ),
        ("t4047#21 --dirstat-by-file=10", &["--dirstat-by-file=10"]),
        ("t4047#22 --dirstat=files,10", &["--dirstat=files,10"]),
    ];

    let modes: &[(&str, &[&str])] = &[("plain", &[]), ("-M", &["-M"]), ("-C -C", &["-C", "-C"])];

    for &(base_label, flag_args) in dfp16_prefixes {
        for &(mode_label, mode_args) in modes {
            let mut argv = vec!["diff"];
            argv.extend_from_slice(flag_args);
            argv.extend_from_slice(mode_args);
            argv.push("HEAD^..HEAD");
            let label = format!("DFP-16 {base_label} ({mode_label})");
            let l_out = diff_p5_run_clean_env(&argv, lp);
            let g_out = diff_p6_git(gp, &argv);
            assert_cli_success(&l_out, &label);
            assert!(g_out.status.success(), "{label} git failed");
            assert!(
                l_out.stderr.is_empty(),
                "{label} libra stderr non-empty: {}",
                String::from_utf8_lossy(&l_out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
                "{label} must match Git byte-for-byte"
            );
        }
    }

    // DFP-09 Comments #1 & #4-#12 (`t4047#2/#18/#19/#25/#27/#29/#32/#33/#34/#36`)
    // with bare `-C -C HEAD^..HEAD` and `--find-copies-harder`.
    let dfp09_t4047_cases: &[(&str, &[&str])] = &[
        (
            "t4047#2 --numstat -C -C",
            &["diff", "--numstat", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047#2 --numstat --find-copies-harder",
            &["diff", "--numstat", "--find-copies-harder", "HEAD^..HEAD"],
        ),
        (
            "t4047#18 --dirstat=lines,0 -C -C",
            &["diff", "--dirstat=lines,0", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047#19 --dirstat=lines,0,cumulative -C -C",
            &[
                "diff",
                "--dirstat=lines,0,cumulative",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
        (
            "t4047#25 --dirstat=files,cumulative -C -C",
            &[
                "diff",
                "--dirstat=files,cumulative",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
        (
            "t4047#27 --dirstat-by-file=0 -C -C",
            &["diff", "--dirstat-by-file=0", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047#29 --dirstat=files,0 -C -C",
            &["diff", "--dirstat=files,0", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047#32 --dirstat-by-file=0,cumulative -C -C",
            &[
                "diff",
                "--dirstat-by-file=0,cumulative",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
        (
            "t4047#33 --dirstat=files,0,cumulative -C -C",
            &[
                "diff",
                "--dirstat=files,0,cumulative",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
        (
            "t4047#34 --dirstat-by-file -C -C",
            &["diff", "--dirstat-by-file", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047#36 --dirstat=files -C -C",
            &["diff", "--dirstat=files", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047 --dirstat=lines -C -C",
            &["diff", "--dirstat=lines", "-C", "-C", "HEAD^..HEAD"],
        ),
        (
            "t4047 --dirstat=lines,cumulative -C -C",
            &[
                "diff",
                "--dirstat=lines,cumulative",
                "-C",
                "-C",
                "HEAD^..HEAD",
            ],
        ),
    ];

    for &(label, argv) in dfp09_t4047_cases {
        let l_out = diff_p5_run_clean_env(argv, lp);
        let g_out = diff_p6_git(gp, argv);
        assert_cli_success(&l_out, label);
        assert!(g_out.status.success(), "{label} git failed");
        assert!(
            l_out.stderr.is_empty(),
            "{label} libra stderr non-empty: {}",
            String::from_utf8_lossy(&l_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-09 {label} must match Git byte-for-byte"
        );
    }

    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DFP-09 (#813): verify `-C` (modified sources), `-C -C` / `--find-copies-harder`
/// (unmodified sources), `-C<n>` threshold, `diff.renames=copies`, `-C`/`-M`/
/// `--no-renames` precedence, invalid `-C` score rejection, AND `t4016-diff-quote.sh`
/// #3/#4/#5 Git C-style path quoting (`core.quotePath` default `true` and `false`).
#[test]
fn diff_copy_detection_and_quote_path_t4016() {
    // Part 1: Copy detection matrix (`-C`, `-C -C`, `--find-copies-harder`, `-C95%`,
    // `diff.renames=copies`, `--stat`, `--summary`, `--raw`, `--name-status`, patch).
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        for root in [lp, gp] {
            fs::write(
                root.join("a.txt"),
                "alpha 1\nalpha 2\nalpha 3\nalpha 4\nalpha 5\n",
            )
            .expect("write a.txt");
            fs::write(
                root.join("b.txt"),
                "beta 1\nbeta 2\nbeta 3\nbeta 4\nbeta 5\n",
            )
            .expect("write b.txt");
            fs::write(
                root.join("c.txt"),
                "gamma 1\ngamma 2\ngamma 3\ngamma 4\ngamma 5\n",
            )
            .expect("write c.txt");
        }
        diff_p7_commit_pair(lp, gp, "init");

        for root in [lp, gp] {
            // Exact copy of modified a.txt -> a_copy.txt
            fs::copy(root.join("a.txt"), root.join("a_copy.txt")).expect("copy a");
            fs::write(
                root.join("a.txt"),
                "alpha 1\nalpha 2\nalpha 3\nalpha 4\nalpha 5\nMODIFIED\n",
            )
            .expect("mod a");
            // Exact and inexact copies of unmodified b.txt
            fs::copy(root.join("b.txt"), root.join("b_copy.txt")).expect("copy b");
            fs::write(
                root.join("b_copy2.txt"),
                "beta 1\nbeta 2\nbeta 3\nbeta 4\nbeta 5_chg\n",
            )
            .expect("copy b2");
            // Deleted c.txt renamed to c_ren.txt
            fs::copy(root.join("c.txt"), root.join("c_ren.txt")).expect("ren c");
            fs::remove_file(root.join("c.txt")).expect("rm c");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add");
        assert!(diff_p6_git(gp, &["add", "-A"]).status.success());

        let snap = diff_p5_readonly_snapshot(lp);
        let copy_cases: &[(&str, &[&str])] = &[
            (
                "-C --cached --name-status",
                &["diff", "-C", "--cached", "--name-status"],
            ),
            (
                "-C -C --cached --name-status",
                &["diff", "-C", "-C", "--cached", "--name-status"],
            ),
            (
                "--find-copies-harder --cached --name-status",
                &["diff", "--find-copies-harder", "--cached", "--name-status"],
            ),
            (
                "-C95% -C95% --cached --name-status",
                &["diff", "-C95%", "-C95%", "--cached", "--name-status"],
            ),
            (
                "-C --no-renames --cached --name-status",
                &["diff", "-C", "--no-renames", "--cached", "--name-status"],
            ),
            (
                "--no-renames -C --cached --name-status",
                &["diff", "--no-renames", "-C", "--cached", "--name-status"],
            ),
            (
                "-C -M --cached --name-status",
                &["diff", "-C", "-M", "--cached", "--name-status"],
            ),
            (
                "-M -C --cached --name-status",
                &["diff", "-M", "-C", "--cached", "--name-status"],
            ),
            (
                "-C -C --cached --stat --summary",
                &["diff", "-C", "-C", "--cached", "--stat", "--summary"],
            ),
            (
                "-C -C --cached --raw",
                &["diff", "-C", "-C", "--cached", "--raw"],
            ),
            ("-C -C --cached patch", &["diff", "-C", "-C", "--cached"]),
            (
                "-c diff.renames=copies --cached --name-status",
                &[
                    "-c",
                    "diff.renames=copies",
                    "diff",
                    "--cached",
                    "--name-status",
                ],
            ),
        ];

        for &(label, argv) in copy_cases {
            let l_out = diff_p5_run_clean_env(argv, lp);
            let g_out = diff_p6_git(gp, argv);
            assert_cli_success(&l_out, label);
            assert!(g_out.status.success(), "{label} git failed");
            assert!(l_out.stderr.is_empty(), "{label} stderr non-empty");
            assert_eq!(
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
                "DFP-09 copy {label} must match Git byte-for-byte"
            );
        }

        // Invalid `-C` score must fail with exit 129 (`LBR-CLI-002`).
        let bad = diff_p5_run_clean_env(&["diff", "-Cabc", "--cached"], lp);
        assert_eq!(bad.status.code(), Some(129));
        assert!(bad.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("find-copies"),
            "invalid -C score stderr: {}",
            String::from_utf8_lossy(&bad.stderr)
        );
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }

    // Part 2: `t4016-diff-quote.sh` #3/#4/#5 C-style path quoting (HT, LF, UTF-8).
    #[cfg(unix)]
    {
        let (libra_repo, git_repo) = diff_p6_init_pair();
        let lp = libra_repo.path();
        let gp = git_repo.path();

        let p0 = "pathname";
        let p1 = "pathname\twith HT";
        let p2 = "pathname\nwith LF";
        let p3 = "pathname\twith HT and\nLF";
        for root in [lp, gp] {
            for ext in ["0", "1", "2", "3"] {
                fs::write(
                    root.join(format!("{p0}.{ext}")),
                    format!("hello world {ext}\nline2\nline3\n"),
                )
                .expect("write seed");
            }
            fs::create_dir_all(root.join("dir")).expect("mkdir dir");
            fs::write(root.join("dir/old_sub"), "renamed\nline2\n").expect("write old_sub");
        }
        diff_p7_commit_pair(lp, gp, "init");

        for root in [lp, gp] {
            fs::rename(root.join(format!("{p0}.0")), root.join(format!("{p1}.0"))).expect("mv 0");
            fs::rename(root.join(format!("{p0}.1")), root.join(format!("{p2}.1"))).expect("mv 1");
            fs::rename(root.join(format!("{p0}.2")), root.join(format!("{p3}.2"))).expect("mv 2");
            fs::write(
                root.join(format!("{p0}.3")),
                "hello world 3\nline2\nline3\nextra\n",
            )
            .expect("mod 3");
            fs::rename(root.join("dir/old_sub"), root.join("dir/new\tsub")).expect("mv sub");
            fs::write(root.join("dir/sub\tfile"), "subfile\n").expect("write subfile");
            fs::write(root.join("café.txt"), "utf8\n").expect("write utf8");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add");
        assert!(diff_p6_git(gp, &["add", "-A"]).status.success());

        let snap = diff_p5_readonly_snapshot(lp);
        let quote_cases: &[(&str, &[&str])] = &[
            (
                "t4016#3 --summary -M HEAD",
                &["diff", "--summary", "-M", "HEAD"],
            ),
            (
                "t4016#4 --numstat -M HEAD",
                &["diff", "--numstat", "-M", "HEAD"],
            ),
            ("t4016#5 --stat -M HEAD", &["diff", "--stat", "-M", "HEAD"]),
            ("t4016 --raw -M HEAD", &["diff", "--raw", "-M", "HEAD"]),
            (
                "t4016 --name-only -M HEAD",
                &["diff", "--name-only", "-M", "HEAD"],
            ),
            (
                "t4016 --name-status -M HEAD",
                &["diff", "--name-status", "-M", "HEAD"],
            ),
            ("t4016 patch -M HEAD", &["diff", "-M", "HEAD"]),
            (
                "t4016 -z --name-only -M HEAD (unquoted)",
                &["diff", "-z", "--name-only", "-M", "HEAD"],
            ),
            (
                "t4016 -z --name-status -M HEAD (unquoted)",
                &["diff", "-z", "--name-status", "-M", "HEAD"],
            ),
            (
                "t4016 -z --numstat -M HEAD (unquoted)",
                &["diff", "-z", "--numstat", "-M", "HEAD"],
            ),
            (
                "core.quotePath=false --name-only -M HEAD",
                &[
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--name-only",
                    "-M",
                    "HEAD",
                ],
            ),
            (
                "core.quotePath=false --stat -M HEAD",
                &["-c", "core.quotePath=false", "diff", "--stat", "-M", "HEAD"],
            ),
            (
                "core.quotePath=false --summary -M HEAD",
                &[
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--summary",
                    "-M",
                    "HEAD",
                ],
            ),
        ];

        for &(label, argv) in quote_cases {
            let l_out = diff_p5_run_clean_env(argv, lp);
            let g_out = diff_p6_git(gp, argv);
            assert_cli_success(&l_out, label);
            assert!(g_out.status.success(), "{label} git failed");
            assert!(l_out.stderr.is_empty(), "{label} stderr non-empty");
            assert_eq!(
                l_out.stdout,
                g_out.stdout,
                "DFP-09 quote {label} must match Git byte-for-byte:\nlibra:\n{}\ngit:\n{}",
                String::from_utf8_lossy(&l_out.stdout),
                String::from_utf8_lossy(&g_out.stdout),
            );
        }
        assert_eq!(diff_p5_readonly_snapshot(lp), snap);
    }
}

/// DFP-12 (#827; `t4001-diff-rename.sh#15` / TC-1150): verify `-l <n>` rename/copy
/// limit enforcement and Git-compatible stderr warnings in `-C -C` copy detection
/// (exact copies always preserved; degradation to modified sources vs full skip;
/// `-l 0` / `-l -1` unlimited; invalid `-l abc` rejected exit 129).
#[test]
fn diff_copy_detection_rename_limit_t4001() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        for i in 1..=5 {
            fs::write(
                root.join(format!("path{i}")),
                format!("common header {i}\nline two {i}\nline three {i}\nline four {i}\nline five {i}\n"),
            )
            .expect("write pathN");
        }
    }
    diff_p7_commit_pair(lp, gp, "init");

    for root in [lp, gp] {
        // Exact copy of path1 -> new-path while modifying path1
        fs::copy(root.join("path1"), root.join("new-path")).expect("copy path1");
        fs::write(
            root.join("path1"),
            "common header 1\nline two 1\nline three 1\nline four 1\nline five 1\nmodified\n",
        )
        .expect("modify path1");
        // Inexact copies of unmodified path2..path5 (5 sources x 4 inexact dests = 20 > 4^2 = 16)
        for i in 2..=5 {
            fs::write(
                root.join(format!("copy{i}")),
                format!("common header {i}\nline two {i}\nline three {i}\nline four {i}\nchanged five {i}\n"),
            )
            .expect("write copyN");
        }
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add");
    assert!(diff_p6_git(gp, &["add", "-A"]).status.success());

    let snap = diff_p5_readonly_snapshot(lp);

    // AC1a (`t4001#15`): `-l 4 -C -C --cached --name-status` degrades to modified
    // sources, preserves exact `C100\tpath1\tnew-path` + `M\tpath1`, and warns on stderr.
    let l_l4 = diff_p5_run_clean_env(
        &["diff", "-l", "4", "-C", "-C", "--cached", "--name-status"],
        lp,
    );
    let g_l4 = diff_p6_git(
        gp,
        &["diff", "-l", "4", "-C", "-C", "--cached", "--name-status"],
    );
    assert_cli_success(&l_l4, "DFP-12 -l 4 -C -C");
    assert!(g_l4.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_l4.stdout),
        String::from_utf8_lossy(&g_l4.stdout),
        "DFP-12 -l 4 -C -C stdout must match Git byte-for-byte"
    );
    let l4_err = String::from_utf8_lossy(&l_l4.stderr);
    assert!(
        l4_err.contains("warning:") && l4_err.contains("diff.renameLimit"),
        "DFP-12 -l 4 -C -C must warn with diff.renameLimit: {l4_err}"
    );
    assert_eq!(
        l4_err,
        String::from_utf8_lossy(&g_l4.stderr),
        "DFP-12 -l 4 -C -C stderr must match Git"
    );

    // AC1b: `-l 1 -C -C` skips even modified-source inexact detection, still keeps
    // exact `C100\tpath1\tnew-path`, and emits exhaustive skip warning.
    let l_l1 = diff_p5_run_clean_env(
        &["diff", "-l", "1", "-C", "-C", "--cached", "--name-status"],
        lp,
    );
    let g_l1 = diff_p6_git(
        gp,
        &["diff", "-l", "1", "-C", "-C", "--cached", "--name-status"],
    );
    assert_cli_success(&l_l1, "DFP-12 -l 1 -C -C");
    assert!(g_l1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_l1.stdout),
        String::from_utf8_lossy(&g_l1.stdout),
        "DFP-12 -l 1 -C -C stdout must match Git byte-for-byte"
    );
    assert_eq!(
        String::from_utf8_lossy(&l_l1.stderr),
        String::from_utf8_lossy(&g_l1.stderr),
        "DFP-12 -l 1 -C -C stderr must match Git"
    );

    // AC2: `-l 0` and `-l -1` disable the limit and detect all 5 copies with empty stderr.
    let g_l0 = diff_p6_git(
        gp,
        &["diff", "-l", "0", "-C", "-C", "--cached", "--name-status"],
    );
    assert!(g_l0.status.success());
    for limit_arg in ["0", "-1"] {
        let l_unlim = diff_p5_run_clean_env(
            &[
                "diff",
                "-l",
                limit_arg,
                "-C",
                "-C",
                "--cached",
                "--name-status",
            ],
            lp,
        );
        assert_cli_success(&l_unlim, &format!("DFP-12 -l {limit_arg} -C -C"));
        assert!(
            l_unlim.stderr.is_empty(),
            "DFP-12 -l {limit_arg} stderr must be empty"
        );
        assert_eq!(
            String::from_utf8_lossy(&l_unlim.stdout),
            String::from_utf8_lossy(&g_l0.stdout),
            "DFP-12 -l {limit_arg} -C -C stdout must match Git"
        );
    }

    // Invalid `-l abc` still exits 129 (`LBR-CLI-002`).
    let l_bad = diff_p5_run_clean_env(
        &["diff", "-l", "abc", "-C", "-C", "--cached", "--name-status"],
        lp,
    );
    assert_eq!(l_bad.status.code(), Some(129));
    assert!(l_bad.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&l_bad.stderr).contains("LBR-CLI-002"),
        "DFP-12 invalid -l stderr: {}",
        String::from_utf8_lossy(&l_bad.stderr)
    );

    assert_eq!(diff_p5_readonly_snapshot(lp), snap);
}

/// DFP-10 (#818; `t4015-diff-whitespace.sh#86-#89` / TC-1117..TC-1120):
/// verify `core.whitespace=tab-in-indent` (tabs, tabs+spaces, `tabwidth=1`),
/// fatal exit 128 on conflicting `tab-in-indent,indent-with-non-tab` (via both
/// `core.whitespace` and `.gitattributes`, across `--check`, `--color`, and plain
/// `diff`), and non-conflict negated controls.
#[test]
fn diff_check_tab_in_indent_and_conflict_t4015() {
    let (libra_repo, git_repo) = diff_p6_init_pair();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::write(root.join("x"), "").expect("seed empty x");
    }
    diff_p7_commit_pair(lp, gp, "init");

    // AC1 & AC2: t4015#86, #87, #88 (`tab-in-indent`, `tab-in-indent,tabwidth=1`).
    let positive_cases: &[(&str, &str, &str)] = &[
        ("TC-1117 t4015#86 tabs", "tab-in-indent", "\tfoo ();\n"),
        (
            "TC-1118 t4015#87 tabs+spaces",
            "tab-in-indent",
            "\t                foo ();\n",
        ),
        (
            "TC-1119 t4015#88 tabwidth=1",
            "tab-in-indent,tabwidth=1",
            "\t                foo ();\n",
        ),
    ];

    for &(label, cfg, content) in positive_cases {
        for root in [lp, gp] {
            fs::write(root.join("x"), content).expect("write x");
        }
        let l_out = diff_p5_run_clean_env(
            &["-c", &format!("core.whitespace={cfg}"), "diff", "--check"],
            lp,
        );
        let g_out = diff_p6_git(
            gp,
            &["-c", &format!("core.whitespace={cfg}"), "diff", "--check"],
        );
        assert_eq!(l_out.status.code(), Some(2), "{label} libra exit 2");
        assert_eq!(g_out.status.code(), Some(2), "{label} git exit 2");
        assert!(l_out.stderr.is_empty(), "{label} libra stderr empty");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-10 {label} must match Git byte-for-byte"
        );
    }

    // AC3 (TC-1120 / t4015#89): conflicting `tab-in-indent,indent-with-non-tab`
    // fails fatally with exit 128 even on clean line `"foo ();\n"`.
    for root in [lp, gp] {
        fs::write(root.join("x"), "foo ();\n").expect("write clean x");
    }
    let snap = diff_p5_readonly_snapshot(lp);
    for diff_args in [
        &["diff", "--check"][..],
        &["diff", "--color=always"][..],
        &["diff"][..],
    ] {
        let mut argv = vec!["-c", "core.whitespace=tab-in-indent,indent-with-non-tab"];
        argv.extend_from_slice(diff_args);
        let l_err = diff_p5_run_clean_env(&argv, lp);
        let g_err = diff_p6_git(gp, &argv);
        assert_eq!(l_err.status.code(), Some(128), "libra {argv:?} exit 128");
        assert_eq!(g_err.status.code(), Some(128), "git {argv:?} exit 128");
        assert!(l_err.stdout.is_empty(), "libra {argv:?} stdout empty");
        let stderr = String::from_utf8_lossy(&l_err.stderr);
        assert!(
            stderr.contains("cannot enforce both tab-in-indent and indent-with-non-tab"),
            "DFP-10 {argv:?} missing conflict message: {stderr}"
        );
    }

    // Negated non-conflict controls must succeed with exit 0 on clean line.
    for cfg in [
        "-tab-in-indent,indent-with-non-tab",
        "tab-in-indent,-indent-with-non-tab",
        "tab-in-indent,indent-with-non-tab,-tab-in-indent",
    ] {
        let l_ok = diff_p5_run_clean_env(
            &["-c", &format!("core.whitespace={cfg}"), "diff", "--check"],
            lp,
        );
        assert_eq!(
            l_ok.status.code(),
            Some(0),
            "DFP-10 non-conflict {cfg} must exit 0, stderr={}",
            String::from_utf8_lossy(&l_ok.stderr)
        );
        assert!(l_ok.stdout.is_empty() && l_ok.stderr.is_empty());
    }
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    // `.gitattributes` conflicting rule also fails exit 128 across check/color/plain.
    for root in [lp, gp] {
        fs::write(
            root.join(".gitattributes"),
            "x whitespace=tab-in-indent,indent-with-non-tab\n",
        )
        .expect("write conflicting .gitattributes");
    }
    for diff_args in [
        &["diff", "--check"][..],
        &["diff", "--color=always"][..],
        &["diff"][..],
    ] {
        let l_err = diff_p5_run_clean_env(diff_args, lp);
        let g_err = diff_p6_git(gp, diff_args);
        assert_eq!(
            l_err.status.code(),
            Some(128),
            "libra .gitattributes {diff_args:?} exit 128"
        );
        assert_eq!(g_err.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&l_err.stderr)
                .contains("cannot enforce both tab-in-indent and indent-with-non-tab"),
            "DFP-10 .gitattributes {diff_args:?} stderr: {}",
            String::from_utf8_lossy(&l_err.stderr)
        );
    }

    // `.gitattributes` overriding `core.whitespace=tab-in-indent` with
    // `whitespace=indent-with-non-tab` must NOT conflict.
    for root in [lp, gp] {
        fs::write(
            root.join(".gitattributes"),
            "x whitespace=indent-with-non-tab\n",
        )
        .expect("write override .gitattributes");
    }
    let l_ovr = diff_p5_run_clean_env(
        &["-c", "core.whitespace=tab-in-indent", "diff", "--check"],
        lp,
    );
    let g_ovr = diff_p6_git(
        gp,
        &["-c", "core.whitespace=tab-in-indent", "diff", "--check"],
    );
    assert_eq!(l_ovr.status.code(), Some(0));
    assert_eq!(g_ovr.status.code(), Some(0));
    assert!(l_ovr.stdout.is_empty() && l_ovr.stderr.is_empty());
}

fn commit_diff_fixture(root: &Path, files: &[(&str, &str)]) {
    for (name, content) in files {
        fs::write(root.join(name), content).expect("write diff fixture");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "libra add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fixture", "--no-verify"], root),
        "libra commit",
    );
}

/// DFP-14 (#840; `t4015-diff-whitespace.sh#106` / TC-1190): check incomplete
/// lines in new, old and context lines, including disabling the rule.
#[test]
fn ws_error_highlight_incomplete_line_t4015() {
    let libra_repo = tempdir().expect("libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    commit_diff_fixture(lp, &[("x", "0. blank-at-eol \n1. blank-at-eol \n")]);

    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "core.whitespace",
                "blank-at-eol,incomplete-line",
            ],
            lp,
        ),
        "libra config core.whitespace",
    );
    fs::write(
        lp.join("x"),
        "0. blank-at-eol \n1. still-blank-at-eol \n2. and a new line \n3. and more",
    )
    .expect("edit x");

    // Git 2.52 silently ignores incomplete-line. Pin Git 2.56.0 stdout,
    // including the exact ANSI resets and spaces around the EOF marker (#1446).
    let check = |args: &[&str], code: i32, expected: &str| {
        let out = diff_p7_run_libra(args, lp, &[]);
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {:?}", out.stderr);
        assert_eq!(out.stdout, expected.as_bytes(), "t4015#106 {args:?}");
    };
    let snap = diff_p5_readonly_snapshot(lp);
    let header = concat!(
        "\x1b[1mdiff --git a/x b/x\x1b[m\n",
        "\x1b[1mindex d0233a2..b6a3cd5 100644\x1b[m\n",
        "\x1b[1m--- a/x\x1b[m\n\x1b[1m+++ b/x\x1b[m\n",
        "\x1b[36m@@ -1,2 +1,4 @@\x1b[m\n",
    );
    let context = " 0. blank-at-eol \x1b[m\n";
    let highlighted_context = " \x1b[m0. blank-at-eol\x1b[m\x1b[41m \x1b[m\n";
    let old = "\x1b[31m-1. blank-at-eol \x1b[m\n";
    let highlighted_old = "\x1b[31m-\x1b[m\x1b[31m1. blank-at-eol\x1b[m\x1b[41m \x1b[m\n";
    let highlighted_new = concat!(
        "\x1b[32m+\x1b[m\x1b[32m1. still-blank-at-eol\x1b[m\x1b[41m \x1b[m\n",
        "\x1b[32m+\x1b[m\x1b[32m2. and a new line\x1b[m\x1b[41m \x1b[m\n",
        "\x1b[32m+\x1b[m\x1b[32m3. and more\x1b[m\n",
        "\x1b[41m\\ No newline at end of file\x1b[m\n",
    );
    let new = concat!(
        "\x1b[32m+1. still-blank-at-eol \x1b[m\n",
        "\x1b[32m+2. and a new line \x1b[m\n",
        "\x1b[32m+3. and more\x1b[m\n",
        "\\ No newline at end of file\x1b[m\n",
    );
    for (mode, body) in [
        (
            "default,old",
            format!("{context}{highlighted_old}{highlighted_new}"),
        ),
        (
            "all",
            format!("{highlighted_context}{highlighted_old}{highlighted_new}"),
        ),
        ("none", format!("{context}{old}{new}")),
        ("default", format!("{context}{old}{highlighted_new}")),
    ] {
        check(
            &[
                "diff",
                "--color=always",
                &format!("--ws-error-highlight={mode}"),
            ],
            0,
            &format!("{header}{body}"),
        );
    }
    check(
        &["diff", "--check"],
        2,
        concat!(
            "x:2: trailing whitespace.\n+1. still-blank-at-eol \n",
            "x:3: trailing whitespace.\n+2. and a new line \n",
            "x:4: no newline at the end of file.\n",
        ),
    );
    check(
        &[
            "-c",
            "core.whitespace=-blank-at-eol,-incomplete-line",
            "diff",
            "--check",
        ],
        0,
        "",
    );
    assert_eq!(diff_p5_readonly_snapshot(lp), snap);

    commit_diff_fixture(lp, &[("y", "a\nb")]);
    fs::write(lp.join("y"), "a_changed\nb").expect("edit y context");
    let context_patch = concat!(
        "\x1b[1mdiff --git a/y b/y\x1b[m\n",
        "\x1b[1mindex 0a207c0..bc74418 100644\x1b[m\n",
        "\x1b[1m--- a/y\x1b[m\n\x1b[1m+++ b/y\x1b[m\n",
        "\x1b[36m@@ -1,2 +1,2 @@\x1b[m\n",
        "\x1b[31m-\x1b[m\x1b[31ma\x1b[m\n",
        "\x1b[32m+\x1b[m\x1b[32ma_changed\x1b[m\n",
    );
    for (mode, tail) in [
        (
            "all",
            " \x1b[mb\x1b[m\n\x1b[41m\\ No newline at end of file\x1b[m\n",
        ),
        (
            "default,old",
            " b\x1b[m\n\\ No newline at end of file\x1b[m\n",
        ),
    ] {
        check(
            &[
                "diff",
                "--color=always",
                &format!("--ws-error-highlight={mode}"),
                "--",
                "y",
            ],
            0,
            &format!("{context_patch}{tail}"),
        );
    }
    check(&["diff", "--check", "--", "y"], 0, "");

    fs::write(lp.join("y"), "a\nb_changed ").expect("edit y old+new");
    check(
        &[
            "diff",
            "--color=always",
            "--ws-error-highlight=default,old",
            "--",
            "y",
        ],
        0,
        concat!(
            "\x1b[1mdiff --git a/y b/y\x1b[m\n",
            "\x1b[1mindex 0a207c0..5b5bb53 100644\x1b[m\n",
            "\x1b[1m--- a/y\x1b[m\n\x1b[1m+++ b/y\x1b[m\n",
            "\x1b[36m@@ -1,2 +1,2 @@\x1b[m\n",
            " a\x1b[m\n\x1b[31m-\x1b[m\x1b[31mb\x1b[m\n",
            "\x1b[41m\\ No newline at end of file\x1b[m\n",
            "\x1b[32m+\x1b[m\x1b[32mb_changed\x1b[m\x1b[41m \x1b[m\n",
            "\x1b[41m\\ No newline at end of file\x1b[m\n",
        ),
    );
    check(
        &["diff", "--check", "--", "y"],
        2,
        "y:2: trailing whitespace.\n+b_changed \ny:2: no newline at the end of file.\n",
    );
}

/// DFP-04 AC1-AC4 (TC-1083 / TC-1135 / TC-1185; `t4031-diff-rewrite-binary.sh#4/#5/#6`):
/// `-B` binary rewrite emits `dissimilarity index` + `GIT binary patch` (`--binary`),
/// `-\t-\t<file>` + ` rewrite <file>` (`--numstat --summary`), and `Bin` +
/// `0 insertions(+), 0 deletions(-)` + ` rewrite <file>` (`--stat --summary`),
/// plus explicit `-B<n>[/<m>]` thresholds.
#[test]
fn break_rewrites_binary_and_summary_t4031() {
    let libra_repo = tempdir().expect("libra t4031");
    let git_repo = tempdir().expect("git t4031");
    let lp = libra_repo.path();
    let gp = git_repo.path();
    diff_p7_init_pair(lp, gp);

    let old_bin: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
    let new_bin: Vec<u8> = (0u8..=255).rev().cycle().take(1024).collect();

    for root in [lp, gp] {
        fs::write(root.join("file"), &old_bin).expect("write old bin");
    }
    diff_p7_commit_pair(lp, gp, "init bin");
    for root in [lp, gp] {
        fs::write(root.join("file"), &new_bin).expect("write new bin");
    }

    // AC2 (t4031#4 / TC-1185): `diff -B --binary` emits BOTH `dissimilarity index` and `GIT binary patch`.
    let l_bin = diff_p7_run_libra(&["diff", "-B", "--binary"], lp, &[]);
    assert_cli_success(&l_bin, "diff -B --binary");
    let l_bin_s = String::from_utf8_lossy(&l_bin.stdout);
    assert!(
        l_bin_s.contains("dissimilarity index 100%\n"),
        "DFP-04 AC2 missing dissimilarity index:\n{l_bin_s}"
    );
    assert!(
        l_bin_s.contains("GIT binary patch\n"),
        "DFP-04 AC2 missing GIT binary patch:\n{l_bin_s}"
    );

    // AC3 (t4031#5 / TC-1083): `diff -B --numstat --summary` matches Git byte-for-byte.
    let l_num = diff_p7_run_libra(&["diff", "-B", "--numstat", "--summary"], lp, &[]);
    let g_num = diff_p7_git(gp, &["diff", "-B", "--numstat", "--summary"], &[]);
    assert_cli_success(&l_num, "diff -B --numstat --summary");
    assert!(g_num.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_num.stdout),
        String::from_utf8_lossy(&g_num.stdout),
        "DFP-04 AC3 --numstat --summary must match Git"
    );

    // AC4 (t4031#6 / TC-1135): `diff -B --stat --summary` matches Git byte-for-byte.
    let l_stat = diff_p7_run_libra(&["diff", "-B", "--stat", "--summary"], lp, &[]);
    let g_stat = diff_p7_git(gp, &["diff", "-B", "--stat", "--summary"], &[]);
    assert_cli_success(&l_stat, "diff -B --stat --summary");
    assert!(g_stat.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_stat.stdout),
        String::from_utf8_lossy(&g_stat.stdout),
        "DFP-04 AC4 --stat --summary must match Git"
    );

    // AC1: partial binary rewrite controlled by explicit `-B/40%` vs `-B/60%` and `--raw`.
    let mut partial_bin = old_bin[..512].to_vec();
    partial_bin.extend_from_slice(&new_bin[..512]);
    for root in [lp, gp] {
        fs::write(root.join("file"), &partial_bin).expect("write partial bin");
    }
    for argv in [
        &["diff", "-B/40%", "--stat", "--summary"][..],
        &["diff", "-B/60%", "--stat", "--summary"][..],
        &["diff", "-B40%/40%", "--raw"][..],
    ] {
        let l_out = diff_p7_run_libra(argv, lp, &[]);
        let g_out = diff_p7_git(gp, argv, &[]);
        assert_cli_success(&l_out, &format!("{argv:?}"));
        assert!(g_out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-04 AC1 {argv:?} must match Git"
        );
    }
}

/// DFP-07 AC2 & AC3 (TC-1072 / TC-1073; `t4038-diff-combined.sh#7-#9`):
/// Build 40 trees with `libra mktree` and verify 4-tree (`^::::[^:]`) and
/// 40-tree (`^:{40}[^:]`) `libra diff --cc --raw` match Git byte-for-byte.
#[test]
fn combined_raw_four_and_forty_trees_with_mktree_t4038() {
    use std::{io::Write as _, process::Stdio};

    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

    let run_stdin = |bin: &str, args: &[&str], cwd: &Path, input: &[u8]| -> std::process::Output {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if bin == GIT_BIN {
            cmd.env("GIT_CONFIG_GLOBAL", DEV_NULL)
                .env("GIT_CONFIG_SYSTEM", DEV_NULL);
        } else {
            cmd.env("LIBRA_TEST", "1")
                .env_remove("LIBRA_ERROR_JSON")
                .env_remove("LIBRA_FINE_EXIT_CODES");
        }
        let mut child = cmd.spawn().expect("spawn");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input).expect("write stdin");
        }
        child.wait_with_output().expect("wait")
    };

    let libra_repo = tempdir().expect("libra t4038");
    let git_repo = tempdir().expect("git t4038");
    let lp = libra_repo.path();
    let gp = git_repo.path();
    diff_p7_init_pair(lp, gp);

    let bin = env!("CARGO_BIN_EXE_libra");
    let make_blob = |dir: &Path, use_git: bool, content: &str| -> String {
        let out = run_stdin(
            if use_git { GIT_BIN } else { bin },
            &["hash-object", "-w", "--stdin"],
            dir,
            content.as_bytes(),
        );
        assert!(out.status.success(), "hash-object failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let make_tree = |dir: &Path, use_git: bool, blob: &str| -> String {
        let spec = format!("100644 blob {blob}\tshared.txt\n");
        let out = run_stdin(
            if use_git { GIT_BIN } else { bin },
            &["mktree"],
            dir,
            spec.as_bytes(),
        );
        assert!(
            out.status.success(),
            "mktree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let base_blob_l = make_blob(lp, false, "merged-result\n");
    let base_blob_g = make_blob(gp, true, "merged-result\n");
    assert_eq!(base_blob_l, base_blob_g);
    let base_tree_l = make_tree(lp, false, &base_blob_l);
    let base_tree_g = make_tree(gp, true, &base_blob_g);
    assert_eq!(base_tree_l, base_tree_g);

    let mut parent_trees = Vec::with_capacity(40);
    for i in 1..=40 {
        let content = format!("parent-{i:02}\n");
        let bl = make_blob(lp, false, &content);
        let bg = make_blob(gp, true, &content);
        assert_eq!(bl, bg);
        let tl = make_tree(lp, false, &bl);
        let tg = make_tree(gp, true, &bg);
        assert_eq!(tl, tg);
        parent_trees.push(tl);
    }

    // 4-parent combined diff (`^::::[^:]`, TC-1072 / t4038#8).
    let mut args4 = vec!["diff", "--cc", "--raw", base_tree_l.as_str()];
    for t in &parent_trees[..4] {
        args4.push(t.as_str());
    }
    let l4 = diff_p7_run_libra(&args4, lp, &[]);
    let g4 = diff_p7_git(gp, &args4, &[]);
    assert_cli_success(&l4, "4-tree diff --cc --raw");
    assert!(g4.status.success());
    let l4_s = String::from_utf8_lossy(&l4.stdout);
    assert!(
        l4_s.starts_with("::::100644"),
        "expected 4 colons, got: {l4_s}"
    );
    assert!(!l4_s.starts_with(":::::"), "must not have 5 colons: {l4_s}");
    assert_eq!(l4_s, String::from_utf8_lossy(&g4.stdout));

    // 40-parent combined diff (`^:{40}[^:]`, TC-1073 / t4038#9).
    let mut args40 = vec!["diff", "--cc", "--raw", base_tree_l.as_str()];
    for t in &parent_trees {
        args40.push(t.as_str());
    }
    let l40 = diff_p7_run_libra(&args40, lp, &[]);
    let g40 = diff_p7_git(gp, &args40, &[]);
    assert_cli_success(&l40, "40-tree diff --cc --raw");
    assert!(g40.status.success());
    let l40_s = String::from_utf8_lossy(&l40.stdout);
    let colons40 = ":".repeat(40);
    assert!(
        l40_s.starts_with(&format!("{colons40}100644")),
        "expected 40 colons, got: {l40_s}"
    );
    assert_eq!(l40_s, String::from_utf8_lossy(&g40.stdout));
}

/// DFP-11 AC1-AC3 (TC-1143 / TC-1145; `t4056-diff-order.sh#7/#11/#16/#17`):
/// `-O <fifo>` reads orderfile patterns from a Unix named pipe without rejecting
/// it, rejects directories cleanly, and applies `-O` to 3-revision combine-diff
/// `HEAD HEAD^ HEAD^2` (`--name-only` and `--raw`).
#[test]
fn orderfile_fifo_and_combine_diff_t4056() {
    let libra_repo = tempdir().expect("libra t4056");
    let git_repo = tempdir().expect("git t4056");
    let lp = libra_repo.path();
    let gp = git_repo.path();
    diff_p7_init_pair(lp, gp);

    // Base commit with a, b, c, d.
    for root in [lp, gp] {
        for f in ["a", "b", "c", "d"] {
            fs::write(root.join(f), "base\n").expect("write base");
        }
    }
    diff_p7_commit_pair(lp, gp, "base");

    // Side branch modifying all 4 files.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], lp),
        "libra switch side",
    );
    assert!(
        diff_p7_git(gp, &["checkout", "-q", "-b", "side"], &[])
            .status
            .success()
    );
    for root in [lp, gp] {
        for f in ["a", "b", "c", "d"] {
            fs::write(root.join(f), "side\n").expect("write side");
        }
    }
    diff_p7_commit_pair(lp, gp, "side");

    // Main branch modifying all 4 files differently.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], lp),
        "libra switch main",
    );
    assert!(
        diff_p7_git(gp, &["checkout", "-q", "main"], &[])
            .status
            .success()
    );
    for root in [lp, gp] {
        for f in ["a", "b", "c", "d"] {
            fs::write(root.join(f), "main\n").expect("write main");
        }
    }
    diff_p7_commit_pair(lp, gp, "main2");

    // Merge commit modifying all 4 files relative to BOTH parents.
    let p1_l = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], lp).stdout)
        .trim()
        .to_string();
    let p2_l = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], lp).stdout)
        .trim()
        .to_string();
    let p1_g = String::from_utf8_lossy(&diff_p7_git(gp, &["rev-parse", "main"], &[]).stdout)
        .trim()
        .to_string();
    let p2_g = String::from_utf8_lossy(&diff_p7_git(gp, &["rev-parse", "side"], &[]).stdout)
        .trim()
        .to_string();

    for root in [lp, gp] {
        for f in ["a", "b", "c", "d"] {
            fs::write(root.join(f), "merged\n").expect("write merged");
        }
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add merge");
    let tree_l = String::from_utf8_lossy(&run_libra_command(&["write-tree"], lp).stdout)
        .trim()
        .to_string();
    let merge_l = String::from_utf8_lossy(
        &run_libra_command(
            &[
                "commit-tree",
                &tree_l,
                "-p",
                &p1_l,
                "-p",
                &p2_l,
                "-m",
                "merge",
            ],
            lp,
        )
        .stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/main", &merge_l], lp),
        "update-ref merge",
    );

    assert!(diff_p7_git(gp, &["add", "-A"], &[]).status.success());
    let tree_g = String::from_utf8_lossy(&diff_p7_git(gp, &["write-tree"], &[]).stdout)
        .trim()
        .to_string();
    let merge_g = String::from_utf8_lossy(
        &diff_p7_git(
            gp,
            &[
                "commit-tree",
                &tree_g,
                "-p",
                &p1_g,
                "-p",
                &p2_g,
                "-m",
                "merge",
            ],
            &[],
        )
        .stdout,
    )
    .trim()
    .to_string();
    assert!(
        diff_p7_git(gp, &["update-ref", "refs/heads/main", &merge_g], &[])
            .status
            .success()
    );

    let order_content = "d\nb\nc\na\n";
    fs::write(lp.join("order_file"), order_content).expect("write order_file");
    fs::write(gp.join("order_file"), order_content).expect("write git order_file");

    // AC2 (TC-1145 / t4056#16/#17): combine-diff `-Oorder_file` on `HEAD HEAD^ HEAD^2`.
    for fmt in ["--name-only", "--raw"] {
        let l_comb = diff_p7_run_libra(
            &["diff", "-Oorder_file", fmt, "HEAD", "HEAD^", "HEAD^2"],
            lp,
            &[],
        );
        let g_comb = diff_p7_git(
            gp,
            &["diff", "-Oorder_file", fmt, "HEAD", "HEAD^", "HEAD^2"],
            &[],
        );
        assert_cli_success(&l_comb, &format!("combine-diff -O {fmt}"));
        assert!(g_comb.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l_comb.stdout),
            String::from_utf8_lossy(&g_comb.stdout),
            "DFP-11 AC2 combine-diff -O {fmt} must match Git"
        );
    }

    // AC1 directory control: passing a directory to `-O` fails closed.
    let order_dir = lp.join("order_dir");
    fs::create_dir(&order_dir).expect("mkdir order_dir");
    let dir_out = diff_p7_run_libra(
        &["diff", "-O", "order_dir", "--name-only", "HEAD^..HEAD"],
        lp,
        &[],
    );
    assert!(!dir_out.status.success(), "directory orderfile must fail");

    // AC1 (TC-1143 / t4056#7/#11): Unix FIFO orderfile with concurrent writer.
    #[cfg(unix)]
    {
        use std::io::Write as _;

        let fifo_path = lp.join("order_fifo");
        let c_path =
            std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).expect("cstring");
        // SAFETY: valid NUL-terminated path with mode 0600.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo should succeed");

        let writer_path = fifo_path.clone();
        let writer = std::thread::spawn(move || {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .open(&writer_path)
                .expect("open fifo for write");
            f.write_all(order_content.as_bytes()).expect("write fifo");
        });
        let l_fifo = diff_p7_run_libra(
            &["diff", "-O", "order_fifo", "--name-only", "HEAD^..HEAD"],
            lp,
            &[],
        );
        writer.join().expect("fifo writer thread");
        assert_cli_success(&l_fifo, "diff -O order_fifo");
        assert_eq!(String::from_utf8_lossy(&l_fifo.stdout), "d\nb\nc\na\n");
    }
}

/// DFP-15 AC1-AC4 (TC-1194 / TC-1195 / TC-1198 / TC-1202..1205; `t4015#113/#114/#117/#125-#128`):
/// `--color-moved=blocks`, `--color-moved=dimmed-zebra` + custom `*MovedDimmed*`
/// slots, `diff.colorMoved` config + bare `--color-moved`, and `MIN_ALNUM_COUNT`
/// independent adjacent blocks + rewind + empty-file `bar` header parity.
#[test]
fn color_moved_blocks_dimmed_zebra_config_and_rewind_t4015() {
    // Part 1: blocks (#113), dimmed-zebra (#114), diff.colorMoved config (#117).
    let libra_repo = tempdir().expect("libra t4015 p1");
    let git_repo = tempdir().expect("git t4015 p1");
    let lp = libra_repo.path();
    let gp = git_repo.path();
    diff_p7_init_pair(lp, gp);

    let before = "\
blk1_line1_aaaaaaaaaaaaaaaa
blk1_line2_aaaaaaaaaaaaaaaa
blk1_line3_aaaaaaaaaaaaaaaa
blk2_line1_bbbbbbbbbbbbbbbb
blk3_line1_cccccccccccccccc
blk3_line2_cccccccccccccccc
blk3_line3_cccccccccccccccc
ctx1
ctx2
ctx3
ctx4
ctx5
";
    let after = "\
ctx1
ctx2
ctx3
ctx4
ctx5
blk3_line1_cccccccccccccccc
blk3_line2_cccccccccccccccc
blk3_line3_cccccccccccccccc
blk2_line1_bbbbbbbbbbbbbbbb
blk1_line1_aaaaaaaaaaaaaaaa
blk1_line2_aaaaaaaaaaaaaaaa
blk1_line3_aaaaaaaaaaaaaaaa
";
    for root in [lp, gp] {
        fs::write(root.join("text.txt"), before).expect("write before");
    }
    diff_p7_commit_pair(lp, gp, "init");
    for root in [lp, gp] {
        fs::write(root.join("text.txt"), after).expect("write after");
    }

    for argv in [
        &["diff", "--color-moved=blocks", "--color=always"][..],
        &["diff", "--color-moved=zebra", "--color=always"][..],
        &["diff", "--color-moved=dimmed-zebra", "--color=always"][..],
        &[
            "-c",
            "color.diff.oldMoved=red",
            "-c",
            "color.diff.oldMovedDimmed=yellow",
            "-c",
            "color.diff.oldMovedAlternative=blue",
            "-c",
            "color.diff.oldMovedAlternativeDimmed=cyan",
            "-c",
            "color.diff.newMoved=green",
            "-c",
            "color.diff.newMovedDimmed=magenta",
            "-c",
            "color.diff.newMovedAlternative=white",
            "-c",
            "color.diff.newMovedAlternativeDimmed=bold red",
            "diff",
            "--color-moved=dimmed-zebra",
            "--color=always",
        ][..],
        &["-c", "diff.colorMoved=blocks", "diff", "--color=always"][..],
        &[
            "-c",
            "diff.colorMoved=blocks",
            "diff",
            "--color-moved",
            "--color=always",
        ][..],
        &[
            "-c",
            "diff.colorMoved=zebra",
            "diff",
            "--color-moved",
            "--color=always",
        ][..],
        &[
            "-c",
            "diff.colorMoved=blocks",
            "diff",
            "--no-color-moved",
            "--color=always",
        ][..],
        &[
            "-c",
            "diff.colorMoved=no",
            "diff",
            "--color-moved",
            "--color=always",
        ][..],
    ] {
        let l_out = diff_p7_run_libra(argv, lp, &[]);
        let g_out = diff_p7_git(gp, argv, &[]);
        assert_cli_success(&l_out, &format!("libra {argv:?}"));
        assert!(g_out.status.success(), "git {argv:?}");
        assert_eq!(
            String::from_utf8_lossy(&l_out.stdout),
            String::from_utf8_lossy(&g_out.stdout),
            "DFP-15 {argv:?} ANSI output must match Git byte-for-byte"
        );
    }

    // Part 2: `t4015#125-#128` — empty tracked `bar` (`--- a/bar`, `@@ -0,0 +1 @@`),
    // adjacent blocks counted separately for `MIN_ALNUM_COUNT`, and rewind.
    let libra_r2 = tempdir().expect("libra t4015 p2");
    let git_r2 = tempdir().expect("git t4015 p2");
    let lp2 = libra_r2.path();
    let gp2 = git_r2.path();
    diff_p7_init_pair(lp2, gp2);

    // #125 / #126: tracked empty file `bar` gaining a single moved line.
    for root in [lp2, gp2] {
        fs::write(root.join("foo"), "long line with twenty alnums!\nshort\n").expect("write foo");
        fs::write(root.join("bar"), "").expect("write empty bar");
    }
    diff_p7_commit_pair(lp2, gp2, "init empty bar");
    for root in [lp2, gp2] {
        fs::write(root.join("foo"), "short\n").expect("edit foo");
        fs::write(root.join("bar"), "long line with twenty alnums!\n").expect("edit bar");
    }
    let l_125 = diff_p7_run_libra(&["diff", "--color-moved", "--color=always"], lp2, &[]);
    let g_125 = diff_p7_git(gp2, &["diff", "--color-moved", "--color=always"], &[]);
    assert_cli_success(&l_125, "t4015#125");
    assert!(g_125.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_125.stdout),
        String::from_utf8_lossy(&g_125.stdout),
        "DFP-15 t4015#125 empty tracked bar must match Git byte-for-byte"
    );

    // #127: adjacent blocks counted separately for `MIN_ALNUM_COUNT` (10 + 12 = 22 >= 20
    // combined, but each individual block < 20 -> NEITHER colored moved).
    for root in [lp2, gp2] {
        fs::write(
            root.join("foo"),
            "tenalnums1\nctx1\nctx2\nctx3\nctx4\nctx5\ntwelvealnum2\n",
        )
        .expect("write foo 127");
        fs::write(root.join("bar"), "").expect("write bar 127");
    }
    diff_p7_commit_pair(lp2, gp2, "init 127");
    for root in [lp2, gp2] {
        fs::write(root.join("foo"), "ctx1\nctx2\nctx3\nctx4\nctx5\n").expect("edit foo 127");
        fs::write(root.join("bar"), "tenalnums1\ntwelvealnum2\n").expect("edit bar 127");
    }
    let l_127 = diff_p7_run_libra(&["diff", "--color-moved=zebra", "--color=always"], lp2, &[]);
    let g_127 = diff_p7_git(gp2, &["diff", "--color-moved=zebra", "--color=always"], &[]);
    assert_cli_success(&l_127, "t4015#127");
    assert!(g_127.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_127.stdout),
        String::from_utf8_lossy(&g_127.stdout),
        "DFP-15 t4015#127 adjacent short blocks must match Git byte-for-byte"
    );

    // #128: rewind on `MIN_ALNUM_COUNT` failure (`short1, short2` < 20 rewinds to
    // `short2` which matches `[short2, long_line]` >= 20!).
    for root in [lp2, gp2] {
        fs::write(
            root.join("foo"),
            "short1\nshort2\nctx1\nctx2\nctx3\nctx4\nctx5\nshort2\nlong line with more than twenty alphanumeric chars\n",
        )
        .expect("write foo 128");
        fs::write(root.join("bar"), "").expect("write bar 128");
    }
    diff_p7_commit_pair(lp2, gp2, "init 128");
    for root in [lp2, gp2] {
        fs::write(root.join("foo"), "ctx1\nctx2\nctx3\nctx4\nctx5\n").expect("edit foo 128");
        fs::write(
            root.join("bar"),
            "short1\nshort2\nlong line with more than twenty alphanumeric chars\n",
        )
        .expect("edit bar 128");
    }
    let l_128 = diff_p7_run_libra(&["diff", "--color-moved=zebra", "--color=always"], lp2, &[]);
    let g_128 = diff_p7_git(gp2, &["diff", "--color-moved=zebra", "--color=always"], &[]);
    assert_cli_success(&l_128, "t4015#128");
    assert!(g_128.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_128.stdout),
        String::from_utf8_lossy(&g_128.stdout),
        "DFP-15 t4015#128 MIN_ALNUM_COUNT rewind must match Git byte-for-byte"
    );
}

/// DFP-23 AC1-AC3 (TC-1331 / TC-1336; `t4020-diff-external.sh#5/#6`):
/// `GIT_EXTERNAL_DIFF=echo` receives the live worktree path (`file`) as `$5`,
/// writes verbatim to `--output=out` with empty stdout, handles `100644 -> 120000`
/// symlink typechanges accurately, and is bypassed cleanly by `--no-ext-diff`.
#[test]
fn external_diff_live_worktree_output_and_typechange_t4020() {
    let libra_repo = tempdir().expect("libra t4020");
    let git_repo = tempdir().expect("git t4020");
    let lp = libra_repo.path();
    let gp = git_repo.path();
    diff_p7_init_pair(lp, gp);

    for root in [lp, gp] {
        fs::write(root.join("file"), "hello\n").expect("write file");
    }
    diff_p7_commit_pair(lp, gp, "init file");
    for root in [lp, gp] {
        fs::write(root.join("file"), "world\n").expect("edit file");
    }

    // AC1 (TC-1336 / t4020#5): `GIT_EXTERNAL_DIFF=echo libra diff --output=out`
    // writes empty stdout and passes live worktree path `file` as `$5`.
    let l_out = diff_p7_run_libra(
        &["diff", "--output=out"],
        lp,
        &[("GIT_EXTERNAL_DIFF", "echo")],
    );
    let g_out = diff_p7_git(
        gp,
        &["diff", "--output=out"],
        &[("GIT_EXTERNAL_DIFF", "echo")],
    );
    assert_cli_success(&l_out, "ext-diff --output=out");
    assert!(g_out.status.success());
    assert!(l_out.stdout.is_empty(), "--output must leave stdout empty");
    assert!(g_out.stdout.is_empty());

    let cut_f1_f3_plus = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| {
                let fields: Vec<&str> = line.split(' ').collect();
                assert_eq!(fields.len(), 7, "expected 7 echo fields: {line}");
                let mut kept = vec![fields[0]];
                kept.extend_from_slice(&fields[2..]);
                kept.join(" ")
            })
            .collect()
    };
    let l_file = fs::read_to_string(lp.join("out")).expect("read libra out");
    let g_file = fs::read_to_string(gp.join("out")).expect("read git out");
    assert_eq!(
        cut_f1_f3_plus(&l_file),
        cut_f1_f3_plus(&g_file),
        "DFP-23 AC1 $1,$3..$7 (including live worktree $5='file') must match Git"
    );
    assert_eq!(
        l_file.trim().split(' ').nth(4),
        Some("file"),
        "$5 must be live worktree path 'file', got: {l_file}"
    );

    // AC2 (TC-1331 / t4020#6): typechange `100644 -> 120000` symlink.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        for root in [lp, gp] {
            fs::remove_file(root.join("file")).expect("rm file");
            symlink("target_link", root.join("file")).expect("symlink file");
        }
        let l_tc = diff_p7_run_libra(
            &["diff", "--", "file"],
            lp,
            &[("GIT_EXTERNAL_DIFF", "echo")],
        );
        let g_tc = diff_p7_git(
            gp,
            &["diff", "--", "file"],
            &[("GIT_EXTERNAL_DIFF", "echo")],
        );
        assert_cli_success(&l_tc, "ext-diff typechange");
        assert!(g_tc.status.success());
        let cut_modes = |text: &str| -> Vec<String> {
            text.lines()
                .map(|line| {
                    let fields: Vec<&str> = line.split(' ').collect();
                    assert_eq!(fields.len(), 7, "expected 7 fields for typechange: {line}");
                    format!(
                        "{} {} {} {} {}",
                        fields[0], fields[2], fields[3], fields[5], fields[6]
                    )
                })
                .collect()
        };
        assert_eq!(
            cut_modes(&String::from_utf8_lossy(&l_tc.stdout)),
            cut_modes(&String::from_utf8_lossy(&g_tc.stdout)),
            "DFP-23 AC2 typechange external-diff args ($1,$3,$4,$6,$7) must match Git"
        );

        let l_no_ext = diff_p7_run_libra(
            &["diff", "--no-ext-diff", "--", "file"],
            lp,
            &[("GIT_EXTERNAL_DIFF", "echo")],
        );
        let l_plain = diff_p7_run_libra(&["diff", "--", "file"], lp, &[]);
        assert_cli_success(&l_no_ext, "diff --no-ext-diff typechange");
        assert_cli_success(&l_plain, "plain diff typechange");
        assert_eq!(
            String::from_utf8_lossy(&l_no_ext.stdout),
            String::from_utf8_lossy(&l_plain.stdout),
            "DFP-23 AC2 --no-ext-diff must bypass GIT_EXTERNAL_DIFF and match plain diff"
        );
    }
}

/// DFP-20 (#853 / t4013#216 & t4015#61): full `t4013#216` sequence with
/// `--raw`/`--name-only`/`--name-status --ignore-blank-lines -I".*"`,
/// `--quiet -I".*"`, cleanup `libra rm -f file2` on a tracked file replaced by
/// an empty directory, plus `t4015#61` `diff -I. --exit-code`.
#[test]
fn dfp20_t4013_216_diff_ignore_matching_and_rm_f_cleanup() {
    let repo = tempdir().expect("tempdir");
    let lp = repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    fs::write(lp.join("init"), "init\n").expect("write init");
    assert_cli_success(&run_libra_command(&["add", "init"], lp), "add init");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "commit init",
    );

    fs::write(lp.join("file1"), "a\n").expect("write file1");
    fs::write(lp.join("file2"), "b\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], lp),
        "add file1 file2",
    );
    fs::remove_file(lp.join("file1")).expect("rm file1");
    fs::remove_file(lp.join("file2")).expect("rm file2");
    fs::create_dir(lp.join("file2")).expect("mkdir file2");

    for flag in ["--raw", "--name-only", "--name-status"] {
        let out = run_libra_command(&["diff", flag, "--ignore-blank-lines", "-I.*"], lp);
        assert_cli_success(&out, &format!("diff {flag} --ignore-blank-lines -I.*"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("file1") && stdout.contains("file2"),
            "expected file1 and file2 in {flag} output:\n{stdout}"
        );
    }

    let quiet = run_libra_command(&["diff", "--quiet", "-I.*"], lp);
    assert_eq!(
        quiet.status.code(),
        Some(1),
        "diff --quiet -I.* must exit 1"
    );
    assert!(quiet.stdout.is_empty());

    // Cleanup `libra rm -f file2` succeeds without `-r` and without EISDIR.
    let rm_f = run_libra_command(&["rm", "-f", "file2"], lp);
    assert_cli_success(&rm_f, "rm -f file2 cleanup");
    assert!(!lp.join("file2").exists(), "empty dir file2 removed");
    let tracked =
        String::from_utf8_lossy(&run_libra_command(&["ls-files"], lp).stdout).into_owned();
    assert!(!tracked.lines().any(|l| l == "file2"));

    // t4015#61: `diff -I. --exit-code` exits 0 when all changed lines match `-I.`.
    assert_cli_success(
        &run_libra_command(&["rm", "-f", "file1"], lp),
        "rm -f file1",
    );
    fs::write(lp.join("init"), "changed\n").expect("edit init");
    let t4015 = run_libra_command(&["diff", "-I.", "--exit-code"], lp);
    assert_eq!(
        t4015.status.code(),
        Some(0),
        "diff -I. --exit-code must exit 0"
    );
    assert!(t4015.stdout.is_empty());
}

/// DFP-22 (#856 / t4065#5): end-to-end `libra diff --no-index --anchored=a
/// --anchored=c pre post` piped into `libra apply` after `mv post expected_post`.
#[test]
fn dfp22_no_index_anchored_roundtrip_apply() {
    let repo = tempdir().expect("tempdir");
    let lp = repo.path();
    init_repo_via_cli(lp);

    let pre = "a\nb\nc\n";
    let post = "a\nnew\nc\n";
    fs::write(lp.join("pre"), pre).expect("write pre");
    fs::write(lp.join("post"), post).expect("write post");

    let diff_out = run_libra_command(
        &[
            "diff",
            "--no-index",
            "--anchored=a",
            "--anchored=c",
            "pre",
            "post",
        ],
        lp,
    );
    assert_eq!(diff_out.status.code(), Some(1));
    let diff_text = String::from_utf8_lossy(&diff_out.stdout);
    assert!(diff_text.contains("diff --git a/pre b/post"), "{diff_text}");
    fs::write(lp.join("diff"), &diff_out.stdout).expect("write diff");

    fs::rename(lp.join("post"), lp.join("expected_post")).expect("mv post expected_post");
    let apply_out = run_libra_command(&["apply", "diff"], lp);
    assert_cli_success(&apply_out, "libra apply diff");
    assert_eq!(
        fs::read_to_string(lp.join("post")).expect("read post"),
        fs::read_to_string(lp.join("expected_post")).expect("read expected_post")
    );
    assert_eq!(fs::read_to_string(lp.join("pre")).expect("read pre"), pre);
}

/// GIC-11 (#834 / t4030#17 & #18): `diff --stat` (and other non-patch modes)
/// skips `diff.<driver>.textconv` so `diff=fail` prints `Bin 2 -> 4 bytes`
/// matching Git byte-for-byte, while `--stat -p`, `--stat --textconv`, and
/// `status -v` (`t4030#17`) still invoke textconv.
#[cfg(unix)]
#[test]
fn issue_834_t4030_status_verbose_and_diffstat_skips_textconv() {
    use std::os::unix::fs::PermissionsExt;

    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        diff08_git(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "user.email", "test@example.com"])
            .status
            .success()
    );

    let helper_script = "#!/bin/sh\ntr '\\000' '\\n' < \"$1\"\n";
    for root in [lp, gp] {
        let helper = root.join("helper");
        fs::write(&helper, helper_script).expect("write helper");
        let mut perms = fs::metadata(&helper).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&helper, perms).expect("chmod helper");
        fs::write(root.join(".gitattributes"), "file diff=foo\n").expect("write .gitattributes");
        fs::write(root.join("file"), b"\x001").expect("write file c1");
    }

    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.foo.textconv", "./helper"], lp),
        "libra config foo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.fail.textconv", "false"], lp),
        "libra config fail",
    );
    assert!(
        diff08_git(gp, &["config", "diff.foo.textconv", "./helper"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["config", "diff.fail.textconv", "false"])
            .status
            .success()
    );

    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "file"], lp),
        "libra add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], lp),
        "libra commit c1",
    );
    assert!(
        diff08_git(gp, &["add", ".gitattributes", "file"])
            .status
            .success()
    );
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );

    fs::write(lp.join("file"), b"\x001\x002").expect("write libra file c2");
    fs::write(gp.join("file"), b"\x001\x002").expect("write git file c2");
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], lp),
        "libra commit c2",
    );
    assert!(diff08_git(gp, &["add", "file"]).status.success());
    assert!(
        diff08_git(gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );

    let l_c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();

    // t4030#17: `reset --soft HEAD^` -> `status -v` produces textconv diff -> `reset --soft HEAD@{1}`
    assert_cli_success(
        &run_libra_command(&["reset", "--soft", "HEAD^"], lp),
        "libra reset --soft HEAD^",
    );
    assert!(
        diff08_git(gp, &["reset", "--soft", "HEAD^"])
            .status
            .success()
    );
    let l_sv = run_libra_command(&["status", "-v"], lp);
    let g_sv = diff08_git(gp, &["status", "-v"]);
    assert_cli_success(&l_sv, "libra status -v");
    assert!(g_sv.status.success());
    let l_sv_str = String::from_utf8_lossy(&l_sv.stdout);
    let g_sv_str = String::from_utf8_lossy(&g_sv.stdout);
    let l_diff_part = l_sv_str
        .find("diff --git ")
        .map(|i| &l_sv_str[i..])
        .expect("libra status -v must contain diff --git");
    let g_diff_part = g_sv_str
        .find("diff --git ")
        .map(|i| &g_sv_str[i..])
        .expect("git status -v must contain diff --git");
    assert_eq!(
        l_diff_part, g_diff_part,
        "t4030#17 status -v textconv diff must match Git byte-for-byte"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--soft", "HEAD@{1}"], lp),
        "libra reset --soft HEAD@{1}",
    );
    assert!(
        diff08_git(gp, &["reset", "--soft", "HEAD@{1}"])
            .status
            .success()
    );
    let l_restored = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    assert_eq!(l_restored, l_c2, "HEAD@{{1}} must restore c2");

    // t4030#18: switch `.gitattributes` to `file diff=fail` — non-patch modes skip textconv!
    fs::write(lp.join(".gitattributes"), "file diff=fail\n").expect("write libra fail attr");
    fs::write(gp.join(".gitattributes"), "file diff=fail\n").expect("write git fail attr");

    let l_stat = run_libra_command(&["diff", "--stat", "HEAD^", "HEAD"], lp);
    let g_stat = diff08_git(gp, &["diff", "--stat", "HEAD^", "HEAD"]);
    assert_cli_success(&l_stat, "libra diff --stat with diff=fail");
    assert!(g_stat.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_stat.stdout),
        String::from_utf8_lossy(&g_stat.stdout),
        "t4030#18 diff --stat must skip textconv and print Bin 2 -> 4 bytes matching Git"
    );

    // Other non-patch modes must also skip textconv and exit 0 with `diff=fail`.
    for mode_flag in [
        "--numstat",
        "--shortstat",
        "--raw",
        "--name-only",
        "--name-status",
        "--summary",
    ] {
        let out = run_libra_command(&["diff", mode_flag, "HEAD^", "HEAD"], lp);
        assert_cli_success(&out, &format!("diff {mode_flag} must skip textconv"));
    }

    // Explicit `--stat -p` and `--stat --textconv` DO invoke textconv (failing under `diff=fail`).
    let stat_p_fail = run_libra_command(&["diff", "--stat", "-p", "HEAD^", "HEAD"], lp);
    assert!(
        !stat_p_fail.status.success(),
        "diff --stat -p must run textconv and fail under diff=fail"
    );
    let stat_tc_fail = run_libra_command(&["diff", "--stat", "--textconv", "HEAD^", "HEAD"], lp);
    assert!(
        !stat_tc_fail.status.success(),
        "diff --stat --textconv must run textconv and fail under diff=fail"
    );

    // With working driver `diff=foo`, `--stat -p` and `--stat --textconv` succeed with converted output.
    fs::write(lp.join(".gitattributes"), "file diff=foo\n").expect("restore foo attr");
    let stat_p_ok = run_libra_command(&["diff", "--stat", "-p", "HEAD^", "HEAD"], lp);
    assert_cli_success(&stat_p_ok, "diff --stat -p with diff=foo");
    let stat_p_str = String::from_utf8_lossy(&stat_p_ok.stdout);
    assert!(
        stat_p_str.contains("file |") && stat_p_str.contains("+2"),
        "diff --stat -p should emit both stat and textconv patch:\n{stat_p_str}"
    );
    let stat_tc_ok = run_libra_command(&["diff", "--stat", "--textconv", "HEAD^", "HEAD"], lp);
    assert_cli_success(&stat_tc_ok, "diff --stat --textconv with diff=foo");
}

#[test]
fn diff_output_indicators_and_line_prefix() {
    let work = tempfile::tempdir().expect("work dir");
    let lp = work.path().join("libra");
    let gp = work.path().join("git");
    fs::create_dir_all(&lp).expect("mkdir lp");
    fs::create_dir_all(&gp).expect("mkdir gp");

    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&gp)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("run git")
    };

    assert_cli_success(&run_libra_command(&["init"], &lp), "libra init");
    run_libra_command(&["config", "set", "user.name", "Tester"], &lp);
    run_libra_command(&["config", "set", "user.email", "tester@example.com"], &lp);
    assert!(run_git(&["init", "-q", "-b", "main"]).status.success());

    for dir in [&lp, &gp] {
        fs::write(dir.join("f.txt"), "ctx1\nold line\nctx2\n").expect("write v1");
    }
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], &lp),
        "commit v1",
    );
    assert!(run_git(&["add", "f.txt"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v1"]).status.success());

    for dir in [&lp, &gp] {
        fs::write(dir.join("f.txt"), "ctx1\nnew line\nctx2\n").expect("write v2");
    }
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(run_git(&["add", "f.txt"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v2"]).status.success());

    // Plain output indicators + line prefix match Git byte-for-byte.
    let flags = [
        "diff",
        "HEAD~1",
        "HEAD",
        "--line-prefix=> ",
        "--output-indicator-new=>",
        "--output-indicator-old=<",
        "--output-indicator-context=.",
    ];
    let l_plain = run_libra_command(&flags, &lp);
    let g_plain = run_git(&flags);
    assert_cli_success(&l_plain, "libra diff indicators + line-prefix");
    assert!(g_plain.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_plain.stdout),
        String::from_utf8_lossy(&g_plain.stdout),
        "diff --line-prefix + --output-indicator-* must match Git"
    );

    // Colored output puts `--line-prefix` before ANSI codes and colors the custom indicator.
    let color_flags = [
        "diff",
        "HEAD~1",
        "HEAD",
        "--color=always",
        "--line-prefix=> ",
        "--output-indicator-new=>",
        "--output-indicator-old=<",
        "--output-indicator-context=.",
    ];
    let l_color = run_libra_command(&color_flags, &lp);
    let g_color = run_git(&color_flags);
    assert_cli_success(&l_color, "libra diff colored indicators + line-prefix");
    assert!(g_color.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_color.stdout),
        String::from_utf8_lossy(&g_color.stdout),
        "colored diff --line-prefix + --output-indicator-* must match Git"
    );

    // Invalid (multi-char / empty) indicator fails with exit 129 and LBR-CLI-002.
    for bad_arg in ["--output-indicator-new=++", "--output-indicator-old="] {
        let bad = run_libra_command(&["diff", "HEAD~1", "HEAD", bad_arg], &lp);
        assert_eq!(bad.status.code(), Some(129), "{bad_arg} must exit 129");
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(stderr.contains("LBR-CLI-002"), "{bad_arg}: {stderr}");
        assert!(
            stderr.contains("expects a character"),
            "{bad_arg}: {stderr}"
        );
    }

    // `--diff-filter` exact Git diagnostic & hyphen-value handling (LSD-26 AC1).
    let bogus = run_libra_command(&["diff", "--diff-filter=bogus", "HEAD~1", "HEAD"], &lp);
    assert_eq!(bogus.status.code(), Some(129));
    let bogus_err = String::from_utf8_lossy(&bogus.stderr);
    assert!(bogus_err.contains("LBR-CLI-002"), "{bogus_err}");
    assert!(
        bogus_err.contains("unknown change class 'o' in --diff-filter=bogus"),
        "expected Git diagnostic, got: {bogus_err}"
    );

    let hyphen = run_libra_command(&["diff", "--diff-filter", "--stat", "HEAD~1", "HEAD"], &lp);
    assert_eq!(hyphen.status.code(), Some(129));
    let hyphen_err = String::from_utf8_lossy(&hyphen.stderr);
    assert!(
        hyphen_err.contains("unknown change class '-' in --diff-filter=--stat"),
        "expected Git hyphen diagnostic, got: {hyphen_err}"
    );
}

#[test]
fn diff_no_color_moved_ws_and_blocks_dimmed_zebra() {
    let work = tempfile::tempdir().expect("work dir");
    let lp = work.path().join("libra");
    let gp = work.path().join("git");
    fs::create_dir_all(&lp).expect("mkdir lp");
    fs::create_dir_all(&gp).expect("mkdir gp");

    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&gp)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("run git")
    };

    assert_cli_success(&run_libra_command(&["init"], &lp), "libra init");
    run_libra_command(&["config", "set", "user.name", "Tester"], &lp);
    run_libra_command(&["config", "set", "user.email", "tester@example.com"], &lp);
    assert!(run_git(&["init", "-q", "-b", "main"]).status.success());

    // Two adjacent >=20-alnum blocks swapped and re-indented so `blocks`,
    // `zebra`, `dimmed-zebra`, and `--[no-]color-moved-ws` all produce distinct output.
    let v1 = concat!(
        "alpha_block_first_line_0123456789\n",
        "alpha_block_second_line_0123456789\n",
        "bravo_block_first_line_9876543210\n",
        "bravo_block_second_line_9876543210\n",
        "middle_anchor_one\n",
        "middle_anchor_two\n",
        "middle_anchor_three\n",
        "middle_anchor_four\n",
    );
    let v2 = concat!(
        "middle_anchor_one\n",
        "middle_anchor_two\n",
        "middle_anchor_three\n",
        "middle_anchor_four\n",
        "bravo_block_first_line_9876543210\n",
        "bravo_block_second_line_9876543210\n",
        "alpha_block_first_line_0123456789\n",
        "alpha_block_second_line_0123456789\n",
    );
    for dir in [&lp, &gp] {
        fs::write(dir.join("blocks.txt"), v1).expect("write v1");
        fs::write(
            dir.join("ws.txt"),
            "    ws_moved_line_with_enough_alnum_0123456789\nkeep1\nkeep2\nkeep3\nkeep4\n",
        )
        .expect("write ws v1");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], &lp),
        "commit v1",
    );
    assert!(run_git(&["add", "."]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v1"]).status.success());

    for dir in [&lp, &gp] {
        fs::write(dir.join("blocks.txt"), v2).expect("write v2");
        fs::write(
            dir.join("ws.txt"),
            "keep1\nkeep2\nkeep3\nkeep4\nws_moved_line_with_enough_alnum_0123456789\n",
        )
        .expect("write ws v2");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(run_git(&["add", "."]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v2"]).status.success());

    // Distinct `blocks`, `zebra`, and `dimmed-zebra` rendering matching Git byte-for-byte.
    for mode in ["blocks", "zebra", "dimmed-zebra"] {
        let flag = format!("--color-moved={mode}");
        let args = [
            "diff",
            "--color=always",
            &flag,
            "HEAD~1",
            "HEAD",
            "--",
            "blocks.txt",
        ];
        let l = run_libra_command(&args, &lp);
        let g = run_git(&args);
        assert_cli_success(&l, &format!("libra diff {flag}"));
        assert!(g.status.success());
        assert_eq!(
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout),
            "diff {flag} must match Git byte-for-byte"
        );
    }

    // `--no-color-moved-ws` cancels earlier `--color-moved-ws=ignore-all-space`
    // and a later `--color-moved-ws=ignore-all-space` re-enables it.
    let ws_cancelled = run_libra_command(
        &[
            "diff",
            "--color=always",
            "--color-moved=zebra",
            "--color-moved-ws=ignore-all-space",
            "--no-color-moved-ws",
            "HEAD~1",
            "HEAD",
            "--",
            "ws.txt",
        ],
        &lp,
    );
    assert_cli_success(&ws_cancelled, "diff --no-color-moved-ws");
    let ws_cancelled_str = String::from_utf8_lossy(&ws_cancelled.stdout);
    assert!(
        !ws_cancelled_str.contains("\x1b[1;35m") && !ws_cancelled_str.contains("\x1b[1;36m"),
        "--no-color-moved-ws must cancel ignore-all-space:\n{ws_cancelled_str:?}"
    );

    let ws_reenabled = run_libra_command(
        &[
            "diff",
            "--color=always",
            "--color-moved=zebra",
            "--no-color-moved-ws",
            "--color-moved-ws=ignore-all-space",
            "HEAD~1",
            "HEAD",
            "--",
            "ws.txt",
        ],
        &lp,
    );
    assert_cli_success(
        &ws_reenabled,
        "diff --no-color-moved-ws then --color-moved-ws",
    );
    let ws_reenabled_str = String::from_utf8_lossy(&ws_reenabled.stdout);
    assert!(
        ws_reenabled_str.contains("\x1b[1;35m") && ws_reenabled_str.contains("\x1b[1;36m"),
        "later --color-moved-ws must override earlier --no-color-moved-ws:\n{ws_reenabled_str:?}"
    );
}

// ============================================================================
// PLM-09 (#839) & GIC-09 (#801) regression tests
// ============================================================================

/// PLM-09 AC1 (`TC-1187`, `TC-1305..1307`, `t4034-diff-words.sh`):
/// Verify `--word-diff=plain --color`, `--word-diff=color`, `--word-diff=porcelain`,
/// `--word-diff=none`, `@@ -1 +1 @@` headers, and `--no-index` word-diff match
/// Git 2.56 byte-for-byte.
#[test]
fn plm09_t4034_word_diff_plain_color_porcelain_none_git_golden() {
    let (libra_repo, git_repo) = diff09_init_pair(&[
        ("single.txt", "alpha beta gamma\n"),
        ("multi.txt", "ctx1\na b\nc d\nctx2\n"),
    ]);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::write(root.join("single.txt"), "alpha BETA gamma\n").expect("modify single.txt");
        fs::write(root.join("multi.txt"), "ctx1\na B\nc D\nctx2\n").expect("modify multi.txt");
    }

    let cases: &[(&str, &[&str])] = &[
        (
            "plain --color=always single",
            &["diff", "--word-diff=plain", "--color=always", "single.txt"],
        ),
        (
            "plain --color=never single",
            &["diff", "--word-diff=plain", "--color=never", "single.txt"],
        ),
        (
            "plain --color=always multi",
            &["diff", "--word-diff=plain", "--color=always", "multi.txt"],
        ),
        (
            "color --color=always single",
            &["diff", "--word-diff=color", "--color=always", "single.txt"],
        ),
        (
            "color --color=never single",
            &["diff", "--word-diff=color", "--color=never", "single.txt"],
        ),
        (
            "color piped default single",
            &["diff", "--word-diff=color", "single.txt"],
        ),
        (
            "porcelain --color=always multi",
            &[
                "diff",
                "--word-diff=porcelain",
                "--color=always",
                "multi.txt",
            ],
        ),
        (
            "porcelain --color=never multi",
            &[
                "diff",
                "--word-diff=porcelain",
                "--color=never",
                "multi.txt",
            ],
        ),
        (
            "none --color=always single",
            &["diff", "--word-diff=none", "--color=always", "single.txt"],
        ),
    ];

    for (label, args) in cases {
        let l = run_libra_command(args, lp);
        let g = diff08_git(gp, args);
        assert_cli_success(&l, label);
        assert_eq!(
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout),
            "PLM-09 t4034 case '{label}' must match Git byte-for-byte"
        );
    }

    // `--no-index` word-diff (used throughout upstream `t4034-diff-words.sh`)
    let tmp = tempdir().expect("no-index tempdir");
    let pre = tmp.path().join("pre");
    let post = tmp.path().join("post");
    fs::write(&pre, "a b c\n").expect("write pre");
    fs::write(&post, "a B c\n").expect("write post");
    let l_ni = run_libra_command(
        &[
            "diff",
            "--no-index",
            "--word-diff=plain",
            "--color=always",
            pre.to_str().unwrap(),
            post.to_str().unwrap(),
        ],
        tmp.path(),
    );
    assert_eq!(
        l_ni.status.code(),
        Some(1),
        "no-index differing files exit 1"
    );
    let l_ni_str = String::from_utf8_lossy(&l_ni.stdout);
    assert!(
        l_ni_str
            .contains("\x1b[36m@@ -1 +1 @@\x1b[m\na \x1b[31m[-b-]\x1b[m\x1b[32m{+B+}\x1b[m c\n"),
        "no-index --word-diff=plain --color=always output: {l_ni_str:?}"
    );
}

/// PLM-09 AC2 (`TC-1309`, `TC-1310`, `t4034-diff-words.sh`):
/// Verify per-file `.gitattributes` `diff.<driver>.wordRegex`, `diff.wordRegex`,
/// and CLI `--word-diff-regex` precedence (`CLI > driver > config > default`),
/// with zero leakage from file 1's driver into file 2.
#[test]
fn plm09_t4034_word_regex_per_file_driver_and_precedence_git_golden() {
    let (libra_repo, git_repo) = diff09_init_pair(&[
        (".gitattributes", "a.txt diff=custom\n"),
        ("a.txt", "foo.bar\n"),
        ("b.txt", "foo.bar\n"),
    ]);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert_cli_success(
        &run_libra_command(&["config", "diff.custom.wordRegex", "[a-z]+"], lp),
        "libra config diff.custom.wordRegex",
    );
    diff08_git(gp, &["config", "diff.custom.wordRegex", "[a-z]+"]);

    for root in [lp, gp] {
        fs::write(root.join("a.txt"), "foo.baz\n").expect("modify a.txt");
        fs::write(root.join("b.txt"), "foo.baz\n").expect("modify b.txt");
    }

    // 1. Driver wordRegex applies ONLY to a.txt; b.txt falls back to default whitespace.
    let l_driver = run_libra_command(&["diff", "--word-diff=plain", "a.txt", "b.txt"], lp);
    let g_driver = diff08_git(gp, &["diff", "--word-diff=plain", "a.txt", "b.txt"]);
    assert_cli_success(&l_driver, "driver wordRegex diff");
    assert_eq!(
        String::from_utf8_lossy(&l_driver.stdout),
        String::from_utf8_lossy(&g_driver.stdout),
        "TC-1309: per-file driver wordRegex must not leak to b.txt"
    );
    let driver_out = String::from_utf8_lossy(&l_driver.stdout);
    assert!(driver_out.contains("foo.[-bar-]{+baz+}"));
    assert!(driver_out.contains("[-foo.bar-]{+foo.baz+}"));

    // 2. diff.wordRegex applies to b.txt while driver wordRegex still wins for a.txt.
    let l_cfg = run_libra_command(
        &[
            "-c",
            "diff.wordRegex=[a-z.]",
            "diff",
            "--word-diff=plain",
            "a.txt",
            "b.txt",
        ],
        lp,
    );
    let g_cfg = diff08_git(
        gp,
        &[
            "-c",
            "diff.wordRegex=[a-z.]",
            "diff",
            "--word-diff=plain",
            "a.txt",
            "b.txt",
        ],
    );
    assert_cli_success(&l_cfg, "diff.wordRegex + driver");
    assert_eq!(
        String::from_utf8_lossy(&l_cfg.stdout),
        String::from_utf8_lossy(&g_cfg.stdout),
        "diff.<driver>.wordRegex must win over diff.wordRegex for a.txt"
    );

    // 3. CLI `--word-diff-regex` overrides BOTH driver and diff.wordRegex.
    let l_cli = run_libra_command(
        &[
            "-c",
            "diff.wordRegex=[a-z.]",
            "diff",
            "--word-diff=plain",
            "--word-diff-regex=[a-z]",
            "a.txt",
            "b.txt",
        ],
        lp,
    );
    let g_cli = diff08_git(
        gp,
        &[
            "-c",
            "diff.wordRegex=[a-z.]",
            "diff",
            "--word-diff=plain",
            "--word-diff-regex=[a-z]",
            "a.txt",
            "b.txt",
        ],
    );
    assert_cli_success(&l_cli, "CLI --word-diff-regex override");
    assert_eq!(
        String::from_utf8_lossy(&l_cli.stdout),
        String::from_utf8_lossy(&g_cli.stdout),
        "TC-1310: --word-diff-regex must override both driver and config"
    );
}

/// PLM-09 AC3 (`TC-1253`, `TC-1294..1296`, `t4074-diff-shifted-matched-group.sh` #1-#4):
/// Verify `--histogram` shifted/merged diff group re-diff minimization on either
/// side, merged groups, and with `-w` (`--ignore-all-space`) matches Git 2.56.
#[test]
fn plm09_t4074_histogram_shifted_merged_group_rediff_git_golden() {
    let f1 = "a\nb\nW\nX\na\nb\nY\n";
    let f2 = "a\nb\nZ\nW\nX\n";
    let r1 = "Y\nb\na\nW\nX\nb\na\n";
    let r2 = "W\nX\nZ\nb\na\n";
    let r2_ws = "  W\n  X\nZ\nb\na\n";

    let libra_repo = tempdir().expect("libra tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    commit_diff_fixture(
        lp,
        &[
            ("side1.txt", r1),
            ("side2.txt", r2),
            ("forward.txt", f1),
            ("ws.txt", r1),
        ],
    );
    fs::write(lp.join("side1.txt"), r2).expect("write side1");
    fs::write(lp.join("side2.txt"), r1).expect("write side2");
    fs::write(lp.join("forward.txt"), f2).expect("write forward");
    fs::write(lp.join("ws.txt"), r2_ws).expect("write ws");

    // Git 2.52 deletes and reinserts W/X for #2. Pin the full patches
    // from Git 2.56.0 so the host Git cannot change the oracle (#1446).
    let cases: &[(&str, &[&str], &str)] = &[
        (
            "t4074#1 shift on first side",
            &["diff", "--histogram", "side1.txt"],
            concat!(
                "diff --git a/side1.txt b/side1.txt\nindex 100f4bc..5d6bb43 100644\n",
                "--- a/side1.txt\n+++ b/side1.txt\n@@ -1,7 +1,5 @@\n",
                "-Y\n-b\n-a\n W\n X\n+Z\n b\n a\n",
            ),
        ),
        (
            "t4074#2 shift on second side",
            &["diff", "--histogram", "side2.txt"],
            concat!(
                "diff --git a/side2.txt b/side2.txt\nindex 5d6bb43..100f4bc 100644\n",
                "--- a/side2.txt\n+++ b/side2.txt\n@@ -1,5 +1,7 @@\n",
                "+Y\n+b\n+a\n W\n X\n-Z\n b\n a\n",
            ),
        ),
        (
            "t4074#3 forward merged group",
            &["diff", "--histogram", "forward.txt"],
            concat!(
                "diff --git a/forward.txt b/forward.txt\nindex 5ba1f2e..4e23468 100644\n",
                "--- a/forward.txt\n+++ b/forward.txt\n@@ -1,7 +1,5 @@\n",
                " a\n b\n+Z\n W\n X\n-a\n-b\n-Y\n",
            ),
        ),
        (
            "t4074#4 re-diff preserves -w",
            &["diff", "--histogram", "-w", "ws.txt"],
            concat!(
                "diff --git a/ws.txt b/ws.txt\nindex 100f4bc..9edc63f 100644\n",
                "--- a/ws.txt\n+++ b/ws.txt\n@@ -1,7 +1,5 @@\n",
                "-Y\n-b\n-a\n   W\n   X\n+Z\n b\n a\n",
            ),
        ),
    ];

    for (label, args, expected) in cases {
        let out = run_libra_command(args, lp);
        assert_cli_success(&out, label);
        assert!(out.stderr.is_empty(), "{label}: {:?}", out.stderr);
        assert_eq!(out.stdout, expected.as_bytes(), "PLM-09 {label}");
    }
}

/// PLM-09 AC4 (`TC-1193`, `TC-1188`, `TC-1189`, `TC-1247`, `TC-1248`, `TC-2533`):
/// Verify `--color-moved=plain` (normal, `ignore-all-space`,
/// `allow-indentation-change`), `t4015` whitespace diff cases, and `t7102#24`
/// reset+diff parity against Git 2.56.
#[test]
fn plm09_t4015_color_moved_plain_whitespace_and_t7102_reset_diff() {
    let (libra_repo, git_repo) = diff09_init_pair(&[
        (
            "plain.txt",
            "line one\nshort\nonly_old\nkeep1\nkeep2\nkeep3\n",
        ),
        ("ws.txt", "  beta\nkeep1\nkeep2\n"),
    ]);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    for root in [lp, gp] {
        fs::write(
            root.join("plain.txt"),
            "keep1\nkeep2\nkeep3\nline one\nonly_new\nshort\n",
        )
        .expect("plain");
        fs::write(root.join("ws.txt"), "keep1\nkeep2\n    beta\n").expect("ws");
    }

    let cases: &[(&str, &[&str])] = &[
        (
            "t4015#112 --color-moved=plain",
            &["diff", "--color-moved=plain", "--color=always", "plain.txt"],
        ),
        (
            "t4015 --color-moved=zebra contrast",
            &["diff", "--color-moved=zebra", "--color=always", "plain.txt"],
        ),
        (
            "t4015 --color-moved=plain ignore-all-space",
            &[
                "diff",
                "--color-moved=plain",
                "--color-moved-ws=ignore-all-space",
                "--color=always",
                "ws.txt",
            ],
        ),
        (
            "t4015 --color-moved=plain allow-indentation-change",
            &[
                "diff",
                "--color-moved=plain",
                "--color-moved-ws=allow-indentation-change",
                "--color=always",
                "ws.txt",
            ],
        ),
        ("t4015 -w", &["diff", "-w", "ws.txt"]),
        ("t4015 -b", &["diff", "-b", "ws.txt"]),
    ];

    for (label, args) in cases {
        let l = run_libra_command(args, lp);
        let g = diff08_git(gp, args);
        assert_cli_success(&l, label);
        assert_eq!(
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout),
            "PLM-09 {label} must match Git 2.56 byte-for-byte"
        );
    }

    // TC-2533 (t7102#24): commit change, reset --soft HEAD^, verify diff --cached
    // matches Git verbatim.
    for (is_libra, root) in [(true, lp), (false, gp)] {
        if is_libra {
            assert_cli_success(&run_libra_command(&["add", "plain.txt"], root), "add");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", "second", "--no-verify"], root),
                "commit",
            );
            assert_cli_success(
                &run_libra_command(&["reset", "--soft", "HEAD~1"], root),
                "reset --soft HEAD~1",
            );
        } else {
            diff08_git(root, &["add", "plain.txt"]);
            diff08_git(root, &["commit", "-q", "-m", "second"]);
            diff08_git(root, &["reset", "--soft", "HEAD~1"]);
        }
    }
    let l_cached = run_libra_command(&["diff", "--cached", "plain.txt"], lp);
    let g_cached = diff08_git(gp, &["diff", "--cached", "plain.txt"]);
    assert_cli_success(&l_cached, "TC-2533 diff --cached after reset --soft");
    assert_eq!(
        String::from_utf8_lossy(&l_cached.stdout),
        String::from_utf8_lossy(&g_cached.stdout),
        "TC-2533: diff --cached after reset --soft HEAD~1 must match Git"
    );
}

/// GIC-09 AC2 (`TC-1065` / `t4018#80`): `GIT_ATTR_SOURCE=<tree-ish>` drives
/// diff funcname & `wordRegex` lookup in both worktree and bare repositories,
/// and invalid/empty `GIT_ATTR_SOURCE` fails closed with exit 128.
#[test]
fn gic09_git_attr_source_diff_funcname_word_regex_and_bare_repo() {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(
        repo.join("a.c"),
        "CUSTOM_HDR foo()\nline1\nline2\nline3\nline4\nfoo.bar\n",
    )
    .expect("write a.c");
    fs::write(repo.join(".gitattributes"), "a.c diff=mycustom\n").expect("write .gitattributes");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "attr-v1"], &repo),
        "tag attr-v1",
    );

    // Remove .gitattributes in c2 and modify line 6 so funcname & wordRegex
    // only apply when reading attributes from `attr-v1`.
    fs::remove_file(repo.join(".gitattributes")).expect("remove .gitattributes");
    fs::write(
        repo.join("a.c"),
        "CUSTOM_HDR foo()\nline1\nline2\nline3\nline4\nfoo.baz\n",
    )
    .expect("update a.c");
    assert_cli_success(&run_libra_command(&["add", "-A"], &repo), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "diff.mycustom.xfuncname", "^CUSTOM_HDR .*"],
            &repo,
        ),
        "config xfuncname",
    );
    assert_cli_success(
        &run_libra_command(&["config", "diff.mycustom.wordRegex", "[a-z]+"], &repo),
        "config wordRegex",
    );

    // Without GIT_ATTR_SOURCE: .gitattributes is gone, so word-diff uses default whitespace.
    let without = run_libra_command(
        &["diff", "--word-diff=plain", "HEAD~1", "HEAD", "--", "a.c"],
        &repo,
    );
    assert_cli_success(&without, "diff without GIT_ATTR_SOURCE");
    let without_str = String::from_utf8_lossy(&without.stdout);
    assert!(
        without_str.contains("[-foo.bar-]{+foo.baz+}"),
        "without GIT_ATTR_SOURCE must use default whitespace word split: {without_str}"
    );

    // With GIT_ATTR_SOURCE=attr-v1: resolves custom funcname AND driver wordRegex from tree.
    let with_env = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(&repo)
        .env("GIT_ATTR_SOURCE", "attr-v1")
        .args(["diff", "--word-diff=plain", "HEAD~1", "HEAD", "--", "a.c"])
        .output()
        .expect("diff with GIT_ATTR_SOURCE");
    assert_cli_success(&with_env, "diff with GIT_ATTR_SOURCE=attr-v1");
    let with_str = String::from_utf8_lossy(&with_env.stdout);
    assert!(
        with_str.contains("@@ ") && with_str.contains("CUSTOM_HDR foo()"),
        "GIT_ATTR_SOURCE=attr-v1 must resolve diff.<driver>.xfuncname: {with_str}"
    );
    assert!(
        with_str.contains("foo.[-bar-]{+baz+}"),
        "GIT_ATTR_SOURCE=attr-v1 must resolve diff.<driver>.wordRegex: {with_str}"
    );

    // Invalid and empty GIT_ATTR_SOURCE must fail closed with exit 128.
    for bad in ["nonexistent-ref", ""] {
        let out = Command::new(env!("CARGO_BIN_EXE_libra"))
            .current_dir(&repo)
            .env("GIT_ATTR_SOURCE", bad)
            .args(["diff", "HEAD~1", "HEAD"])
            .output()
            .expect("diff with bad GIT_ATTR_SOURCE");
        assert_eq!(
            out.status.code(),
            Some(128),
            "bad GIT_ATTR_SOURCE={bad:?} must exit 128, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("bad --attr-source or GIT_ATTR_SOURCE"),
            "stderr must match Git diagnostic: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Bare repository (`--git-dir=bare.git` from outside) with GIT_ATTR_SOURCE=attr-v1.
    let bare = root.path().join("bare.git");
    let clone_out = run_libra_command(
        &[
            "clone",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&clone_out, "clone --bare");
    assert_cli_success(
        &run_libra_command(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "diff.mycustom.xfuncname",
                "^CUSTOM_HDR .*",
            ],
            root.path(),
        ),
        "bare config xfuncname",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "config",
                "diff.mycustom.wordRegex",
                "[a-z]+",
            ],
            root.path(),
        ),
        "bare config wordRegex",
    );
    let bare_diff = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(root.path())
        .env("GIT_ATTR_SOURCE", "attr-v1")
        .args([
            "--git-dir",
            bare.to_str().unwrap(),
            "diff",
            "--word-diff=plain",
            "HEAD~1",
            "HEAD",
            "--",
            "a.c",
        ])
        .output()
        .expect("bare diff with GIT_ATTR_SOURCE");
    assert_cli_success(&bare_diff, "bare diff with GIT_ATTR_SOURCE=attr-v1");
    let bare_str = String::from_utf8_lossy(&bare_diff.stdout);
    assert!(
        bare_str.contains("CUSTOM_HDR foo()") && bare_str.contains("foo.[-bar-]{+baz+}"),
        "bare repo diff with GIT_ATTR_SOURCE must resolve attributes from tree: {bare_str}"
    );
}

#[test]
fn gic02_tc1164_core_quotepath_diff_cached_stat_and_patch() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let non_ascii = "caf\u{00e9}.txt";
    fs::write(p.join(non_ascii), "hello\n").expect("write non-ascii file");
    assert_cli_success(
        &run_libra_command(&["add", non_ascii], p),
        "stage non-ascii",
    );

    // Default `core.quotePath=true` escapes UTF-8 bytes in `--cached --stat` and patch headers.
    let quoted_stat = run_libra_command(&["diff", "--cached", "--stat"], p);
    assert_cli_success(&quoted_stat, "diff --cached --stat default quotePath");
    let quoted_stat_str = String::from_utf8_lossy(&quoted_stat.stdout);
    assert!(
        quoted_stat_str.contains("\"caf\\303\\251.txt\""),
        "default core.quotePath=true must quote non-ASCII path in --stat:\n{quoted_stat_str}"
    );

    // `-c core.quotepath=false` renders the raw UTF-8 filename unquoted (TC-1164).
    let unquoted_stat = run_libra_command(
        &["-c", "core.quotepath=false", "diff", "--cached", "--stat"],
        p,
    );
    assert_cli_success(
        &unquoted_stat,
        "diff --cached --stat with core.quotepath=false",
    );
    let unquoted_stat_str = String::from_utf8_lossy(&unquoted_stat.stdout);
    assert!(
        unquoted_stat_str.contains(non_ascii) && !unquoted_stat_str.contains("\\303\\251"),
        "-c core.quotepath=false must keep non-ASCII path unquoted:\n{unquoted_stat_str}"
    );

    let unquoted_patch = run_libra_command(&["-c", "core.quotepath=false", "diff", "--cached"], p);
    assert_cli_success(&unquoted_patch, "diff --cached with core.quotepath=false");
    let unquoted_patch_str = String::from_utf8_lossy(&unquoted_patch.stdout);
    assert!(
        unquoted_patch_str.contains(&format!("+++ b/{non_ascii}"))
            && !unquoted_patch_str.contains("\\303\\251"),
        "-c core.quotepath=false must keep patch headers unquoted:\n{unquoted_patch_str}"
    );
}
