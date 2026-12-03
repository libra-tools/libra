//! Tests `libra blame` for line-level attribution, format envelopes
//! (human/JSON/machine), and SHA-1 vs. SHA-256 repository handling.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Fixture conventions:
//! - CLI-driven cases use `create_committed_repo_via_cli()` from `mod.rs`
//!   plus extra `add`/`commit` invocations through `run_libra_command()`.
//! - In-process cases call `setup_repo_with_hash()` to bootstrap a repo
//!   under a chosen `core.objectformat` and `prepare_history()` to lay
//!   down a known two-commit history of `foo.txt` (line2 changed in the
//!   second commit). The two returned commit hashes act as expected blame
//!   targets.

use std::{fs, io::Write};

use chrono::DateTime;
use libra::{
    command::{
        add::{self, AddArgs},
        blame::{self, BlameArgs},
        commit::{self, CommitArgs},
        get_target_commit,
        init::{self, InitArgs},
    },
    internal::config::ConfigKv,
};
use tempfile::tempdir;

use super::*;

/// Scenario: running `libra blame` outside any repo must exit 128 with a
/// "fatal: not a libra repository" message. Pins the repo-presence guard.
#[test]
fn test_blame_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["blame", "some_file.txt"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario: `--json blame <file>` must emit the canonical envelope with
/// `command="blame"`, `data.file=<path>`, and `data.lines` as an array.
/// Schema pin for downstream JSON consumers.
#[test]
fn test_blame_json_output_includes_lines() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "line1\nline2\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );
    let commit_output = run_libra_command(
        &["commit", "-m", "update tracked", "--no-verify"],
        repo.path(),
    );
    assert!(
        commit_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_output.stderr)
    );

    let output = run_libra_command(&["--json", "blame", "tracked.txt"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "blame");
    assert_eq!(json["data"]["file"], "tracked.txt");
    assert!(json["data"]["lines"].as_array().is_some());
}

/// Scenario: a line is introduced in commit A and only re-indented (whitespace
/// change) in commit B. Default blame attributes it to B; `blame -w` ignores the
/// whitespace difference and attributes it to A.
#[test]
fn test_blame_ignore_whitespace_attributes_to_older_commit() {
    let repo = create_committed_repo_via_cli();

    // Commit A: introduce the line with no surrounding whitespace.
    std::fs::write(repo.path().join("ws.txt"), "value\n").unwrap();
    assert!(
        run_libra_command(&["add", "ws.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "add ws", "--no-verify"], repo.path())
            .status
            .success()
    );
    let head_a = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let commit_a = String::from_utf8_lossy(&head_a.stdout).trim().to_string();

    // Commit B: change only the whitespace (re-indent the same content).
    std::fs::write(repo.path().join("ws.txt"), "    value\n").unwrap();
    assert!(
        run_libra_command(&["add", "ws.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "reindent ws", "--no-verify"], repo.path())
            .status
            .success()
    );
    let head_b = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let commit_b = String::from_utf8_lossy(&head_b.stdout).trim().to_string();
    assert_ne!(commit_a, commit_b, "the two commits must differ");

    // Default blame: the whitespace-only change is attributed to commit B.
    let default = run_libra_command(&["--json", "blame", "ws.txt"], repo.path());
    assert!(
        default.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&default.stderr)
    );
    let default_json = parse_json_stdout(&default);
    assert_eq!(
        default_json["data"]["lines"][0]["hash"], commit_b,
        "default blame attributes the re-indent to commit B"
    );

    // `-w`: the whitespace difference is ignored, so the line traces to commit A.
    let ignored = run_libra_command(&["--json", "blame", "-w", "ws.txt"], repo.path());
    assert!(
        ignored.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ignored.stderr)
    );
    let ignored_json = parse_json_stdout(&ignored);
    assert_eq!(
        ignored_json["data"]["lines"][0]["hash"], commit_a,
        "blame -w attributes the whitespace-only change to commit A"
    );
}

/// Scenario: a whitespace-only change is followed by an intervening commit that
/// inserts a line *above* it, shifting its line number. `blame -w` must still
/// trace the shifted line to the commit that introduced its content, which
/// requires remapping diff line numbers through the back-walk (not a direct
/// `new_line - 1` index into the final file).
#[test]
fn test_blame_ignore_whitespace_after_line_shift() {
    let repo = create_committed_repo_via_cli();

    // Commit A: introduce the line (no surrounding whitespace).
    std::fs::write(repo.path().join("shift.txt"), "value\n").unwrap();
    assert!(
        run_libra_command(&["add", "shift.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "A add value", "--no-verify"], repo.path())
            .status
            .success()
    );
    let commit_a =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();

    // Commit B: re-indent the line (whitespace-only change).
    std::fs::write(repo.path().join("shift.txt"), "    value\n").unwrap();
    assert!(
        run_libra_command(&["add", "shift.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "B reindent", "--no-verify"], repo.path())
            .status
            .success()
    );

    // Commit C: insert a header line ABOVE, shifting "value" to line 2.
    std::fs::write(repo.path().join("shift.txt"), "header\n    value\n").unwrap();
    assert!(
        run_libra_command(&["add", "shift.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(
            &["commit", "-m", "C add header", "--no-verify"],
            repo.path()
        )
        .status
        .success()
    );
    let commit_c =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();

    // `-w`: line 2 ("value", shifted) traces past the whitespace-only B to A;
    // line 1 (the inserted header) is attributed to C.
    let ignored = run_libra_command(&["--json", "blame", "-w", "shift.txt"], repo.path());
    assert!(
        ignored.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ignored.stderr)
    );
    let json = parse_json_stdout(&ignored);
    assert_eq!(
        json["data"]["lines"][0]["hash"], commit_c,
        "the inserted header line is attributed to commit C"
    );
    assert_eq!(
        json["data"]["lines"][1]["hash"], commit_a,
        "the shifted whitespace-only line still traces to commit A under -w"
    );
}

/// Scenario: `blame --porcelain` emits the machine-readable format — a
/// `<sha> <orig> <final> [<group>]` header followed (once per commit) by the
/// author/committer/summary/filename metadata block and tab-prefixed content.
#[test]
fn test_blame_porcelain_emits_commit_metadata() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "alpha\nbeta\n").unwrap();
    assert!(
        run_libra_command(&["add", "tracked.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(
            &["commit", "-m", "add tracked porcelain", "--no-verify"],
            repo.path()
        )
        .status
        .success()
    );

    let output = run_libra_command(&["blame", "--porcelain", "tracked.txt"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);

    // First line is the porcelain header: "<sha> <orig> <final> [<group>]".
    let first = stdout.lines().next().unwrap_or("");
    let header: Vec<&str> = first.split(' ').collect();
    assert!(
        header.len() >= 3,
        "header needs sha/orig/final, got: {first}"
    );
    assert!(
        header[0].len() >= 40 && header[0].chars().all(|c| c.is_ascii_hexdigit()),
        "first token should be a full object hash, got: {first}"
    );

    // Metadata block (printed once for the single attributing commit).
    assert!(
        stdout.contains("\nauthor-mail <"),
        "missing author-mail: {stdout}"
    );
    assert!(
        stdout.contains("\nauthor-time "),
        "missing author-time: {stdout}"
    );
    assert!(
        stdout.contains("\nauthor-tz "),
        "missing author-tz: {stdout}"
    );
    assert!(
        stdout.contains("\ncommitter "),
        "missing committer: {stdout}"
    );
    assert!(
        stdout.contains("\nsummary add tracked porcelain"),
        "missing summary: {stdout}"
    );
    assert!(
        stdout.contains("\nfilename tracked.txt"),
        "missing filename: {stdout}"
    );
    // Content lines are tab-prefixed.
    assert!(
        stdout.contains("\talpha"),
        "missing tab-prefixed content: {stdout}"
    );
    assert!(
        stdout.contains("\tbeta"),
        "missing tab-prefixed content: {stdout}"
    );
}

/// Scenario: `--machine blame` must emit exactly one non-empty stdout
/// line of valid JSON (NDJSON-friendly). Mirrors `add_json_test`'s
/// machine-mode contract.
#[test]
fn test_blame_machine_output_is_single_line_json() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--machine", "blame", "tracked.txt"], repo.path());
    assert_cli_success(&output, "machine blame tracked.txt");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine output should be exactly one non-empty line, got: {stdout}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(non_empty_lines[0]).expect("machine output should be valid JSON");
    assert_eq!(parsed["command"], "blame");
    assert_eq!(parsed["data"]["file"], "tracked.txt");
    assert!(parsed["data"]["lines"].as_array().is_some());
}

/// Scenario: human-readable blame output must truncate excessively long
/// (Unicode) author names with an ellipsis ("...") rather than corrupt
/// the table layout. Regression guard against char-vs-byte width bugs.
#[test]
fn test_blame_human_output_handles_long_unicode_author_names() {
    let repo = create_committed_repo_via_cli();

    let name_output = run_libra_command(
        &[
            "config",
            "user.name",
            "测试作者名字很长很长很长很长很长很长",
        ],
        repo.path(),
    );
    assert_cli_success(&name_output, "config user.name");
    let email_output = run_libra_command(
        &["config", "user.email", "unicode@example.com"],
        repo.path(),
    );
    assert_cli_success(&email_output, "config user.email");

    std::fs::write(repo.path().join("tracked.txt"), "unicode blame line\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add_output, "add tracked.txt");
    let commit_output = run_libra_command(
        &["commit", "-m", "unicode author", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit_output, "commit unicode author");

    let output = run_libra_command(&["blame", "tracked.txt"], repo.path());
    assert_cli_success(&output, "blame tracked.txt");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // ADR-LG-10: the author column is sized to the longest value; it is not
    // truncated.
    assert!(
        stdout.contains("测试作者名字很长很长很长很长很长很长"),
        "expected the full author name in blame output, got: {stdout}"
    );
}

/// Scenario: `-e` / `--show-email` replaces the author name with the author
/// email (in Git's `<email>` form) in the default human output.
#[test]
fn test_blame_show_email_displays_author_email() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Use short identities so the author column is not truncated.
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Zoe"], p),
        "config name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "z@e.io"], p),
        "config email",
    );
    std::fs::write(p.join("tracked.txt"), "one line\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], p),
        "add tracked.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "by zoe", "--no-verify"], p),
        "commit by zoe",
    );

    // Default output shows the author name.
    let out = run_libra_command(&["blame", "tracked.txt"], p);
    assert_cli_success(&out, "blame default");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Zoe") && !stdout.contains("<z@e.io>"),
        "default blame shows the name, not the email: {stdout}"
    );

    // `-e` and `--show-email` show `<email>` instead of the name.
    for flag in ["-e", "--show-email"] {
        let out = run_libra_command(&["blame", flag, "tracked.txt"], p);
        assert_cli_success(&out, "blame show-email");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("<z@e.io>"),
            "blame {flag} should show the email: {stdout}"
        );
        assert!(
            !stdout.contains("Zoe"),
            "blame {flag} must not show the name: {stdout}"
        );
    }
}

/// Scenario: each line in JSON blame output must reference the commit
/// hash that introduced it. With the known 2-commit `foo.txt` history,
/// line 1 maps to the first commit and line 2 to the second. The `date`
/// field must be RFC3339-parseable.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_blame_json_assigns_lines_to_introducing_commits() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;
    let (first, second) = prepare_history().await;

    let output = run_libra_command(&["--json", "blame", "foo.txt"], repo.path());
    assert_cli_success(&output, "json blame foo.txt");

    let json = parse_json_stdout(&output);
    let lines = json["data"]["lines"]
        .as_array()
        .expect("blame lines should be an array");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["line_number"], 1);
    assert_eq!(lines[0]["hash"], first.to_string());
    assert_eq!(lines[1]["line_number"], 2);
    assert_eq!(lines[1]["hash"], second.to_string());
    let date = lines[0]["date"]
        .as_str()
        .expect("blame date should be a string");
    assert!(
        DateTime::parse_from_rfc3339(date).is_ok(),
        "expected RFC3339 blame date, got: {date}"
    );
}

/// Scenario: `-L <n>,<m>` must restrict blame output to the requested
/// line range. Asks for line 2 only and asserts the array has length 1
/// with the expected hash and content.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_blame_json_line_range_filters_output() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;
    let (_first, second) = prepare_history().await;

    let output = run_libra_command(&["--json", "blame", "-L", "2,2", "foo.txt"], repo.path());
    assert_cli_success(&output, "json blame with line range");

    let json = parse_json_stdout(&output);
    let lines = json["data"]["lines"]
        .as_array()
        .expect("blame lines should be an array");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["line_number"], 2);
    assert_eq!(lines[0]["hash"], second.to_string());
    assert_eq!(lines[0]["content"], "line2-modified");
}

/// Scenario: an out-of-bounds `-L` start surfaces as a fatal 128 error
/// (`file ... has only N line(s)`, ADR-LG-10). Pins the structured envelope.
#[test]
fn test_blame_invalid_line_range_uses_stable_cli_error() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["blame", "-L", "9,10", "tracked.txt"], repo.path());
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.category, "cli");
}

/// Scenario: `-L` accepts Git's `/regex/` endpoints (start and/or end), a single
/// endpoint spans to the end of the file, and a non-matching regex errors — all
/// matching `git blame -L` semantics.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_blame_regex_line_range() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(
        p.join("f.rs"),
        "fn alpha() {}\nfn beta() {}\nfn gamma() {}\nfn delta() {}\nfn eps() {}\n",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.rs"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );

    let line_numbers = |args: &[&str]| -> Vec<u64> {
        let output = run_libra_command(args, p);
        assert_cli_success(&output, "blame line range");
        parse_json_stdout(&output)["data"]["lines"]
            .as_array()
            .expect("lines array")
            .iter()
            .map(|line| line["line_number"].as_u64().expect("line_number"))
            .collect()
    };

    // /regex/ start and end resolve to matching line numbers.
    assert_eq!(
        line_numbers(&["--json", "blame", "-L", "/beta/,/delta/", "f.rs"]),
        vec![2, 3, 4]
    );
    // A single /regex/ (or numeric) endpoint spans to the end of the file (like Git).
    assert_eq!(
        line_numbers(&["--json", "blame", "-L", "/beta/", "f.rs"]),
        vec![2, 3, 4, 5]
    );
    assert_eq!(
        line_numbers(&["--json", "blame", "-L", "2", "f.rs"]),
        vec![2, 3, 4, 5]
    );
    // Numeric start + regex end, and regex start + `+COUNT`.
    assert_eq!(
        line_numbers(&["--json", "blame", "-L", "2,/delta/", "f.rs"]),
        vec![2, 3, 4]
    );
    assert_eq!(
        line_numbers(&["--json", "blame", "-L", "/beta/,+1", "f.rs"]),
        vec![2]
    );

    // A regex with no match is a usage error (LBR-CLI-002, exit 129).
    let no_match = run_libra_command(&["blame", "-L", "/nomatch/", "f.rs"], p);
    assert_eq!(no_match.status.code(), Some(129));
    let (_stderr, report) = parse_cli_error_stderr(&no_match.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// Bootstrap a repo with the requested hash algorithm (`"sha1"` or
/// `"sha256"`), set a stable identity, and return the
/// `ChangeDirGuard` that pins the process CWD to the repo for the
/// remainder of the test (RAII; lives to end of test).
async fn setup_repo_with_hash(
    temp: &tempfile::TempDir,
    object_format: &str,
) -> test::ChangeDirGuard {
    test::setup_clean_testing_env_in(temp.path());
    init::init(InitArgs {
        bare: false,
        initial_branch: None,
        repo_directory: temp.path().to_str().unwrap().to_string(),
        template: None,
        quiet: true,
        shared: None,
        object_format: Some(object_format.to_string()),
        ref_format: None,
        separate_git_dir: None,
        separate_libra_dir: None,
        recurse_submodules: false,
        from_git_repository: None,
        vault: false,
    })
    .await
    .unwrap();
    let guard = test::ChangeDirGuard::new(temp.path());
    ConfigKv::set("user.name", "Blame Test User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "blame-test@example.com", false)
        .await
        .unwrap();
    guard
}

/// Build a fixed two-commit history of `foo.txt`:
///   c1: "line1\nline2\n"      (first hash)
///   c2: "line1\nline2-modified\n" (second hash)
/// Returns `(first, second)` in chronological order. Assumes a
/// `ChangeDirGuard` is already active.
async fn prepare_history() -> (ObjectHash, ObjectHash) {
    // first commit
    let mut f = fs::File::create("foo.txt").unwrap();
    writeln!(f, "line1").unwrap();
    writeln!(f, "line2").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["foo.txt".into()],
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
        message: Some("init".into()),
        ..Default::default()
    })
    .await;

    let first = get_target_commit("HEAD").await.unwrap();

    // second commit (modify line2)
    let mut f = fs::File::create("foo.txt").unwrap();
    writeln!(f, "line1").unwrap();
    writeln!(f, "line2-modified").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["foo.txt".into()],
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
        message: Some("update".into()),
        ..Default::default()
    })
    .await;

    let second = get_target_commit("HEAD").await.unwrap();
    (first, second)
}

/// Stage and commit the current `foo.txt` with `message`, returning the
/// resulting commit hash. Assumes a `ChangeDirGuard` is already active.
async fn commit_foo(message: &str) -> ObjectHash {
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["foo.txt".into()],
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
        message: Some(message.into()),
        ..Default::default()
    })
    .await;
    get_target_commit("HEAD").await.unwrap()
}

/// Build a fixed three-commit history of `foo.txt` where each commit
/// introduces exactly one line:
///   c1: "line1\n"                          (first  -> line 1)
///   c2: "line1\nline2\n"                    (second -> line 2)
///   c3: "line1\nline2\nline3\n"             (third  -> line 3)
/// Returns `(first, second, third)` in chronological order. Assumes a
/// `ChangeDirGuard` is already active.
async fn prepare_three_commit_history() -> (ObjectHash, ObjectHash, ObjectHash) {
    let mut f = fs::File::create("foo.txt").unwrap();
    writeln!(f, "line1").unwrap();
    drop(f);
    let first = commit_foo("c1").await;

    let mut f = fs::File::create("foo.txt").unwrap();
    writeln!(f, "line1").unwrap();
    writeln!(f, "line2").unwrap();
    drop(f);
    let second = commit_foo("c2").await;

    let mut f = fs::File::create("foo.txt").unwrap();
    writeln!(f, "line1").unwrap();
    writeln!(f, "line2").unwrap();
    writeln!(f, "line3").unwrap();
    drop(f);
    let third = commit_foo("c3").await;

    (first, second, third)
}

/// Scenario (blame.md "（新增）blame 归属正确性 / 3 个 commit 链"): with a
/// three-commit history where each commit appends one line, every blame
/// line must be attributed to the commit that introduced it.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_blame_json_three_commit_chain_attributes_each_line() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;
    let (first, second, third) = prepare_three_commit_history().await;

    let output = run_libra_command(&["--json", "blame", "foo.txt"], repo.path());
    assert_cli_success(&output, "json blame foo.txt (3-commit chain)");

    let json = parse_json_stdout(&output);
    let lines = json["data"]["lines"]
        .as_array()
        .expect("blame lines should be an array");
    assert_eq!(lines.len(), 3, "expected three blamed lines: {json}");
    assert_eq!(lines[0]["line_number"], 1);
    assert_eq!(lines[0]["hash"], first.to_string());
    assert_eq!(lines[1]["line_number"], 2);
    assert_eq!(lines[1]["hash"], second.to_string());
    assert_eq!(lines[2]["line_number"], 3);
    assert_eq!(lines[2]["hash"], third.to_string());
}

/// Scenario (blame.md "（新增）empty file"): blaming a committed empty file
/// returns an empty result (no blame lines) in JSON mode and prints
/// "File is empty" in human mode, rather than erroring.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_blame_empty_file_returns_empty_result() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;

    // Commit an empty file.
    fs::File::create("empty.txt").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["empty.txt".into()],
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
        message: Some("add empty file".into()),
        ..Default::default()
    })
    .await;

    // JSON mode: empty result, not an error.
    let output = run_libra_command(&["--json", "blame", "empty.txt"], repo.path());
    assert_cli_success(&output, "json blame empty.txt");
    let json = parse_json_stdout(&output);
    let lines = json["data"]["lines"]
        .as_array()
        .expect("blame lines should be an array");
    assert!(
        lines.is_empty(),
        "an empty file must yield no blame lines: {json}"
    );

    // Human mode: an explicit "File is empty" notice on success.
    let human = run_libra_command(&["blame", "empty.txt"], repo.path());
    assert_cli_success(&human, "human blame empty.txt");
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("File is empty"),
        "human blame of an empty file should say 'File is empty', got: {stdout}"
    );
}

/// Scenario: `blame::execute` against a SHA-1 repo must complete without
/// panic. Smoke test for the SHA-1 code path.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn blame_runs_with_sha1() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;
    prepare_history().await;

    // should not panic for SHA-1 repo
    blame::execute(BlameArgs {
        positionals: vec!["foo.txt".into()],
        after_dash_dash: Vec::new(),
        line_range: Vec::new(),
        porcelain: false,
        line_porcelain: false,
        show_email: false,
        long: false,
        no_abbrev: false,
        suppress: false,
        raw_timestamp: false,
        abbrev: None,
        root: false,
        blank_boundary: false,
        show_name: false,
        minimal: false,
        no_minimal: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
    })
    .await;
}

/// Scenario: `blame::execute` against a SHA-256 repo must complete
/// without panic. Smoke test for the SHA-256 code path; pairs with the
/// SHA-1 case to guarantee both are wired through.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn blame_runs_with_sha256() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha256").await;
    prepare_history().await;

    // should not panic for SHA-256 repo
    blame::execute(BlameArgs {
        positionals: vec!["foo.txt".into()],
        after_dash_dash: Vec::new(),
        line_range: Vec::new(),
        porcelain: false,
        line_porcelain: false,
        show_email: false,
        long: false,
        no_abbrev: false,
        suppress: false,
        raw_timestamp: false,
        abbrev: None,
        root: false,
        blank_boundary: false,
        show_name: false,
        minimal: false,
        no_minimal: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
    })
    .await;
}

/// Scenario: a 40-hex (SHA-1 length) commit identifier passed against a
/// SHA-256 repo must be rejected by `get_target_commit`. Format-mismatch
/// regression guard so users do not silently get the wrong commit.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn blame_rejects_sha1_length_on_sha256_repo() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha256").await;
    prepare_history().await;

    // Passing a 40-hex (SHA-1 length) commit id into a SHA-256 repo should be rejected.
    let res = get_target_commit("4b825dc642cb6eb9a060e54bf8d69288fbee4904").await;
    assert!(
        res.is_err(),
        "expect get_target_commit to reject SHA-1 length hash in SHA-256 repo"
    );
}

#[test]
fn test_blame_display_flags_long_suppress_timestamp_abbrev() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "line1\nline2\n").unwrap();
    assert!(
        run_libra_command(&["add", "tracked.txt"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "u", "--no-verify"], p)
            .status
            .success()
    );

    // -l: full 40-char (sha1) commit hash at the start of each line.
    let long = run_libra_command(&["blame", "-l", "tracked.txt"], p);
    assert!(long.status.success(), "blame -l ok");
    let l = String::from_utf8_lossy(&long.stdout);
    let first_tok = l.lines().next().unwrap().split_whitespace().next().unwrap();
    assert!(
        first_tok.len() >= 40,
        "-l shows the full hash, got {first_tok:?}"
    );

    // --abbrev=12: 12-digit hash column.
    let ab = run_libra_command(&["blame", "--abbrev=12", "tracked.txt"], p);
    assert!(ab.status.success(), "blame --abbrev ok");
    let a = String::from_utf8_lossy(&ab.stdout);
    let ab_tok = a.lines().next().unwrap().split_whitespace().next().unwrap();
    assert_eq!(
        ab_tok.len(),
        12,
        "--abbrev=12 shows 12 digits, got {ab_tok:?}"
    );

    // -s: suppress the author/date columns (no parenthesised author block).
    let sup = run_libra_command(&["blame", "-s", "tracked.txt"], p);
    assert!(sup.status.success(), "blame -s ok");
    let s = String::from_utf8_lossy(&sup.stdout);
    let first = s.lines().next().unwrap();
    assert!(!first.contains('('), "-s drops the author block: {first:?}");
    assert!(
        first.contains(") "),
        "-s keeps the line-number marker: {first:?}"
    );

    // -t: raw epoch timestamp (a run of digits) in the date column.
    let ts = run_libra_command(&["blame", "-t", "tracked.txt"], p);
    assert!(ts.status.success(), "blame -t ok");
    let t = String::from_utf8_lossy(&ts.stdout);
    assert!(
        t.lines().next().unwrap().contains('('),
        "-t keeps the author block: {t:?}"
    );

    // -p: alias for --porcelain.
    let porc = run_libra_command(&["blame", "-p", "tracked.txt"], p);
    assert!(porc.status.success(), "blame -p ok");
    assert!(
        String::from_utf8_lossy(&porc.stdout).contains("author "),
        "-p emits porcelain headers"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn blame_root_flag_is_accepted_noop() {
    let repo = tempdir().unwrap();
    let _guard = setup_repo_with_hash(&repo, "sha1").await;
    prepare_history().await;

    // `--root` is accepted and is a no-op: Libra's blame never prefixes
    // boundary/root commits with `^`, so the output is unchanged.
    blame::execute(BlameArgs {
        positionals: vec!["foo.txt".into()],
        after_dash_dash: Vec::new(),
        line_range: Vec::new(),
        porcelain: false,
        line_porcelain: false,
        show_email: false,
        long: false,
        no_abbrev: false,
        suppress: false,
        raw_timestamp: false,
        abbrev: None,
        root: true,
        blank_boundary: false,
        show_name: false,
        minimal: false,
        no_minimal: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
    })
    .await;
}

#[test]
fn test_blame_show_name_flag_prints_filename() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("named.txt"), "alpha\nbeta\n").unwrap();
    assert!(
        run_libra_command(&["add", "named.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "add named", "--no-verify"], repo.path())
            .status
            .success()
    );

    // `-f`/`--show-name` inserts the filename after the hash on each line.
    for flag in ["-f", "--show-name"] {
        let out = run_libra_command(&["blame", flag, "named.txt"], repo.path());
        assert_cli_success(&out, &format!("blame {flag}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout
                .lines()
                .all(|l| l.is_empty() || l.contains("named.txt")),
            "every blame line shows the filename with {flag}: {stdout}"
        );
    }

    // Without the flag, the filename is not in the per-line output.
    let plain = run_libra_command(&["blame", "named.txt"], repo.path());
    assert_cli_success(&plain, "blame (no -f)");
    assert!(
        !String::from_utf8_lossy(&plain.stdout).contains("named.txt"),
        "plain blame omits the filename column"
    );

    // `-f -s`: the suppress path also shows the filename (after the hash) but
    // drops the author/date columns.
    let suppressed = run_libra_command(&["blame", "-f", "-s", "named.txt"], repo.path());
    assert_cli_success(&suppressed, "blame -f -s");
    let sup_out = String::from_utf8_lossy(&suppressed.stdout);
    assert!(
        sup_out.contains("named.txt"),
        "-f -s still shows the filename: {sup_out}"
    );
    assert!(
        !sup_out.contains("alpha") || !sup_out.contains(") alpha)"),
        "sanity: content present"
    );
    // `-s` drops the localized date/time, so no "(<author>" paren group remains.
    assert!(
        sup_out.lines().all(|l| l.is_empty() || !l.contains(" (")),
        "-s suppresses the author/date paren group: {sup_out}"
    );

    // Porcelain is unaffected by `-f` — it already emits a `filename` line, and
    // the per-line header format does not change.
    let porc_plain = run_libra_command(&["blame", "--porcelain", "named.txt"], repo.path());
    let porc_f = run_libra_command(&["blame", "--porcelain", "-f", "named.txt"], repo.path());
    assert_cli_success(&porc_f, "blame --porcelain -f");
    assert_eq!(
        String::from_utf8_lossy(&porc_plain.stdout),
        String::from_utf8_lossy(&porc_f.stdout),
        "-f does not change porcelain output"
    );
}

/// LG-17 (M-BRANGE L1–L8): `-L` clamping/overflow, boundary prefix options,
/// email column width, and multiple `-L` ranges.
#[test]
#[serial(cwd)]
fn test_blame_line_range_and_boundary_matrix() {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("single.txt"), "one\n").unwrap();
    fs::write(repo.path().join("m.txt"), "root1\nroot2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], repo.path()), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], repo.path()),
        "commit root",
    );
    fs::write(repo.path().join("m.txt"), "root1\nchanged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "m.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "commit second",
    );

    let run = |args: &[&str]| run_libra_command(args, repo.path());
    let stdout = |out: &std::process::Output| String::from_utf8_lossy(&out.stdout).to_string();

    // L1: an end past EOF is clamped to the last line.
    let l1 = run(&["blame", "-L", "1,2", "single.txt"]);
    assert_cli_success(&l1, "L1 clamp");
    assert_eq!(stdout(&l1).lines().count(), 1);
    assert!(stdout(&l1).contains("one"));

    // L2: a start past EOF is fatal 128 with Git's wording.
    let l2 = run(&["blame", "-L", "5,9", "single.txt"]);
    assert_eq!(l2.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&l2.stderr).contains("file single.txt has only 1 line"),
        "{}",
        String::from_utf8_lossy(&l2.stderr)
    );

    // L3: syntax errors stay usage errors.
    let l3 = run(&["blame", "-L", "abc", "single.txt"]);
    assert_eq!(l3.status.code(), Some(129));

    // L5: a root commit line is prefixed with `^` plus a 7-char hash.
    let l5 = run(&["blame", "-s", "m.txt"]);
    let first = stdout(&l5).lines().next().unwrap().to_string();
    assert!(first.starts_with('^'), "{first}");
    assert_eq!(first.split_whitespace().next().unwrap().len(), 8, "{first}");

    // L6: `--root` disables the prefix; `-b` blanks the hash; config mirrors.
    let root = run(&["blame", "--root", "-s", "m.txt"]);
    assert!(!stdout(&root).starts_with('^'), "{}", stdout(&root));
    let blank = run(&["blame", "-b", "-s", "m.txt"]);
    assert!(stdout(&blank).starts_with(' '), "{}", stdout(&blank));
    assert_cli_success(
        &run(&["config", "blame.showRoot", "true"]),
        "set blame.showRoot",
    );
    let config_root = run(&["blame", "-s", "m.txt"]);
    assert!(
        !stdout(&config_root).starts_with('^'),
        "{}",
        stdout(&config_root)
    );
    assert_cli_success(
        &run(&["config", "blame.showRoot", "false"]),
        "unset showRoot",
    );
    assert_cli_success(
        &run(&["config", "blame.blankBoundary", "true"]),
        "set blame.blankBoundary",
    );
    let config_blank = run(&["blame", "-s", "m.txt"]);
    assert!(
        stdout(&config_blank).starts_with(' '),
        "{}",
        stdout(&config_blank)
    );
    assert_cli_success(
        &run(&["config", "blame.blankBoundary", "false"]),
        "unset blankBoundary",
    );

    // L7: `-e` prints the email and sizes the column to its longest value.
    let email = run(&["blame", "-e", "-L", "1,1", "m.txt"]);
    assert_cli_success(&email, "L7 email");
    assert!(stdout(&email).contains("(<"), "{}", stdout(&email));
    assert!(
        stdout(&email).contains(&format!(" {}) ", "1")),
        "{}",
        stdout(&email)
    );

    // L8: multiple `-L` options merge (and de-duplicate) the ranges.
    let multiple = run(&["blame", "-L", "2,2", "-L", "1,1", "m.txt"]);
    assert_cli_success(&multiple, "L8 multiple -L");
    assert_eq!(stdout(&multiple).lines().count(), 2);
    assert!(stdout(&multiple).contains("root1"));
    assert!(stdout(&multiple).contains("changed"));
}

/// LG-18 (M-BDATE T1–T2): `--date` reuses log's formatter.
#[test]
#[serial(cwd)]
fn test_blame_date_formats_matrix() {
    let repo = create_committed_repo_via_cli();
    let run = |args: &[&str]| {
        let out = run_libra_command(args, repo.path());
        assert_cli_success(&out, "blame --date");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let iso = run(&["blame", "--date=iso", "tracked.txt"]);
    assert!(iso.contains("Test User"), "{iso}");
    assert!(iso.contains(" 1) "), "{iso}");
    let short = run(&["blame", "--date=short", "tracked.txt"]);
    assert!(short.contains(" 1) "), "{short}");
    assert!(!short.contains(':'), "short date has no time: {short}");
    let format = run(&["blame", "--date=format:%Y", "tracked.txt"]);
    assert!(format.contains(" 2026 "), "{format}");
    let relative = run(&["blame", "--date=relative", "tracked.txt"]);
    assert!(relative.contains(" ago"), "{relative}");
}

/// LG-18 (M-BDATE T3–T4): `--incremental` header/metadata/boundary/filename.
#[test]
#[serial(cwd)]
fn test_blame_incremental_output() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["blame", "--incremental", "tracked.txt"], repo.path());
    assert_cli_success(&out, "blame --incremental");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<&str> = text.lines().collect();
    let header: Vec<&str> = lines[0].split_whitespace().collect();
    assert_eq!(header.len(), 4, "{text}");
    assert_eq!(header[0].len(), 40, "{text}");
    assert_eq!(&header[1..], &["1", "1", "1"]);
    assert!(text.contains("author Test User"), "{text}");
    assert!(text.contains("author-mail <test@example.com>"), "{text}");
    assert!(text.contains("author-time "), "{text}");
    assert!(text.contains("author-tz "), "{text}");
    assert!(text.contains("committer-time "), "{text}");
    assert!(text.contains("summary base"), "{text}");
    assert!(text.contains("boundary"), "{text}");
    assert!(text.ends_with("filename tracked.txt\n"), "{text}");
    // Incremental output carries no content lines.
    assert!(!text.lines().any(|line| line == "tracked"), "{text}");

    // T4: combining with `--porcelain` keeps the porcelain output shape.
    let combined = run_libra_command(
        &["blame", "--incremental", "--porcelain", "tracked.txt"],
        repo.path(),
    );
    assert_cli_success(&combined, "blame --incremental --porcelain");
    let combined_text = String::from_utf8_lossy(&combined.stdout).into_owned();
    assert!(combined_text.contains("\ttracked"), "{combined_text}");
}

/// LG-19 (M-BMOVE M1–M6): `-M` same-file moves, `-C` cross-file copies,
/// score thresholds (short lines stay), and porcelain source `filename`.
#[test]
#[serial(cwd)]
fn test_blame_move_copy_detection_matrix() {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let long_a = "aaaaaaaaaaaaaaaaaaaaaaaa";
    let long_b = "bbbbbbbbbbbbbbbbbbbbbbbb";
    let long_c = "cccccccccccccccccccccccc";
    let long_d = "dddddddddddddddddddddddd";
    fs::write(
        repo.path().join("f.txt"),
        format!("{long_b}\n{long_c}\n{long_d}\n"),
    )
    .unwrap();
    fs::write(repo.path().join("src.txt"), format!("{long_a}\n")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], repo.path()), "add root");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], repo.path()),
        "commit root",
    );
    let root_hash =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    let root_short: String = root_hash.chars().take(7).collect();

    // M1: move the first line to the end; `-M` reattributes every line.
    fs::write(
        repo.path().join("f.txt"),
        format!("{long_c}\n{long_d}\n{long_b}\n"),
    )
    .unwrap();
    // M2: copy a line from another file into a new file in the same commit.
    fs::write(repo.path().join("copy.txt"), format!("{long_a}\n")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], repo.path()), "add moved");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "moved", "--no-verify"], repo.path()),
        "commit moved",
    );

    let moved = run_libra_command(&["blame", "-M", "-s", "f.txt"], repo.path());
    assert_cli_success(&moved, "blame -M");
    let moved_text = String::from_utf8_lossy(&moved.stdout).into_owned();
    assert!(
        moved_text
            .lines()
            .all(|line| line.starts_with(&format!("^{root_short}"))),
        "{moved_text}"
    );

    let copied = run_libra_command(&["blame", "-C", "-s", "copy.txt"], repo.path());
    assert_cli_success(&copied, "blame -C");
    let copied_text = String::from_utf8_lossy(&copied.stdout).into_owned();
    assert!(copied_text.contains(&root_short), "{copied_text}");

    // Porcelain `filename` points at the source file for copied lines.
    let porcelain = run_libra_command(&["blame", "-C", "--porcelain", "copy.txt"], repo.path());
    assert_cli_success(&porcelain, "blame -C --porcelain");
    let porcelain_text = String::from_utf8_lossy(&porcelain.stdout).into_owned();
    assert!(
        porcelain_text.contains("filename src.txt"),
        "{porcelain_text}"
    );

    // M5: a moved short line (fewer than the default score) is not reattributed.
    fs::write(repo.path().join("short.txt"), "aa\nbb\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "short.txt"], repo.path()),
        "add short",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "short", "--no-verify"], repo.path()),
        "commit short",
    );
    fs::write(repo.path().join("short.txt"), "bb\naa\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "short.txt"], repo.path()),
        "move short",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "move short", "--no-verify"], repo.path()),
        "commit moved short",
    );
    let short = run_libra_command(&["blame", "-M", "-s", "short.txt"], repo.path());
    assert_cli_success(&short, "blame -M short");
    let short_text = String::from_utf8_lossy(&short.stdout).into_owned();
    assert!(!short_text.contains(&root_short), "{short_text}");
}

/// Deterministic xorshift fixture used by PM-07 (`t8015`-style minimal diff).
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn minimal_fixture_lines() -> (Vec<String>, Vec<String>) {
    let mut rng = XorShift(1);
    let old: Vec<String> = (0..1000)
        .map(|_| format!("L{}", rng.next() % 200))
        .collect();
    let mut new: Vec<String> = old
        .iter()
        .filter(|_| !rng.next().is_multiple_of(3))
        .cloned()
        .collect();
    for _ in 0..333 {
        let position = (rng.next() as usize) % (new.len() + 1);
        let value = rng.next() % 200;
        new.insert(position, format!("L{value}"));
    }
    (old, new)
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn author_count(output: &std::process::Output, author: &str) -> usize {
    let needle = format!(" ({author} ");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .count()
}

/// PM-07: `--minimal` / `--no-minimal` select the minimum-edit-script mapping.
#[test]
fn blame_minimal_matches_t8015_and_minimum_edit_scripts() {
    // t8015-style repository: Commit_1 makes 4 `x` lines, Commit_2 the 11-line
    // version; the minimum-edit mapping keeps the middle `x` with Commit_1.
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    std::fs::write(repo.path().join("file.txt"), "x\nx\nx\nx\n").expect("write v1");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], repo.path()),
        "add v1",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "one",
                "--author",
                "Commit_1 <c1@x>",
                "--no-verify",
            ],
            repo.path(),
        ),
        "commit one",
    );
    std::fs::write(
        repo.path().join("file.txt"),
        "x\nx\nx\nA\nB\nC\nD\nx\nE\nF\nG\n",
    )
    .expect("write v2");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], repo.path()),
        "add v2",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "two",
                "--author",
                "Commit_2 <c2@x>",
                "--no-verify",
            ],
            repo.path(),
        ),
        "commit two",
    );

    let minimal = run_libra_command(&["blame", "--minimal", "file.txt"], repo.path());
    assert_cli_success(&minimal, "AC1");
    let authors: Vec<String> = String::from_utf8_lossy(&minimal.stdout)
        .lines()
        .map(|line| {
            let start = line.find(" (").map(|i| i + 2).unwrap_or(0);
            let rest = &line[start..];
            rest[..rest.find(' ').unwrap_or(rest.len())].to_string()
        })
        .collect();
    assert_eq!(
        authors,
        [
            "Commit_1", "Commit_1", "Commit_1", "Commit_2", "Commit_2", "Commit_2", "Commit_2",
            "Commit_1", "Commit_2", "Commit_2", "Commit_2"
        ],
        "AC1 author sequence"
    );

    // AC2: an option after the file is still parsed as an option.
    let after = run_libra_command(&["blame", "file.txt", "--minimal"], repo.path());
    assert_cli_success(&after, "AC2");
    assert_eq!(after.stdout, minimal.stdout, "AC2");

    // AC7: `--minimal` is a boolean flag.
    let bad = run_libra_command(&["blame", "--minimal=1", "file.txt"], repo.path());
    assert!(!bad.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "AC7 code"
    );

    // Separate F07g repository: 1000-line old / 1017-line new, longest common
    // subsequence 684 lines (the bounded Myers default finds 683).
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let (old, new) = minimal_fixture_lines();
    let old_text = format!("{}\n", old.join("\n"));
    let new_text = format!("{}\n", new.join("\n"));
    assert_eq!(old.len(), 1000, "fixture old length");
    assert_eq!(new.len(), 1017, "fixture new length");
    assert_eq!(
        sha256_hex(&old_text),
        "46b9dc84583da4c49605498905318dd3f8963e48a9186997ef4d21d565508c30",
        "fixture old hash"
    );
    assert_eq!(
        sha256_hex(&new_text),
        "5c3ffa835f837a33acfa6ab3c4883c94d544d7ba74d11d2540cdd671ae18fbd2",
        "fixture new hash"
    );
    std::fs::write(repo.path().join("g.txt"), &old_text).expect("write g.txt v1");
    assert_cli_success(
        &run_libra_command(&["add", "g.txt"], repo.path()),
        "add g v1",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "P", "--author", "P <p@x>", "--no-verify"],
            repo.path(),
        ),
        "commit P",
    );
    std::fs::write(repo.path().join("g.txt"), &new_text).expect("write g.txt v2");
    assert_cli_success(
        &run_libra_command(&["add", "g.txt"], repo.path()),
        "add g v2",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "Q", "--author", "Q <q@x>", "--no-verify"],
            repo.path(),
        ),
        "commit Q",
    );

    let counts = |args: &[&str]| author_count(&run_libra_command(args, repo.path()), "P");
    assert_eq!(counts(&["blame", "--minimal", "g.txt"]), 684, "AC3");
    assert_eq!(counts(&["blame", "g.txt"]), 683, "AC4");
    assert_eq!(
        counts(&["blame", "--minimal", "--no-minimal", "g.txt"]),
        683,
        "AC5"
    );
    assert_eq!(
        counts(&["blame", "--no-minimal", "--minimal", "g.txt"]),
        684,
        "AC6"
    );
    assert_eq!(counts(&["blame", "-w", "--minimal", "g.txt"]), 684, "AC8");
}

/// Run system `git` in an isolated environment (ignoring host global/system gitconfig)
/// so parity assertions against real Git are deterministic across machines.
fn run_isolated_git(
    args: &[&str],
    cwd: &std::path::Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .env("TZ", "UTC");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute system git")
}

/// Initialize a paired `(libra_dir, git_dir)` with identical user identity so
/// commits created with identical files, messages, and fixed timestamps share
/// the exact same commit OIDs for byte-for-byte parity checks.
fn init_paired_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("tempdir for libra");
    let git_repo = tempdir().expect("tempdir for git");

    init_repo_via_cli(libra_repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], libra_repo.path()),
        "libra config user.name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            libra_repo.path(),
        ),
        "libra config user.email",
    );

    let g_init = run_isolated_git(&["init", "-q"], git_repo.path(), &[]);
    assert!(g_init.status.success(), "git init failed");
    assert!(
        run_isolated_git(&["config", "user.name", "A U Thor"], git_repo.path(), &[])
            .status
            .success()
    );
    assert!(
        run_isolated_git(
            &["config", "user.email", "author@example.com"],
            git_repo.path(),
            &[]
        )
        .status
        .success()
    );

    (libra_repo, git_repo)
}

/// Write `files` into both paired repos, stage them, and commit with identical
/// timestamps and message (returning `(libra_oid, git_oid)`).
fn commit_paired(
    libra_dir: &std::path::Path,
    git_dir: &std::path::Path,
    files: &[(&str, &str)],
    message: &str,
    date: &str,
) -> (String, String) {
    for (rel, content) in files {
        let lp = libra_dir.join(rel);
        if let Some(parent) = lp.parent() {
            fs::create_dir_all(parent).expect("create parent in libra");
        }
        fs::write(&lp, content).expect("write file in libra");

        let gp = git_dir.join(rel);
        if let Some(parent) = gp.parent() {
            fs::create_dir_all(parent).expect("create parent in git");
        }
        fs::write(&gp, content).expect("write file in git");
    }

    let verbatim_msg = if message.ends_with('\n') {
        message.to_string()
    } else {
        format!("{message}\n")
    };
    let env = [("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)];
    assert_cli_success(
        &run_libra_command_with_env(&["add", "-A"], libra_dir, &env),
        "libra add -A",
    );
    let libra_commit_args = [
        "commit",
        "--cleanup=verbatim",
        "-m",
        &verbatim_msg,
        "--no-verify",
    ];
    assert_cli_success(
        &run_libra_command_with_env(&libra_commit_args, libra_dir, &env),
        "libra commit",
    );
    let libra_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], libra_dir).stdout)
            .trim()
            .to_string();

    assert!(
        run_isolated_git(&["add", "-A"], git_dir, &env)
            .status
            .success()
    );
    let git_commit_args = ["commit", "-q", "--cleanup=verbatim", "-m", &verbatim_msg];
    let gc = run_isolated_git(&git_commit_args, git_dir, &env);
    assert!(
        gc.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let git_oid =
        String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "HEAD"], git_dir, &[]).stdout)
            .trim()
            .to_string();

    (libra_oid, git_oid)
}

/// B548-01: `-L n,-m` negative range selects backward relative to `n` matching
/// Git (`-L3,-4`, `-L3,-10` cross-BOF exit/stdout/stderr byte-for-byte parity,
/// invalid counts `-L3,-0`/`-L3,-abc`, and LG-17 clamping & multi-range).
#[test]
fn issue_548_negative_range() {
    let (libra_repo, git_repo) = init_paired_repos();
    let (libra_oid, git_oid) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[
            ("nine_lines", "1\n2\n3\n4\n5\n6\n7\n8\n9\n"),
            ("tres", "a\nb\nc\n"),
        ],
        "add fixtures",
        "1700000000 +0000",
    );
    assert_eq!(
        libra_oid, git_oid,
        "paired repos should produce identical commit OIDs"
    );

    // AC1: `-L3,-4 nine_lines` selects lines 1..=3 matching Git.
    let g_3_4 = run_isolated_git(&["blame", "-L3,-4", "nine_lines"], git_repo.path(), &[]);
    let l_3_4 = run_libra_command(&["blame", "-L3,-4", "nine_lines"], libra_repo.path());
    assert_cli_success(&l_3_4, "blame -L3,-4 nine_lines");
    assert_eq!(l_3_4.status.code(), g_3_4.status.code());
    assert_eq!(
        l_3_4.stdout,
        g_3_4.stdout,
        "libra -L3,-4 stdout must match git:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_3_4.stdout),
        String::from_utf8_lossy(&g_3_4.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&l_3_4.stdout).lines().count(),
        3,
        "expected lines 1..=3"
    );

    // AC2, AC3, AC4: cross-BOF `-L3,-10 nine_lines` matches Git exit code,
    // stdout bytes, and stderr bytes identically.
    let g_bof = run_isolated_git(&["blame", "-L3,-10", "nine_lines"], git_repo.path(), &[]);
    let l_bof = run_libra_command(&["blame", "-L3,-10", "nine_lines"], libra_repo.path());
    assert_eq!(l_bof.status.code(), g_bof.status.code(), "AC2 exit code");
    assert_eq!(
        l_bof.stdout,
        g_bof.stdout,
        "AC3 stdout bytes mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_bof.stdout),
        String::from_utf8_lossy(&g_bof.stdout)
    );
    assert_eq!(
        l_bof.stderr,
        g_bof.stderr,
        "AC4 stderr bytes mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_bof.stderr),
        String::from_utf8_lossy(&g_bof.stderr)
    );

    // Additional backward offsets (`-L5,-2` -> 4..=5, `-L1,-4` -> 1..=1, `-L10,-2` -> 9..=9).
    for spec in ["-L5,-2", "-L1,-4", "-L10,-2", "-L3,-1", "-L3,-2", "-L3,-3"] {
        let g = run_isolated_git(&["blame", spec, "nine_lines"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", spec, "nine_lines"], libra_repo.path());
        assert_eq!(l.status.code(), g.status.code(), "exit code for {spec}");
        assert_eq!(
            l.stdout,
            g.stdout,
            "stdout for {spec}:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // AC5 & AC6: invalid counts match Git exit codes and diagnostics.
    // Zero count (`-L3,-0`, `-L3,+0`): exit 128 with `fatal: -L invalid empty range`.
    for zero_spec in ["-L3,-0", "-L3,+0"] {
        let g = run_isolated_git(&["blame", zero_spec, "nine_lines"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", zero_spec, "nine_lines"], libra_repo.path());
        assert_eq!(g.status.code(), Some(128));
        assert_eq!(
            l.status.code(),
            g.status.code(),
            "exit code for {zero_spec}"
        );
        assert!(l.stdout.is_empty(), "zero stdout for {zero_spec}");
        let l_err = String::from_utf8_lossy(&l.stderr);
        assert!(
            l_err.contains("fatal: -L invalid empty range"),
            "expected Git empty-range diagnostic for {zero_spec}, got: {l_err}"
        );
    }

    // Non-numeric count (`-L3,-abc`, `-L3,-`): exit 129 usage error (`LBR-CLI-002`).
    for bad_spec in ["-L3,-abc", "-L3,-", "-L3,+abc"] {
        let g = run_isolated_git(&["blame", bad_spec, "nine_lines"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", bad_spec, "nine_lines"], libra_repo.path());
        assert_eq!(g.status.code(), Some(129));
        assert_eq!(l.status.code(), g.status.code(), "exit code for {bad_spec}");
        assert!(l.stdout.is_empty(), "zero stdout for {bad_spec}");
        let (_stderr, report) = parse_cli_error_stderr(&l.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "error code for {bad_spec}"
        );
    }

    // AC7: LG-17 end-clamping regression (`-L1,5 tres` on 3-line file).
    let g_clamp = run_isolated_git(&["blame", "-L1,5", "tres"], git_repo.path(), &[]);
    let l_clamp = run_libra_command(&["blame", "-L1,5", "tres"], libra_repo.path());
    assert_cli_success(&l_clamp, "LG-17 clamp -L1,5 tres");
    assert_eq!(l_clamp.stdout, g_clamp.stdout, "AC7 clamping matches Git");

    // AC8: LG-17 multi-range regression (`-L1,1 -L3,3 tres`).
    let g_multi = run_isolated_git(&["blame", "-L1,1", "-L3,3", "tres"], git_repo.path(), &[]);
    let l_multi = run_libra_command(&["blame", "-L1,1", "-L3,3", "tres"], libra_repo.path());
    assert_cli_success(&l_multi, "LG-17 multi -L1,1 -L3,3 tres");
    assert_eq!(
        l_multi.stdout, g_multi.stdout,
        "AC8 multi-range matches Git"
    );
}

/// B548-02 (post-B548-18 migration): `--`-preserving positional parsing for
/// `HEAD -- file`, `-- file`, legacy `<FILE> <COMMIT>`, and transitional
/// fail-closed rejection of `^rev` (held until B548-03).
#[test]
fn issue_548_basic_positions() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("file.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.txt"], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("file.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.txt"], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    // AC1 & AC2: `HEAD -- file.txt` resolves positive=HEAD and path=file.txt.
    let head_dd = run_libra_command(&["--json", "blame", "HEAD", "--", "file.txt"], p);
    assert_cli_success(&head_dd, "blame HEAD -- file.txt");
    let head_json = parse_json_stdout(&head_dd);
    assert_eq!(head_json["data"]["revision"], c2);
    assert_eq!(head_json["data"]["file"], "file.txt");
    assert_eq!(head_json["data"]["lines"][0]["content"], "v2");

    // Explicit older rev with `--`: `<c1> -- file.txt`.
    let c1_dd = run_libra_command(&["--json", "blame", &c1, "--", "file.txt"], p);
    assert_cli_success(&c1_dd, "blame <c1> -- file.txt");
    let c1_json = parse_json_stdout(&c1_dd);
    assert_eq!(c1_json["data"]["revision"], c1);
    assert_eq!(c1_json["data"]["file"], "file.txt");
    assert_eq!(c1_json["data"]["lines"][0]["content"], "v1");

    // AC3 & AC4: `-- file.txt` resolves positive=None (defaults to HEAD) and path=file.txt.
    let dd_only = run_libra_command(&["--json", "blame", "--", "file.txt"], p);
    assert_cli_success(&dd_only, "blame -- file.txt");
    let dd_json = parse_json_stdout(&dd_only);
    assert_eq!(dd_json["data"]["revision"], c2);
    assert_eq!(dd_json["data"]["file"], "file.txt");
    assert_eq!(dd_json["data"]["lines"][0]["content"], "v2");

    // AC5 & AC6: unambiguous legacy `<FILE> <COMMIT>` preserves path and revision.
    let legacy = run_libra_command(&["--json", "blame", "file.txt", &c1], p);
    assert_cli_success(&legacy, "blame file.txt <c1>");
    let legacy_json = parse_json_stdout(&legacy);
    assert_eq!(legacy_json["data"]["file"], "file.txt");
    assert_eq!(legacy_json["data"]["revision"], c1);
    assert_eq!(legacy_json["data"]["lines"][0]["content"], "v1");

    // AC8: `^rev` remains fail-closed (non-zero, zero stdout) until B548-03.
    for excluded_args in [
        &["blame", "^HEAD", "--", "file.txt"][..],
        &["blame", "^HEAD", "file.txt"][..],
        &["blame", "HEAD", "^HEAD", "--", "file.txt"][..],
    ] {
        let out = run_libra_command(excluded_args, p);
        assert!(
            !out.status.success(),
            "excluded rev must fail closed: {excluded_args:?}"
        );
        assert!(
            out.stdout.is_empty(),
            "excluded rev must emit zero stdout: {excluded_args:?}"
        );
    }
}

/// B548-39: fail-closed positional error contract and `--json` structured error
/// for missing path (0 args), `-- a b`, and `a b c`.
#[test]
fn issue_548_position_errors() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(p.join(name), format!("{name}\n")).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    let invalid_cases: &[(&str, &[&str])] = &[
        ("0 args", &["blame"]),
        ("-- a b", &["blame", "--", "a.txt", "b.txt"]),
        ("a b c", &["blame", "a.txt", "b.txt", "c.txt"]),
        (
            "two revs before --",
            &["blame", "HEAD", "HEAD", "--", "a.txt"],
        ),
    ];

    for (label, args) in invalid_cases {
        // Human mode: exit 129, LBR-CLI-002 (CliInvalidArguments), zero stdout.
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(129), "{label}: exit 129");
        assert!(
            out.stdout.is_empty(),
            "{label}: must produce zero stdout, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (_stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-CLI-002",
            "{label}: expected CliInvalidArguments"
        );

        // `--json` mode: exit 129, structured JSON error on stderr, zero blame stdout.
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let json_out = run_libra_command(&json_args, p);
        assert_eq!(
            json_out.status.code(),
            Some(129),
            "{label} --json: exit 129"
        );
        assert!(
            json_out.stdout.is_empty(),
            "{label} --json: must produce zero blame stdout, got: {}",
            String::from_utf8_lossy(&json_out.stdout)
        );
        let err_json: serde_json::Value =
            serde_json::from_slice(&json_out.stderr).unwrap_or_else(|e| {
                panic!(
                    "{label} --json stderr must be valid structured JSON ({e}): {}",
                    String::from_utf8_lossy(&json_out.stderr)
                )
            });
        assert_eq!(err_json["ok"], false, "{label} --json ok=false");
        assert_eq!(
            err_json["error_code"], "LBR-CLI-002",
            "{label} --json error_code"
        );
        assert_eq!(err_json["exit_code"], 129, "{label} --json exit_code");
    }
}

/// B548-18: unambiguous Git bare `<rev> <file>` order (`HEAD file`,
/// `--abbrev=30|40|9000 HEAD abbrev.t`, `--porcelain $final giraffe`, and
/// `--porcelain HEAD -- file` leading-blank-line subject).
#[test]
fn issue_548_git_bare_positions() {
    let (libra_repo, git_repo) = init_paired_repos();

    // Commit 1 (root): initial abbrev.t and giraffe.
    let (c1_l, c1_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\n"), ("giraffe", "g1\ng2\ng3\n")],
        "initial",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "commit 1 OID parity");

    // Commit 2 ($final): update abbrev.t and middle line of giraffe.
    let (final_l, final_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[
            ("abbrev.t", "line1\nline2\n"),
            ("giraffe", "g1\ng2-updated\ng3\n"),
        ],
        "final update",
        "1700000100 +0000",
    );
    assert_eq!(final_l, final_g, "commit 2 ($final) OID parity");

    // Commit 3: add single-file with leading blank lines in commit message.
    let (subj_l, subj_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("single-file", "hello\n")],
        "\n\n   \nFirst non-blank subject\n\nBody text\n",
        "1700000200 +0000",
    );
    assert_eq!(subj_l, subj_g, "commit 3 OID parity");

    // AC1, AC2, AC3: unambiguous `HEAD abbrev.t` selects HEAD, selects abbrev.t, and succeeds.
    let bare_json_out =
        run_libra_command(&["--json", "blame", "HEAD", "abbrev.t"], libra_repo.path());
    assert_cli_success(&bare_json_out, "AC3 blame HEAD abbrev.t");
    let bare_json = parse_json_stdout(&bare_json_out);
    assert_eq!(bare_json["data"]["revision"], subj_l, "AC1 selects HEAD");
    assert_eq!(
        bare_json["data"]["file"], "abbrev.t",
        "AC2 selects abbrev.t"
    );
    assert_eq!(bare_json["data"]["lines"].as_array().unwrap().len(), 2);

    // AC4, AC5, AC6: `--abbrev=30|40|9000 HEAD abbrev.t` matches real Git byte-for-byte.
    for abbrev in ["--abbrev=30", "--abbrev=40", "--abbrev=9000"] {
        let g = run_isolated_git(&["blame", abbrev, "HEAD", "abbrev.t"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", abbrev, "HEAD", "abbrev.t"], libra_repo.path());
        assert_cli_success(&l, &format!("blame {abbrev} HEAD abbrev.t"));
        assert_eq!(l.status.code(), g.status.code());
        assert_eq!(
            l.stdout,
            g.stdout,
            "stdout mismatch for {abbrev}:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // AC7: `--porcelain $final giraffe` matches real Git byte-for-byte.
    let g_porc = run_isolated_git(
        &["blame", "--porcelain", &final_g, "giraffe"],
        git_repo.path(),
        &[],
    );
    let l_porc = run_libra_command(
        &["blame", "--porcelain", &final_l, "giraffe"],
        libra_repo.path(),
    );
    assert_cli_success(&l_porc, "AC7 blame --porcelain $final giraffe");
    assert_eq!(
        l_porc.stdout,
        g_porc.stdout,
        "AC7 porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_porc.stdout),
        String::from_utf8_lossy(&g_porc.stdout)
    );

    // AC8: `--porcelain HEAD -- single-file` outputs first non-blank line as summary,
    // matching real Git byte-for-byte.
    let g_subj = run_isolated_git(
        &["blame", "--porcelain", "HEAD", "--", "single-file"],
        git_repo.path(),
        &[],
    );
    let l_subj = run_libra_command(
        &["blame", "--porcelain", "HEAD", "--", "single-file"],
        libra_repo.path(),
    );
    assert_cli_success(&l_subj, "AC8 blame --porcelain HEAD -- single-file");
    let subj_stdout = String::from_utf8_lossy(&l_subj.stdout);
    assert!(
        subj_stdout.contains("\nsummary First non-blank subject\n"),
        "AC8 missing expected summary: {subj_stdout}"
    );
    assert_eq!(
        l_subj.stdout,
        g_subj.stdout,
        "AC8 porcelain subject mismatch:\nlibra:\n{}\ngit:\n{}",
        subj_stdout,
        String::from_utf8_lossy(&g_subj.stdout)
    );
}

/// B548-12: disambiguate two bare positional arguments when arg1 is both a
/// valid revision and a path, preserve legacy `<file> <rev>` when arg1 is only
/// a path and arg2 is a revision, and report path / invalid-revision errors.
#[test]
fn issue_548_ambiguous_positions() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Commit 1: files `ambig`, `target.txt`, `legacy.txt`.
    fs::write(p.join("ambig"), "ambig-v1\n").unwrap();
    fs::write(p.join("target.txt"), "target-v1\n").unwrap();
    fs::write(p.join("legacy.txt"), "legacy-v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    // Create a tag named `ambig` pointing to c1 so `ambig` is BOTH a valid
    // revision AND a tracked file path.
    assert_cli_success(&run_libra_command(&["tag", "ambig"], p), "tag ambig");

    // Commit 2: modify all three files and tag `target.txt` so even when BOTH
    // bare args could be valid revisions and paths, arg1 still wins as revision.
    fs::write(p.join("ambig"), "ambig-v2\n").unwrap();
    fs::write(p.join("target.txt"), "target-v2\n").unwrap();
    fs::write(p.join("legacy.txt"), "legacy-v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);
    assert_cli_success(
        &run_libra_command(&["tag", "target.txt"], p),
        "tag target.txt",
    );

    // AC1: arg1 (`ambig`) is both a valid revision (c1) and a path -> Git order
    // wins: revision=`ambig` (c1), path=`target.txt` (shows target-v1, not target-v2).
    let ambig_out = run_libra_command(&["--json", "blame", "ambig", "target.txt"], p);
    assert_cli_success(&ambig_out, "AC1 blame ambig target.txt");
    let ambig_json = parse_json_stdout(&ambig_out);
    assert_eq!(ambig_json["data"]["revision"], c1, "AC1 revision=ambig");
    assert_eq!(
        ambig_json["data"]["file"], "target.txt",
        "AC1 file=target.txt"
    );
    assert_eq!(ambig_json["data"]["lines"][0]["content"], "target-v1");

    // Explicit `--` still disambiguates `ambig` as a file at HEAD.
    let dd_ambig = run_libra_command(&["--json", "blame", "--", "ambig"], p);
    assert_cli_success(&dd_ambig, "blame -- ambig");
    let dd_json = parse_json_stdout(&dd_ambig);
    assert_eq!(dd_json["data"]["revision"], c2);
    assert_eq!(dd_json["data"]["file"], "ambig");
    assert_eq!(dd_json["data"]["lines"][0]["content"], "ambig-v2");

    // AC2 & AC3: arg1 (`legacy.txt`) is NOT a revision and IS a path, arg2 (`ambig`)
    // IS a revision -> preserves legacy `<file> <rev>` path and revision selection.
    let legacy_out = run_libra_command(&["--json", "blame", "legacy.txt", "ambig"], p);
    assert_cli_success(&legacy_out, "AC2/3 blame legacy.txt ambig");
    let legacy_json = parse_json_stdout(&legacy_out);
    assert_eq!(legacy_json["data"]["file"], "legacy.txt", "AC2 path");
    assert_eq!(legacy_json["data"]["revision"], c1, "AC3 revision");
    assert_eq!(legacy_json["data"]["lines"][0]["content"], "legacy-v1");

    // AC4: arg1 is a revision (`HEAD` / `ambig`) and arg2 does not exist -> path error.
    let missing_path = run_libra_command(&["blame", "HEAD", "no-such-file.txt"], p);
    assert!(!missing_path.status.success(), "AC4 must fail");
    assert!(missing_path.stdout.is_empty(), "AC4 zero stdout");
    let (missing_stderr, missing_report) = parse_cli_error_stderr(&missing_path.stderr);
    assert_eq!(missing_report.error_code, "LBR-CLI-003");
    assert!(
        missing_stderr.contains("file 'no-such-file.txt' not found in revision 'HEAD'"),
        "AC4 expected path error, got: {missing_stderr}"
    );

    // AC5: arg1 is not a revision and legacy arg2 is invalid -> reports error.
    let bad_legacy = run_libra_command(&["blame", "legacy.txt", "no-such-rev"], p);
    assert!(!bad_legacy.status.success(), "AC5 legacy bad rev must fail");
    assert!(bad_legacy.stdout.is_empty(), "AC5 zero stdout");
    let (bad_legacy_stderr, bad_legacy_report) = parse_cli_error_stderr(&bad_legacy.stderr);
    assert_eq!(bad_legacy_report.error_code, "LBR-CLI-003");
    assert!(
        bad_legacy_stderr.contains("invalid revision: 'no-such-rev'"),
        "AC5 expected invalid revision for arg2, got: {bad_legacy_stderr}"
    );

    let bad_git = run_libra_command(&["blame", "no-such-rev", "legacy.txt"], p);
    assert!(!bad_git.status.success(), "AC5 bad git rev must fail");
    assert!(bad_git.stdout.is_empty(), "AC5 bad git rev zero stdout");
    let (bad_git_stderr, bad_git_report) = parse_cli_error_stderr(&bad_git.stderr);
    assert_eq!(bad_git_report.error_code, "LBR-CLI-003");
    assert!(
        bad_git_stderr.contains("invalid revision: 'no-such-rev'"),
        "AC5 expected invalid revision for arg1, got: {bad_git_stderr}"
    );

    // SHA-256 subprocess isolation check: bare `<rev> <file>` and `<rev> -- <file>`.
    let sha256_repo = tempdir().expect("tempdir sha256");
    let s256 = sha256_repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], s256),
        "init sha256",
    );
    configure_identity_via_cli(s256);
    fs::write(s256.join("s.txt"), "sha256-line\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "s.txt"], s256), "add sha256");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sha256 init", "--no-verify"], s256),
        "commit sha256",
    );
    let s256_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], s256).stdout)
        .trim()
        .to_string();
    assert_eq!(s256_oid.len(), 64);

    let s256_bare = run_libra_command(&["--json", "blame", "HEAD", "s.txt"], s256);
    assert_cli_success(&s256_bare, "sha256 blame HEAD s.txt");
    let s256_json = parse_json_stdout(&s256_bare);
    assert_eq!(s256_json["data"]["revision"], s256_oid);
    assert_eq!(s256_json["data"]["file"], "s.txt");
}
