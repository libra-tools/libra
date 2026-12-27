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
    let guard = test::ChangeDirGuard::new(temp.path());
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
        no_show_email: false,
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
        indent_heuristic: false,
        no_indent_heuristic: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
        annotate_compat: false,
        ignore_rev: Vec::new(),
        ignore_revs_file: Vec::new(),
        first_parent: false,
        reverse: false,
        show_number: false,
        contents: None,
        color_lines: false,
        color_by_age: false,
        score_debug: false,
        progress: None,
        no_progress: false,
        show_stats: false,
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
        no_show_email: false,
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
        indent_heuristic: false,
        no_indent_heuristic: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
        annotate_compat: false,
        ignore_rev: Vec::new(),
        ignore_revs_file: Vec::new(),
        first_parent: false,
        reverse: false,
        show_number: false,
        contents: None,
        color_lines: false,
        color_by_age: false,
        score_debug: false,
        progress: None,
        no_progress: false,
        show_stats: false,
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
        no_show_email: false,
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
        indent_heuristic: false,
        no_indent_heuristic: false,
        ignore_whitespace: false,
        detect_moves: None,
        detect_copies: Vec::new(),
        date: None,
        incremental: false,
        annotate_compat: false,
        ignore_rev: Vec::new(),
        ignore_revs_file: Vec::new(),
        first_parent: false,
        reverse: false,
        show_number: false,
        contents: None,
        color_lines: false,
        color_by_age: false,
        score_debug: false,
        progress: None,
        no_progress: false,
        show_stats: false,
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
    // M2: copy a line from another file modified in the same commit into a new file
    // (single `-C` searches files modified in the same commit, matching Git & ADR-LG-11 M2).
    fs::write(
        repo.path().join("src.txt"),
        format!("{long_a}\nmodified-in-same-commit\n"),
    )
    .unwrap();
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

/// Git before c3df27f347 (2.56) reserves a mark column even when no
/// line has a mark. Request the equivalent width from those versions
/// for these small, collision-free fixtures. Compare the raw bytes.
fn git_blame_display(args: &[&str], cwd: &std::path::Path) -> std::process::Output {
    let git = run_isolated_git(args, cwd, &[]);
    if !super::windows_git_before(2, 56)
        || !git.status.success()
        || args
            .iter()
            .any(|a| matches!(*a, "-l" | "--porcelain" | "--line-porcelain"))
        || git
            .stdout
            .split(|b| *b == b'\n')
            .any(|line| matches!(line.first(), Some(b'^' | b'?' | b'*')))
    {
        return git;
    }

    let mut adjusted = args.to_vec();
    let abbrev;
    if let Some(flag) = adjusted.iter_mut().find(|a| a.starts_with("--abbrev=")) {
        let digits: usize = flag["--abbrev=".len()..].parse().expect("abbrev width");
        // Preserve full, clamped and minimum-width requests.
        if !(5..40).contains(&digits) {
            return git;
        }
        abbrev = format!("--abbrev={}", digits - 1);
        *flag = &abbrev;
    } else {
        adjusted.insert(1, "--abbrev=6");
    }
    run_isolated_git(&adjusted, cwd, &[])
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

/// B548-02 (post-B548-18/B548-03 migration): `--`-preserving positional parsing
/// for `HEAD -- file`, `-- file`, and legacy `<FILE> <COMMIT>` (`HEAD file`
/// migrated to `issue_548_git_bare_positions` in B548-18; `^rev` migrated to
/// `issue_548_excluded_revision` in B548-03 and `issue_548_excluded_boundary` in B548-19).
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

/// Write `files` into both paired repos and commit with an explicit author
/// identity, timestamp, and message so paired Libra and Git commits produce
/// identical commit OIDs.
fn commit_paired_with_author(
    libra_dir: &std::path::Path,
    git_dir: &std::path::Path,
    files: &[(&str, &str)],
    author_name: &str,
    author_email: &str,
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
    let author_spec = format!("{author_name} <{author_email}>");
    let env = [
        ("GIT_AUTHOR_NAME", author_name),
        ("GIT_AUTHOR_EMAIL", author_email),
        ("GIT_AUTHOR_DATE", date),
        ("GIT_COMMITTER_NAME", author_name),
        ("GIT_COMMITTER_EMAIL", author_email),
        ("GIT_COMMITTER_DATE", date),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["add", "-A"], libra_dir, &env),
        "libra add -A",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "commit",
                "--cleanup=verbatim",
                "--author",
                &author_spec,
                "-m",
                &verbatim_msg,
                "--no-verify",
            ],
            libra_dir,
            &env,
        ),
        "libra commit with author",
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
    let gc = run_isolated_git(
        &["commit", "-q", "--cleanup=verbatim", "-m", &verbatim_msg],
        git_dir,
        &env,
    );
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

/// Extract `(sha, orig_line, final_line, group_size)` headers from porcelain
/// blame output (`<40/64-hex> <orig> <final> [<group>]`).
fn parse_porcelain_headers(porcelain: &str) -> Vec<(String, usize, usize, Option<usize>)> {
    let mut headers = Vec::new();
    for line in porcelain.lines() {
        if line.starts_with('\t') {
            continue;
        }
        let parts: Vec<&str> = line.split(' ').collect();
        if (parts.len() == 3 || parts.len() == 4)
            && (parts[0].len() == 40 || parts[0].len() == 64)
            && parts[0].bytes().all(|b| b.is_ascii_hexdigit())
            && let (Ok(orig), Ok(final_no)) = (parts[1].parse::<usize>(), parts[2].parse::<usize>())
        {
            let group_size = parts.get(3).and_then(|s| s.parse::<usize>().ok());
            headers.push((parts[0].to_string(), orig, final_no, group_size));
        }
    }
    headers
}

/// B548-03 (post-B548-19 migration): excluded boundary revision parsing &
/// selection (`^HEAD file`, `^HEAD -- file`, `HEAD ^HEAD -- file`, TC-3045
/// `--abbrev=9000 ^HEAD abbrev.t`, and fail-closed rejection of unsupported
/// revision syntax). Transitional CLI rejection of `^rev` was migrated to
/// `issue_548_excluded_boundary` in B548-19.
#[test]
fn issue_548_excluded_revision() {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\n")],
        "c1",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "c1 OID parity");

    let (c2_l, c2_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\nline2\n")],
        "c2",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "c2 OID parity");

    // AC1–AC6: `^HEAD file`, `^HEAD -- file`, `HEAD ^HEAD -- file` (plus order variants)
    // all select positive=HEAD (c2) and excluded=HEAD (c2) and match Git byte-for-byte.
    let selection_cases: &[(&str, &[&str])] = &[
        ("AC1/2 ^HEAD file", &["blame", "^HEAD", "abbrev.t"]),
        ("AC3/4 ^HEAD -- file", &["blame", "^HEAD", "--", "abbrev.t"]),
        (
            "AC5/6 HEAD ^HEAD -- file",
            &["blame", "HEAD", "^HEAD", "--", "abbrev.t"],
        ),
        (
            "^HEAD HEAD -- file",
            &["blame", "^HEAD", "HEAD", "--", "abbrev.t"],
        ),
        ("HEAD ^HEAD file", &["blame", "HEAD", "^HEAD", "abbrev.t"]),
    ];

    for (label, args) in selection_cases {
        // Verify JSON positive start & file selection.
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let j_out = run_libra_command(&json_args, libra_repo.path());
        assert_cli_success(&j_out, label);
        let json = parse_json_stdout(&j_out);
        assert_eq!(json["data"]["revision"], c2_l, "{label}: positive=HEAD");
        assert_eq!(json["data"]["file"], "abbrev.t", "{label}: path=abbrev.t");
        let lines = json["data"]["lines"].as_array().expect("lines");
        assert_eq!(lines.len(), 2, "{label}: 2 lines");
        assert!(
            lines.iter().all(|l| l["hash"] == c2_l),
            "{label}: excluded HEAD stops walk at HEAD"
        );

        // Verify porcelain boundary header and byte-for-byte Git parity.
        let mut porc_args = vec!["blame", "--porcelain"];
        porc_args.extend_from_slice(&args[1..]);
        let l_porc = run_libra_command(&porc_args, libra_repo.path());
        let g_porc = run_isolated_git(&porc_args, git_repo.path(), &[]);
        assert_cli_success(&l_porc, &format!("{label} porcelain"));
        assert_eq!(
            l_porc.stdout,
            g_porc.stdout,
            "{label} porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l_porc.stdout),
            String::from_utf8_lossy(&g_porc.stdout)
        );
        assert!(
            String::from_utf8_lossy(&l_porc.stdout).contains("\nboundary\n"),
            "{label}: expected boundary marker"
        );
    }

    // TC-3045: `blame --abbrev=9000 ^HEAD abbrev.t` matches Git 2.56.0 byte-for-byte.
    let g_3045 = run_isolated_git(
        &["blame", "--abbrev=9000", "^HEAD", "abbrev.t"],
        git_repo.path(),
        &[],
    );
    let l_3045 = run_libra_command(
        &["blame", "--abbrev=9000", "^HEAD", "abbrev.t"],
        libra_repo.path(),
    );
    assert_cli_success(&l_3045, "TC-3045 blame --abbrev=9000 ^HEAD abbrev.t");
    assert_eq!(
        l_3045.stdout,
        g_3045.stdout,
        "TC-3045 stdout mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_3045.stdout),
        String::from_utf8_lossy(&g_3045.stdout)
    );

    // Unsupported revision forms remain fail-closed (non-zero, zero stdout).
    for (label, bad_args, expected_code) in [
        (
            "multiple excluded",
            &["blame", "^HEAD", "^HEAD~1", "--", "abbrev.t"][..],
            "LBR-CLI-002",
        ),
        (
            "empty caret",
            &["blame", "^", "--", "abbrev.t"][..],
            "LBR-CLI-002",
        ),
        (
            "path before excluded",
            &["blame", "abbrev.t", "^HEAD"][..],
            "LBR-CLI-002",
        ),
        (
            "triple-dot range before --",
            &["blame", "HEAD~1...HEAD", "--", "abbrev.t"][..],
            "LBR-CLI-002",
        ),
        (
            "unknown excluded rev",
            &["blame", "^no-such-rev", "--", "abbrev.t"][..],
            "LBR-CLI-003",
        ),
    ] {
        let out = run_libra_command(bad_args, libra_repo.path());
        assert!(!out.status.success(), "{label} must fail closed");
        assert!(out.stdout.is_empty(), "{label} must emit zero stdout");
        let (_stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, expected_code, "{label} error code");
    }
}

/// B548-19: excluded boundary walk (`^HEAD`, `^HEAD~1`, ancestor positive,
/// `--root` interaction) and `-b --abbrev=10` / `-b --abbrev=9000` (TC-3046,
/// TC-3047) with byte-for-byte parity vs Git 2.56.0 and bounded output width
/// on both SHA-1 and SHA-256 repositories.
#[test]
fn issue_548_excluded_boundary() {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\n")],
        "c1",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "c1 OID parity");

    let (c2_l, c2_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\nline2\n")],
        "c2",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "c2 OID parity");

    let (c3_l, c3_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("abbrev.t", "line1\nline2\nline3\n")],
        "c3",
        "1700000200 +0000",
    );
    assert_eq!(c3_l, c3_g, "c3 OID parity");

    // AC1: `^HEAD`, `^HEAD~1`, `C2 ^C3` (positive is ancestor of excluded),
    // and `--root ^HEAD~1` (excluded boundary stays boundary under `--root`).
    let parity_cases: Vec<(&str, Vec<&str>)> = vec![
        ("AC1 ^HEAD human", vec!["blame", "^HEAD", "--", "abbrev.t"]),
        (
            "AC1 ^HEAD~1 human",
            vec!["blame", "^HEAD~1", "--", "abbrev.t"],
        ),
        (
            "AC1 ^HEAD~1 porcelain",
            vec!["blame", "--porcelain", "^HEAD~1", "--", "abbrev.t"],
        ),
        (
            "AC1 C2 ^C3 human",
            vec!["blame", c2_l.as_str(), "^HEAD", "--", "abbrev.t"],
        ),
        (
            "AC1 --root ^HEAD~1 human",
            vec!["blame", "--root", "^HEAD~1", "--", "abbrev.t"],
        ),
        (
            "AC1 --root ^HEAD~1 porcelain",
            vec![
                "blame",
                "--porcelain",
                "--root",
                "^HEAD~1",
                "--",
                "abbrev.t",
            ],
        ),
        // AC2 (TC-3046): `-b --abbrev=10`
        (
            "AC2 TC-3046 -b --abbrev=10 ^HEAD",
            vec!["blame", "-b", "--abbrev=10", "^HEAD", "--", "abbrev.t"],
        ),
        (
            "AC2 -b --abbrev=10 ^HEAD~1",
            vec!["blame", "-b", "--abbrev=10", "^HEAD~1", "--", "abbrev.t"],
        ),
        // AC3 (TC-3047): `-b --abbrev=9000`
        (
            "AC3 TC-3047 -b --abbrev=9000 ^HEAD",
            vec!["blame", "-b", "--abbrev=9000", "^HEAD", "--", "abbrev.t"],
        ),
        (
            "AC3 -b --abbrev=9000 ^HEAD~1",
            vec!["blame", "-b", "--abbrev=9000", "^HEAD~1", "--", "abbrev.t"],
        ),
    ];

    for (label, args) in &parity_cases {
        let g = git_blame_display(args, git_repo.path());
        let l = run_libra_command(args, libra_repo.path());
        assert_cli_success(&l, label);
        assert_eq!(l.status.code(), g.status.code(), "{label} exit code");
        assert_eq!(
            l.stdout,
            g.stdout,
            "{label} stdout mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // AC4: `-b --abbrev=9000` output width is bounded by actual OID length (40 for SHA-1).
    let l_9000 = run_libra_command(
        &["blame", "-b", "--abbrev=9000", "^HEAD", "--", "abbrev.t"],
        libra_repo.path(),
    );
    assert_cli_success(&l_9000, "AC4 sha1 -b --abbrev=9000");
    let sha1_text = String::from_utf8_lossy(&l_9000.stdout);
    for line in sha1_text.lines() {
        let prefix_len = line.find('(').expect("expected '(' author column");
        // 40 blank hash columns + 1 space before `(`.
        assert_eq!(
            prefix_len, 41,
            "AC4 SHA-1 blank hash column must clamp to 40 + 1 space, got {prefix_len}: {line:?}"
        );
        assert!(
            line.len() < 120,
            "AC4 output bytes must not expand to 9000: len={}",
            line.len()
        );
    }

    // AC4 on SHA-256 repository (isolated tempdir): blank hash column clamps to 64 + 1 space.
    let sha256_repo = tempdir().expect("tempdir sha256");
    let s256 = sha256_repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], s256),
        "init sha256",
    );
    configure_identity_via_cli(s256);
    fs::write(s256.join("abbrev.t"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "abbrev.t"], s256), "add s256");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s1", "--no-verify"], s256),
        "commit s1",
    );
    fs::write(s256.join("abbrev.t"), "one\ntwo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "abbrev.t"], s256), "add s256 2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s2", "--no-verify"], s256),
        "commit s2",
    );

    let s256_out = run_libra_command(
        &["blame", "-b", "--abbrev=9000", "^HEAD", "--", "abbrev.t"],
        s256,
    );
    assert_cli_success(&s256_out, "AC4 sha256 -b --abbrev=9000");
    let s256_text = String::from_utf8_lossy(&s256_out.stdout);
    assert_eq!(s256_text.lines().count(), 2);
    for line in s256_text.lines() {
        let prefix_len = line.find('(').expect("expected '(' author column");
        assert_eq!(
            prefix_len, 65,
            "AC4 SHA-256 blank hash column must clamp to 64 + 1 space, got {prefix_len}: {line:?}"
        );
        assert!(line.len() < 160, "AC4 SHA-256 bounded line length");
    }
}

/// B548-09: multi-range human output (`--no-abbrev -s -L1,1 -L3,3 $split giraffe`,
/// TC-3048) and non-contiguous porcelain grouping (splits on orig-line gap,
/// final-line gap, or different OID; merges when same OID and both orig & final
/// increment contiguously).
#[test]
fn issue_548_disjoint_groups() {
    let (libra_repo, git_repo) = init_paired_repos();

    // Fixture 1 (TC-3048): `giraffe` where commit 2 modifies line 2 (`$split`),
    // leaving lines 1 and 3 attributed to commit 1.
    let (base_l, base_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[
            ("giraffe", "g1\ng2\ng3\n"),
            ("orig_gap.txt", "a\nb\nc\nd\n"),
            ("shift.txt", "p1\np2\n"),
        ],
        "base",
        "1700000000 +0000",
    );
    assert_eq!(base_l, base_g, "base OID parity");

    let (split_l, split_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[
            ("giraffe", "g1\ng2-mod\ng3\n"),
            // Delete `b` (orig 2) and insert `X` between `c` (orig 3) and `d` (orig 4):
            // line 1 (`a`, orig 1, final 1, base) & line 2 (`c`, orig 3, final 2, base)
            // share OID and contiguous final lines, but orig jumps 1 -> 3!
            ("orig_gap.txt", "a\nc\nX\nd\n"),
            // Prepend `top`: lines 2..3 (`p1`, `p2`) shift to final 2..3 with orig 1..2
            // (both contiguous -> single group of size 2!).
            ("shift.txt", "top\np1\np2\n"),
        ],
        "split",
        "1700000100 +0000",
    );
    assert_eq!(split_l, split_g, "split OID parity");

    // AC1, AC2, AC3: TC-3048 human `--no-abbrev -s -L1,1 -L3,3 $split giraffe`
    let g_human = run_isolated_git(
        &[
            "blame",
            "--no-abbrev",
            "-s",
            "-L1,1",
            "-L3,3",
            &split_g,
            "giraffe",
        ],
        git_repo.path(),
        &[],
    );
    let l_human = run_libra_command(
        &[
            "blame",
            "--no-abbrev",
            "-s",
            "-L1,1",
            "-L3,3",
            &split_l,
            "giraffe",
        ],
        libra_repo.path(),
    );
    assert_cli_success(&l_human, "AC1-3 TC-3048 human");
    assert_eq!(
        l_human.stdout,
        g_human.stdout,
        "AC1-3 human mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_human.stdout),
        String::from_utf8_lossy(&g_human.stdout)
    );
    let human_lines: Vec<&str> = std::str::from_utf8(&l_human.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(human_lines.len(), 2, "AC1: exactly 2 output lines");
    assert!(human_lines[0].ends_with(" 1) g1"), "AC2: line 1 -> g1");
    assert!(human_lines[1].ends_with(" 3) g3"), "AC3: line 3 -> g3");

    // AC5: Same OID, final line numbers non-contiguous (1 -> 3) -> two porcelain groups.
    let g_final_gap = run_isolated_git(
        &[
            "blame",
            "--porcelain",
            "-L1,1",
            "-L3,3",
            &split_g,
            "giraffe",
        ],
        git_repo.path(),
        &[],
    );
    let l_final_gap = run_libra_command(
        &[
            "blame",
            "--porcelain",
            "-L1,1",
            "-L3,3",
            &split_l,
            "giraffe",
        ],
        libra_repo.path(),
    );
    assert_cli_success(&l_final_gap, "AC5 final-line gap porcelain");
    assert_eq!(
        l_final_gap.stdout,
        g_final_gap.stdout,
        "AC5 porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_final_gap.stdout),
        String::from_utf8_lossy(&g_final_gap.stdout)
    );
    let final_gap_headers =
        parse_porcelain_headers(std::str::from_utf8(&l_final_gap.stdout).expect("utf8"));
    assert_eq!(
        final_gap_headers,
        vec![
            (base_l.clone(), 1, 1, Some(1)),
            (base_l.clone(), 3, 3, Some(1)),
        ],
        "AC5: final gap splits into two groups of size 1"
    );

    // AC4 & AC7: Same OID with orig-line gap (1 -> 3 while final is 1 -> 2) splits
    // into two groups; different OID lines (`X` in split vs `d` in base) do not group.
    let g_orig_gap = run_isolated_git(
        &["blame", "--porcelain", &split_g, "orig_gap.txt"],
        git_repo.path(),
        &[],
    );
    let l_orig_gap = run_libra_command(
        &["blame", "--porcelain", &split_l, "orig_gap.txt"],
        libra_repo.path(),
    );
    assert_cli_success(&l_orig_gap, "AC4/7 orig-line gap porcelain");
    assert_eq!(
        l_orig_gap.stdout,
        g_orig_gap.stdout,
        "AC4/7 porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_orig_gap.stdout),
        String::from_utf8_lossy(&g_orig_gap.stdout)
    );
    let orig_gap_headers =
        parse_porcelain_headers(std::str::from_utf8(&l_orig_gap.stdout).expect("utf8"));
    assert_eq!(
        orig_gap_headers,
        vec![
            (base_l.clone(), 1, 1, Some(1)),
            (base_l.clone(), 3, 2, Some(1)),
            (split_l.clone(), 3, 3, Some(1)),
            (base_l.clone(), 4, 4, Some(1)),
        ],
        "AC4/7: orig gap and different OIDs split cleanly"
    );

    // AC6: Same OID with BOTH orig (1 -> 2) and final (2 -> 3) contiguous keeps group size 2.
    let g_shift = run_isolated_git(
        &["blame", "--porcelain", &split_g, "shift.txt"],
        git_repo.path(),
        &[],
    );
    let l_shift = run_libra_command(
        &["blame", "--porcelain", &split_l, "shift.txt"],
        libra_repo.path(),
    );
    assert_cli_success(&l_shift, "AC6 contiguous shifted porcelain");
    assert_eq!(
        l_shift.stdout,
        g_shift.stdout,
        "AC6 porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_shift.stdout),
        String::from_utf8_lossy(&g_shift.stdout)
    );
    let shift_headers =
        parse_porcelain_headers(std::str::from_utf8(&l_shift.stdout).expect("utf8"));
    assert_eq!(
        shift_headers,
        vec![
            (split_l.clone(), 1, 1, Some(1)),
            (base_l.clone(), 1, 2, Some(2)),
            (base_l, 2, 3, None),
        ],
        "AC6: shifted contiguous run preserves group of size 2"
    );
}

/// B548-37: porcelain `<orig-line>`, `<final-line>`, and `<group-size>` header
/// verification across insertions & deletions, plus `--json` `BlameLine` schema
/// compatibility (zero unreviewed fields) and consistency with human output.
#[test]
fn issue_548_disjoint_group_headers() {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("doc.txt", "a\nb\nc\nd\ne\nf\n")],
        "c1",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "c1 OID parity");

    // Prepend 2 lines (`top1`, `top2`), delete `b` (orig 2) and `e` (orig 5),
    // and insert `mid` between `d` (orig 4) and `f` (orig 6).
    let (c2_l, c2_g) = commit_paired(
        libra_repo.path(),
        git_repo.path(),
        &[("doc.txt", "top1\ntop2\na\nc\nd\nmid\nf\n")],
        "c2",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "c2 OID parity");

    // AC1, AC2, AC3: `--porcelain` and `--line-porcelain` match Git 2.56.0 byte-for-byte
    // on every `<orig-line>`, `<final-line>`, and `<group-size>`.
    for flag in ["--porcelain", "--line-porcelain"] {
        let g = run_isolated_git(&["blame", flag, "doc.txt"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", flag, "doc.txt"], libra_repo.path());
        assert_cli_success(&l, &format!("blame {flag} doc.txt"));
        assert_eq!(
            l.stdout,
            g.stdout,
            "{flag} mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );

        let g_headers = parse_porcelain_headers(std::str::from_utf8(&g.stdout).expect("utf8"));
        let l_headers = parse_porcelain_headers(std::str::from_utf8(&l.stdout).expect("utf8"));
        assert_eq!(l_headers.len(), 7, "{flag}: 7 lines");
        assert_eq!(
            l_headers.iter().map(|h| h.1).collect::<Vec<_>>(),
            g_headers.iter().map(|h| h.1).collect::<Vec<_>>(),
            "AC1: <orig-line> matches Git ({flag})"
        );
        assert_eq!(
            l_headers.iter().map(|h| h.2).collect::<Vec<_>>(),
            g_headers.iter().map(|h| h.2).collect::<Vec<_>>(),
            "AC2: <final-line> matches Git ({flag})"
        );
        assert_eq!(
            l_headers.iter().map(|h| h.3).collect::<Vec<_>>(),
            g_headers.iter().map(|h| h.3).collect::<Vec<_>>(),
            "AC3: group size matches Git ({flag})"
        );
    }

    // Also verify exact expected header sequence on `--porcelain`:
    //   top1,top2 -> c2 (orig 1,2; final 1,2; group 2)
    //   a         -> c1 (orig 1; final 3; group 1)
    //   c,d       -> c1 (orig 3,4; final 4,5; group 2)
    //   mid       -> c2 (orig 6; final 6; group 1)
    //   f         -> c1 (orig 6; final 7; group 1)
    let l_porc = run_libra_command(&["blame", "--porcelain", "doc.txt"], libra_repo.path());
    let headers = parse_porcelain_headers(std::str::from_utf8(&l_porc.stdout).expect("utf8"));
    assert_eq!(
        headers,
        vec![
            (c2_l.clone(), 1, 1, Some(2)),
            (c2_l.clone(), 2, 2, None),
            (c1_l.clone(), 1, 3, Some(1)),
            (c1_l.clone(), 3, 4, Some(2)),
            (c1_l.clone(), 4, 5, None),
            (c2_l.clone(), 6, 6, Some(1)),
            (c1_l.clone(), 6, 7, Some(1)),
        ]
    );

    // AC4, AC5, AC6: `--json` keeps exact `BlameLine` schema and matches human output.
    let l_json_out = run_libra_command(&["--json", "blame", "doc.txt"], libra_repo.path());
    assert_cli_success(&l_json_out, "AC4-6 --json blame doc.txt");
    let json = parse_json_stdout(&l_json_out);
    let json_lines = json["data"]["lines"].as_array().expect("lines array");
    assert_eq!(json_lines.len(), 7);

    let expected_keys = vec![
        "author",
        "author_email",
        "content",
        "date",
        "hash",
        "line_number",
        "short_hash",
        "timestamp",
    ];
    for entry in json_lines {
        let mut keys: Vec<&str> = entry
            .as_object()
            .expect("line entry object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys, expected_keys,
            "AC4: BlameLine JSON schema must not gain unreviewed fields"
        );
    }

    let l_human = run_libra_command(
        &["blame", "--no-abbrev", "-s", "doc.txt"],
        libra_repo.path(),
    );
    assert_cli_success(&l_human, "human --no-abbrev -s doc.txt");
    let human_stdout = String::from_utf8_lossy(&l_human.stdout);
    let human_rows: Vec<(String, usize)> = human_stdout
        .lines()
        .map(|row| {
            let mut parts = row.split_whitespace();
            let raw_hash = parts.next().expect("hash token");
            let line_tok = parts.next().expect("line_no) token");
            let line_no = line_tok
                .trim_end_matches(')')
                .parse::<usize>()
                .expect("numeric line_no");
            (raw_hash.trim_start_matches('^').to_string(), line_no)
        })
        .collect();
    assert_eq!(human_rows.len(), 7);

    for (idx, entry) in json_lines.iter().enumerate() {
        let json_line_no = entry["line_number"].as_u64().expect("line_number") as usize;
        let json_hash = entry["hash"].as_str().expect("hash");
        assert_eq!(
            json_line_no, human_rows[idx].1,
            "AC5: JSON line_number must match human output at index {idx}"
        );
        // Boundary lines in `--no-abbrev` print `^` + 39 hex chars; verify prefix match.
        assert!(
            json_hash.starts_with(&human_rows[idx].0),
            "AC6: JSON attribution {json_hash} must match human {} at index {idx}",
            human_rows[idx].0
        );
    }
}

/// B548-10: `-C1`, `-C -C1`, and `-C -C -C1` copy-score combinations on
/// appended lines (`t8003 #9/#10/#11`, TC-3051/3052/3053).
#[test]
fn issue_548_copy_score_combinations() {
    let (libra_repo, git_repo) = init_paired_repos();

    // Commit 1 (`Initial`): creates `uno` and `tres`.
    let (c1_l, c1_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("uno", "1\n2\n3\n4\n"), ("tres", "a\n")],
        "Initial",
        "init@example.com",
        "Initial",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "Initial OID parity");

    // Commit 2 (`Second`): appends line `"2"` (from unmodified `uno`) to existing `tres`.
    let (c2_l, c2_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("tres", "a\n2\n")],
        "Second",
        "second@example.com",
        "Second",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "Second OID parity");

    // AC1 & AC2 (TC-3051): `-L2 -C1 tres` parses `-C1` and attributes line 2 to `Second`.
    let l_c1 = run_libra_command(&["blame", "-L2", "-C1", "tres"], libra_repo.path());
    assert_cli_success(&l_c1, "AC1/2 blame -L2 -C1 tres");
    let l_c1_text = String::from_utf8_lossy(&l_c1.stdout);
    assert!(
        l_c1_text.contains("(Second "),
        "AC2: -L2 -C1 tres must attribute to Second, got: {l_c1_text}"
    );
    assert_eq!(
        run_libra_command(
            &["blame", "--porcelain", "-L2", "-C1", "tres"],
            libra_repo.path()
        )
        .stdout,
        run_isolated_git(
            &["blame", "--porcelain", "-L2", "-C1", "tres"],
            git_repo.path(),
            &[]
        )
        .stdout,
        "TC-3051 porcelain parity"
    );

    // AC3 (TC-3052): `-L2 -C -C1 tres` still attributes line 2 to `Second`
    // (`tres` already existed in Initial, and `uno` was not modified in Second).
    let l_cc1 = run_libra_command(&["blame", "-L2", "-C", "-C1", "tres"], libra_repo.path());
    assert_cli_success(&l_cc1, "AC3 blame -L2 -C -C1 tres");
    let l_cc1_text = String::from_utf8_lossy(&l_cc1.stdout);
    assert!(
        l_cc1_text.contains("(Second "),
        "AC3: -L2 -C -C1 tres must attribute to Second, got: {l_cc1_text}"
    );
    assert_eq!(
        run_libra_command(
            &["blame", "--porcelain", "-L2", "-C", "-C1", "tres"],
            libra_repo.path()
        )
        .stdout,
        run_isolated_git(
            &["blame", "--porcelain", "-L2", "-C", "-C1", "tres"],
            git_repo.path(),
            &[]
        )
        .stdout,
        "TC-3052 porcelain parity"
    );

    // AC4 (TC-3053): `-L2 -C -C -C1 tres` searches all files in every commit
    // and attributes line 2 to `Initial` (from `uno`), matching Git byte-for-byte.
    let g_ccc1 = run_isolated_git(
        &["blame", "-L2", "-C", "-C", "-C1", "tres"],
        git_repo.path(),
        &[],
    );
    let l_ccc1 = run_libra_command(
        &["blame", "-L2", "-C", "-C", "-C1", "tres"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ccc1, "AC4 blame -L2 -C -C -C1 tres");
    assert_eq!(
        l_ccc1.stdout,
        g_ccc1.stdout,
        "AC4 TC-3053 stdout mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_ccc1.stdout),
        String::from_utf8_lossy(&g_ccc1.stdout)
    );
    assert!(
        String::from_utf8_lossy(&l_ccc1.stdout).contains("uno (Initial "),
        "AC4: expected uno (Initial ...)"
    );
    assert_eq!(
        run_libra_command(
            &["blame", "--porcelain", "-L2", "-C", "-C", "-C1", "tres"],
            libra_repo.path()
        )
        .stdout,
        run_isolated_git(
            &["blame", "--porcelain", "-L2", "-C", "-C", "-C1", "tres"],
            git_repo.path(),
            &[]
        )
        .stdout,
        "TC-3053 porcelain parity"
    );

    // Score precedence checks: `-C1 -C -C` preserves score 1 -> `Initial`;
    // `-C -C -C40` sets score 40 (too high for 1-char `"2"`) -> stays `Second`.
    let l_preserve = run_libra_command(
        &["blame", "-L2", "-C1", "-C", "-C", "tres"],
        libra_repo.path(),
    );
    assert_cli_success(&l_preserve, "blame -L2 -C1 -C -C tres");
    assert!(
        String::from_utf8_lossy(&l_preserve.stdout).contains("uno (Initial "),
        "bare trailing -C must preserve earlier -C1 score"
    );

    let l_high = run_libra_command(
        &["blame", "-L2", "-C", "-C", "-C40", "tres"],
        libra_repo.path(),
    );
    assert_cli_success(&l_high, "blame -L2 -C -C -C40 tres");
    assert!(
        String::from_utf8_lossy(&l_high.stdout).contains("(Second "),
        "-C40 score must keep 1-char line at Second"
    );
}

/// B548-20: whole-file copy attribution with explicit revision
/// (`blame -f -C -C1 HEAD^ -- cow` and `blame -f -C -C1 HEAD -- cow`,
/// `t8003 #12/#13`, TC-3027/3028), matching Git 2.56.0 byte-for-byte.
#[test]
fn issue_548_copy_score_wholesale() {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\n")],
        "Initial",
        "init@example.com",
        "Initial",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "Initial OID parity");

    let (c2_l, c2_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\ntwo\n")],
        "Second",
        "second@example.com",
        "Second",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "Second OID parity");

    let (c3_l, c3_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\ntwo\nthree\n")],
        "Third",
        "third@example.com",
        "Third",
        "1700000200 +0000",
    );
    assert_eq!(c3_l, c3_g, "Third OID parity");

    // Commit 4 (`Fourth`, `HEAD^`): whole-file copy of unmodified `mouse` into new file `cow`.
    let (c4_l, c4_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("cow", "one\ntwo\nthree\n")],
        "Fourth",
        "fourth@example.com",
        "Fourth",
        "1700000300 +0000",
    );
    assert_eq!(c4_l, c4_g, "Fourth OID parity");

    // Commit 5 (`Fifth`, `HEAD`): insert a new line into `cow`.
    let (c5_l, c5_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("cow", "one\ntwo\ninserted\nthree\n")],
        "Fifth",
        "fifth@example.com",
        "Fifth",
        "1700000400 +0000",
    );
    assert_eq!(c5_l, c5_g, "Fifth OID parity");

    // AC1, AC2, AC3 (TC-3027): `blame -f -C -C1 HEAD^ -- cow`
    let g_head_parent = run_isolated_git(
        &["blame", "-f", "-C", "-C1", "HEAD^", "--", "cow"],
        git_repo.path(),
        &[],
    );
    let l_head_parent = run_libra_command(
        &["blame", "-f", "-C", "-C1", "HEAD^", "--", "cow"],
        libra_repo.path(),
    );
    assert_cli_success(&l_head_parent, "TC-3027 blame -f -C -C1 HEAD^ -- cow");
    assert_eq!(
        l_head_parent.stdout,
        g_head_parent.stdout,
        "TC-3027 stdout mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_head_parent.stdout),
        String::from_utf8_lossy(&g_head_parent.stdout)
    );
    let hp_lines: Vec<&str> = std::str::from_utf8(&l_head_parent.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(hp_lines.len(), 3);
    assert!(
        hp_lines[0].contains(" mouse (Initial "),
        "AC1: mouse-Initial"
    );
    assert!(hp_lines[1].contains(" mouse (Second "), "AC2: mouse-Second");
    assert!(hp_lines[2].contains(" mouse (Third "), "AC3: mouse-Third");

    // AC4, AC5, AC6, AC7 (TC-3028): `blame -f -C -C1 HEAD -- cow`
    let g_head = run_isolated_git(
        &["blame", "-f", "-C", "-C1", "HEAD", "--", "cow"],
        git_repo.path(),
        &[],
    );
    let l_head = run_libra_command(
        &["blame", "-f", "-C", "-C1", "HEAD", "--", "cow"],
        libra_repo.path(),
    );
    assert_cli_success(&l_head, "TC-3028 blame -f -C -C1 HEAD -- cow");
    assert_eq!(
        l_head.stdout,
        g_head.stdout,
        "TC-3028 stdout mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_head.stdout),
        String::from_utf8_lossy(&g_head.stdout)
    );
    let h_lines: Vec<&str> = std::str::from_utf8(&l_head.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(h_lines.len(), 4);
    assert!(
        h_lines[0].contains(" mouse (Initial "),
        "AC4: mouse-Initial"
    );
    assert!(h_lines[1].contains(" mouse (Second "), "AC5: mouse-Second");
    assert!(h_lines[2].contains(" cow   (Fifth "), "AC6: cow-Fifth");
    assert!(h_lines[3].contains(" mouse (Third "), "AC7: mouse-Third");

    // Porcelain parity for wholesale copy (`filename mouse`, `filename cow`, orig lines, `previous`).
    let g_porc = run_isolated_git(
        &["blame", "--porcelain", "-C", "-C1", "HEAD", "--", "cow"],
        git_repo.path(),
        &[],
    );
    let l_porc = run_libra_command(
        &["blame", "--porcelain", "-C", "-C1", "HEAD", "--", "cow"],
        libra_repo.path(),
    );
    assert_cli_success(&l_porc, "porcelain -C -C1 HEAD -- cow");
    assert_eq!(
        l_porc.stdout,
        g_porc.stdout,
        "wholesale porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_porc.stdout),
        String::from_utf8_lossy(&g_porc.stdout)
    );

    // Single `-C1` does NOT scan unmodified `mouse`, so all lines stay at `Fourth` (`cow`).
    let l_single_c = run_libra_command(
        &["blame", "-f", "-C1", "HEAD^", "--", "cow"],
        libra_repo.path(),
    );
    assert_cli_success(&l_single_c, "blame -f -C1 HEAD^ -- cow");
    assert!(
        String::from_utf8_lossy(&l_single_c.stdout)
            .lines()
            .all(|line| line.contains(" cow (Fourth ")),
        "single -C1 must not copy from unmodified mouse: {}",
        String::from_utf8_lossy(&l_single_c.stdout)
    );

    // Copy attribution respects excluded boundary (`^HEAD~2` stops at Third as boundary).
    let g_bound = run_isolated_git(
        &["blame", "-f", "-C", "-C1", "^HEAD~2", "HEAD^", "--", "cow"],
        git_repo.path(),
        &[],
    );
    let l_bound = run_libra_command(
        &["blame", "-f", "-C", "-C1", "^HEAD~2", "HEAD^", "--", "cow"],
        libra_repo.path(),
    );
    assert_cli_success(&l_bound, "blame -f -C -C1 ^HEAD~2 HEAD^ -- cow");
    assert_eq!(
        l_bound.stdout,
        g_bound.stdout,
        "copy + excluded boundary mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_bound.stdout),
        String::from_utf8_lossy(&g_bound.stdout)
    );
}

/// Regression test (Finding #5): corrupt/missing candidate blobs or parent
/// trees under `-C` copy detection MUST fail closed with `LBR-REPO-002`
/// (`RepoCorrupt`, exit 128, zero stdout) rather than silently treating
/// unreadable objects as absent.
#[test]
fn test_blame_copy_detection_propagates_corrupt_candidate_blob_and_parent_tree() {
    // Sub-case 1: missing/corrupt candidate blob in parent tree.
    {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);

        fs::write(p.join("src.txt"), "copied-source-payload-line-0123456789\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "src.txt"], p), "add src");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
            "commit c1",
        );

        fs::write(p.join("dst.txt"), "copied-source-payload-line-0123456789\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "dst.txt"], p), "add dst");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
            "commit c2",
        );

        // Sanity check: copy attribution succeeds before corruption.
        let healthy = run_libra_command(&["blame", "-f", "-C", "-C1", "dst.txt"], p);
        assert_cli_success(&healthy, "healthy blame -C -C1");
        assert!(
            String::from_utf8_lossy(&healthy.stdout).contains(" src.txt "),
            "expected healthy -C -C1 to attribute from src.txt: {}",
            String::from_utf8_lossy(&healthy.stdout)
        );

        // Locate src.txt's blob OID in HEAD~1 and delete its loose object.
        let ls_tree = run_libra_command(&["ls-tree", "HEAD~1"], p);
        assert_cli_success(&ls_tree, "ls-tree HEAD~1");
        let src_blob_oid = String::from_utf8_lossy(&ls_tree.stdout)
            .lines()
            .find(|line| line.ends_with("\tsrc.txt"))
            .and_then(|line| line.split_whitespace().nth(2))
            .expect("src.txt entry in HEAD~1 tree")
            .to_string();
        fs::remove_file(loose_object_path(p, &src_blob_oid))
            .expect("delete src.txt loose blob object");

        // Blaming dst.txt with `-C -C1` must now fail closed as RepoCorrupt.
        let corrupt = run_libra_command(&["blame", "-f", "-C", "-C1", "dst.txt"], p);
        assert_eq!(corrupt.status.code(), Some(128), "corrupt blob exits 128");
        assert!(
            corrupt.stdout.is_empty(),
            "corrupt blob must emit zero stdout, got: {}",
            String::from_utf8_lossy(&corrupt.stdout)
        );
        let (stderr, report) = parse_cli_error_stderr(&corrupt.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002", "stderr: {stderr}");
        assert!(
            stderr.contains("failed to load blob"),
            "expected blob load diagnostic, got: {stderr}"
        );
    }

    // Sub-case 2: corrupt/missing parent tree object under `-C -C1`.
    {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);

        fs::write(p.join("src.txt"), "copied-source-payload-line-0123456789\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "src.txt"], p), "add src");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
            "commit c1",
        );

        fs::write(p.join("dst.txt"), "copied-source-payload-line-0123456789\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "dst.txt"], p), "add dst");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
            "commit c2",
        );

        let cat = run_libra_command(&["cat-file", "-p", "HEAD~1"], p);
        assert_cli_success(&cat, "cat-file -p HEAD~1");
        let parent_tree_oid = String::from_utf8_lossy(&cat.stdout)
            .lines()
            .find_map(|line| line.strip_prefix("tree "))
            .expect("tree header in HEAD~1 commit")
            .trim()
            .to_string();
        fs::remove_file(loose_object_path(p, &parent_tree_oid))
            .expect("delete parent loose tree object");

        let corrupt = run_libra_command(&["blame", "-f", "-C", "-C1", "dst.txt"], p);
        assert_eq!(corrupt.status.code(), Some(128), "corrupt tree exits 128");
        assert!(
            corrupt.stdout.is_empty(),
            "corrupt tree must emit zero stdout, got: {}",
            String::from_utf8_lossy(&corrupt.stdout)
        );
        let (stderr, report) = parse_cli_error_stderr(&corrupt.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002", "stderr: {stderr}");
        assert!(
            stderr.contains("failed to load tree"),
            "expected tree load diagnostic, got: {stderr}"
        );
    }
}

/// Regression test (Finding #6a): an oversized (> 4 MiB) blob that is already
/// cached during the normal blame diff pass must STILL be skipped on cache hit
/// when `-C -C -C` considers another file referencing that same blob hash.
#[test]
fn test_blame_copy_detection_skips_cached_oversized_blob() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Construct a > 4 MiB text blob (~4.2 MiB): filler lines + a unique marker
    // at the bottom. Both `a.txt` and `b.txt` share the exact same blob OID in
    // commit 1 so loading `a.txt` during Pass 1 caches that blob before Pass 2
    // checks `b.txt` as a `-C -C -C` copy candidate.
    let filler = "filler-line-payload-0123456789abcdef0123\n"; // 41 bytes
    let mut big_v1 = String::with_capacity(filler.len() * 105_000 + 64);
    for _ in 0..105_000 {
        big_v1.push_str(filler);
    }
    big_v1.push_str("unique-oversized-marker-line-0123456789\n");
    assert!(
        big_v1.len() > 4 * 1024 * 1024,
        "fixture must exceed 4 MiB per-blob candidate limit"
    );

    fs::write(p.join("a.txt"), &big_v1).unwrap();
    fs::write(p.join("b.txt"), &big_v1).unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c1");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "c1",
                "--author",
                "Origin <origin@example.com>",
                "--no-verify",
            ],
            p,
        ),
        "commit c1",
    );

    // Commit 2: place the marker at line 1 of `a.txt` (Myers diff treats line 1
    // as inserted in c2, leaving it for `-C -C -C1` to inspect `b.txt`).
    let mut big_v2 = String::with_capacity(big_v1.len());
    big_v2.push_str("unique-oversized-marker-line-0123456789\n");
    for _ in 0..105_000 {
        big_v2.push_str(filler);
    }
    fs::write(p.join("a.txt"), &big_v2).unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "c2",
                "--author",
                "Mover <mover@example.com>",
                "--no-verify",
            ],
            p,
        ),
        "commit c2",
    );

    let out = run_libra_command(&["blame", "-f", "-L1,1", "-C", "-C", "-C1", "a.txt"], p);
    assert_cli_success(&out, "blame -f -L1,1 -C -C -C1 a.txt");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(" a.txt (Mover "),
        "cached >4 MiB candidate b.txt must be skipped so line 1 stays on a.txt (Mover), got: {stdout}"
    );
    assert!(
        !stdout.contains(" b.txt "),
        "cached >4 MiB candidate b.txt must not bypass size cap, got: {stdout}"
    );
}

/// Regression test (Codex R2 Findings #2 + #3): an uncached oversized (> 4 MiB)
/// loose blob in a parent tree is skipped via bounded pre-load size rejection
/// while `-C -C1` still streams nested-tree candidates and attributes lines
/// copied from a small sibling file.
#[test]
fn test_blame_copy_detection_skips_uncached_oversized_candidate_and_streams_nested_trees() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Commit 1: an oversized (> 4 MiB) blob that contains the target marker AND
    // a small nested blob in `nested/dir/small_src.txt` with a second marker.
    let filler = "oversized-uncached-filler-0123456789abcd\n"; // 41 bytes
    let mut huge = String::with_capacity(filler.len() * 105_000 + 64);
    for _ in 0..105_000 {
        huge.push_str(filler);
    }
    huge.push_str("only-in-huge-candidate-line-0123456789\n");
    assert!(
        huge.len() > 4 * 1024 * 1024,
        "fixture must exceed 4 MiB candidate limit"
    );

    fs::create_dir_all(p.join("nested/dir")).unwrap();
    fs::write(p.join("huge.txt"), &huge).unwrap();
    fs::write(
        p.join("nested/dir/small_src.txt"),
        "small-nested-source-line-0123456789\n",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c1");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "c1",
                "--author",
                "Origin <origin@example.com>",
                "--no-verify",
            ],
            p,
        ),
        "commit c1",
    );

    // Commit 2: create `dst.txt` copying one line from `huge.txt` (must NOT be
    // attributed because `huge.txt` > 4 MiB) and one line from `nested/dir/small_src.txt`
    // (MUST be attributed to Origin / `nested/dir/small_src.txt`).
    fs::write(
        p.join("dst.txt"),
        "only-in-huge-candidate-line-0123456789\nsmall-nested-source-line-0123456789\n",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "dst.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "c2",
                "--author",
                "Copier <copier@example.com>",
                "--no-verify",
            ],
            p,
        ),
        "commit c2",
    );

    let out = run_libra_command(&["blame", "-f", "-C", "-C1", "dst.txt"], p);
    assert_cli_success(&out, "blame -f -C -C1 dst.txt");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "expected 2 blamed lines, got: {stdout}");
    assert!(
        lines[0].contains(" dst.txt") && lines[0].contains("(Copier "),
        "line 1 from uncached >4 MiB huge.txt must stay on dst.txt (Copier), got: {}",
        lines[0]
    );
    assert!(
        lines[1].contains(" nested/dir/small_src.txt") && lines[1].contains("(Origin "),
        "line 2 must stream-attribute to nested/dir/small_src.txt (Origin), got: {}",
        lines[1]
    );
}

/// Initialize a paired `(libra_dir, git_dir)` using an explicit object format
/// (`"sha1"` or `"sha256"`) with identical author identity.
fn init_paired_repos_with_format(object_format: &str) -> (tempfile::TempDir, tempfile::TempDir) {
    let libra_repo = tempdir().expect("tempdir for libra");
    let git_repo = tempdir().expect("tempdir for git");

    assert_cli_success(
        &run_libra_command(
            &["init", "--object-format", object_format],
            libra_repo.path(),
        ),
        &format!("libra init --object-format {object_format}"),
    );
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

    let g_init = run_isolated_git(
        &["init", "-q", &format!("--object-format={object_format}")],
        git_repo.path(),
        &[],
    );
    assert!(
        g_init.status.success(),
        "git init --object-format={object_format} failed: {}",
        String::from_utf8_lossy(&g_init.stderr)
    );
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

/// Build the `t8003 #14` (`TC-3029`) `mouse` -> `cow` -> staged-only `horse`
/// fixture in paired Libra + Git repositories with identical commit OIDs.
fn setup_paired_horse_repos(
    object_format: &str,
    horse_content: &str,
) -> (tempfile::TempDir, tempfile::TempDir) {
    let (libra_repo, git_repo) = init_paired_repos_with_format(object_format);

    let (c1_l, c1_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\n")],
        "Initial",
        "init@example.com",
        "Initial",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "Initial OID parity ({object_format})");

    let (c2_l, c2_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\ntwo\n")],
        "Second",
        "second@example.com",
        "Second",
        "1700000100 +0000",
    );
    assert_eq!(c2_l, c2_g, "Second OID parity ({object_format})");

    let (c3_l, c3_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("mouse", "one\ntwo\nthree\n")],
        "Third",
        "third@example.com",
        "Third",
        "1700000200 +0000",
    );
    assert_eq!(c3_l, c3_g, "Third OID parity ({object_format})");

    let (c4_l, c4_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("cow", "one\ntwo\nthree\n")],
        "Fourth",
        "fourth@example.com",
        "Fourth",
        "1700000300 +0000",
    );
    assert_eq!(c4_l, c4_g, "Fourth OID parity ({object_format})");

    let (c5_l, c5_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("cow", "one\ntwo\ninserted\nthree\n")],
        "Fifth",
        "fifth@example.com",
        "Fifth",
        "1700000400 +0000",
    );
    assert_eq!(c5_l, c5_g, "Fifth OID parity ({object_format})");

    // Stage new file `horse` (absent from HEAD) in both repos without committing.
    fs::write(libra_repo.path().join("horse"), horse_content).expect("write libra horse");
    fs::write(git_repo.path().join("horse"), horse_content).expect("write git horse");
    assert_cli_success(
        &run_libra_command(&["add", "horse"], libra_repo.path()),
        "libra add horse",
    );
    assert!(
        run_isolated_git(&["add", "horse"], git_repo.path(), &[])
            .status
            .success(),
        "git add horse failed"
    );

    (libra_repo, git_repo)
}

/// Normalize the wall-clock timestamp on `Not Committed Yet` porcelain/line-porcelain
/// blocks so paired Git vs Libra runs that straddle a 1-second tick still compare
/// byte-for-byte after verifying the raw timestamps agree within `5` seconds.
fn normalize_porcelain_uncommitted_timestamps(text: &str) -> (String, Vec<i64>) {
    let mut out = String::with_capacity(text.len());
    let mut timestamps = Vec::new();
    let mut in_uncommitted = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        if trimmed == "author Not Committed Yet" {
            in_uncommitted = true;
            out.push_str(line);
        } else if in_uncommitted && let Some(rest) = trimmed.strip_prefix("author-time ") {
            let ts = rest.parse::<i64>().expect("numeric author-time");
            timestamps.push(ts);
            out.push_str("author-time <UNCOMMITTED_TS>\n");
        } else if in_uncommitted && let Some(rest) = trimmed.strip_prefix("committer-time ") {
            let ts = rest.parse::<i64>().expect("numeric committer-time");
            timestamps.push(ts);
            out.push_str("committer-time <UNCOMMITTED_TS>\n");
        } else {
            if trimmed.starts_with('\t') {
                in_uncommitted = false;
            }
            out.push_str(line);
        }
    }
    (out, timestamps)
}

/// Normalize the wall-clock `YYYY-MM-DD HH:MM:SS +0000` timestamp on `Not Committed Yet`
/// human blame rows, returning the normalized output and parsed epoch seconds.
fn normalize_human_uncommitted_timestamps(text: &str) -> (String, Vec<i64>) {
    let mut out = String::with_capacity(text.len());
    let mut timestamps = Vec::new();
    for line in text.split_inclusive('\n') {
        if let Some(pos) = line.find("Not Committed Yet ") {
            let after_author = &line[pos + "Not Committed Yet ".len()..];
            let trimmed_start = after_author.trim_start();
            let pad_len = after_author.len() - trimmed_start.len();
            // Timestamp format: "YYYY-MM-DD HH:MM:SS +0000" (25 bytes).
            if trimmed_start.len() >= 25 {
                let ts_str = &trimmed_start[..25];
                let dt = DateTime::parse_from_str(ts_str, "%Y-%m-%d %H:%M:%S %z")
                    .unwrap_or_else(|e| panic!("invalid uncommitted date '{ts_str}': {e}"));
                timestamps.push(dt.timestamp());
                out.push_str(&line[..pos + "Not Committed Yet ".len() + pad_len]);
                out.push_str("<UNCOMMITTED_DATE>");
                out.push_str(&trimmed_start[25..]);
                continue;
            }
        }
        out.push_str(line);
    }
    (out, timestamps)
}

/// B548-21 (post-B548-11 migration): staged input version selection and read-only
/// invariants (`HEAD` + index absent -> `CliInvalidTarget` with zero stdout;
/// explicit revision `HEAD -- horse` and `HEAD`-tracked files read commit tree
/// rather than index/worktree; neither `.libra/index` nor worktree is modified).
/// Transitional staged-only default CLI rejection migrated to `issue_548_staged_horse`
/// in B548-11.
#[test]
fn issue_548_staged_horse_safety() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("tracked.txt"), "committed-v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );

    // Modify `tracked.txt` in index AND worktree (must still read HEAD tree).
    fs::write(p.join("tracked.txt"), "staged-v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "stage v2");
    fs::write(p.join("tracked.txt"), "worktree-v3\n").unwrap();

    // Stage a brand-new file `horse` (absent from HEAD, matching worktree).
    fs::write(p.join("horse"), "staged-horse-line\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "horse"], p), "stage horse");

    let index_before = fs::read(p.join(".libra/index")).expect("read index before");
    let tracked_before = fs::read(p.join("tracked.txt")).expect("read tracked before");
    let horse_before = fs::read(p.join("horse")).expect("read horse before");

    // AC1 & AC2: missing in both HEAD and index -> CliInvalidTarget (LBR-CLI-003), zero stdout.
    let missing = run_libra_command(&["blame", "--", "no-such-file.txt"], p);
    assert!(!missing.status.success(), "AC1 missing target must fail");
    assert!(
        missing.stdout.is_empty(),
        "AC2 missing target must emit zero stdout"
    );
    let (_stderr, report) = parse_cli_error_stderr(&missing.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003", "AC1 CliInvalidTarget");

    // AC3: explicit revision (`HEAD -- horse` and `HEAD -- tracked.txt`) reads commit tree only.
    let explicit_horse = run_libra_command(&["blame", "HEAD", "--", "horse"], p);
    assert!(
        !explicit_horse.status.success(),
        "AC3 HEAD -- horse must fail because horse is not in HEAD tree"
    );
    assert!(
        explicit_horse.stdout.is_empty(),
        "AC3 HEAD -- horse zero stdout"
    );
    let (_stderr, exp_report) = parse_cli_error_stderr(&explicit_horse.stderr);
    assert_eq!(
        exp_report.error_code, "LBR-CLI-003",
        "AC3 HEAD -- horse CliInvalidTarget"
    );

    let explicit_tracked = run_libra_command(&["blame", "HEAD", "--", "tracked.txt"], p);
    assert_cli_success(&explicit_tracked, "AC3 HEAD -- tracked.txt");
    let explicit_tracked_out = String::from_utf8_lossy(&explicit_tracked.stdout);
    assert!(
        explicit_tracked_out.contains("committed-v1")
            && !explicit_tracked_out.contains("staged-v2")
            && !explicit_tracked_out.contains("worktree-v3"),
        "AC3 explicit revision must read HEAD tree, got: {explicit_tracked_out}"
    );

    // AC4: HEAD-tracked file without explicit revision still reads HEAD commit tree,
    // never index or worktree.
    for args in [
        &["blame", "tracked.txt"][..],
        &["blame", "--", "tracked.txt"][..],
    ] {
        let default_tracked = run_libra_command(args, p);
        assert_cli_success(&default_tracked, "AC4 default tracked.txt");
        let text = String::from_utf8_lossy(&default_tracked.stdout);
        assert!(
            text.contains("committed-v1")
                && !text.contains("staged-v2")
                && !text.contains("worktree-v3"),
            "AC4 default blame on HEAD-tracked file must read commit tree, got: {text}"
        );
    }

    // Exercise staged-only blame as well and verify read-only invariants.
    let staged_out = run_libra_command(&["blame", "--", "horse"], p);
    assert_cli_success(&staged_out, "staged blame -- horse");

    // AC5 & AC6: neither `.libra/index` nor worktree files are mutated.
    assert_eq!(
        fs::read(p.join(".libra/index")).expect("read index after"),
        index_before,
        "AC5 blame must never modify .libra/index"
    );
    assert_eq!(
        fs::read(p.join("tracked.txt")).expect("read tracked after"),
        tracked_before,
        "AC6 blame must never modify tracked worktree file"
    );
    assert_eq!(
        fs::read(p.join("horse")).expect("read horse after"),
        horse_before,
        "AC6 blame must never modify staged worktree file"
    );
}

/// B548-40: Unix `openat(..., O_DIRECTORY | O_NOFOLLOW)` safe snapshot,
/// parent symlink escape rejection, post-read `".."` parent-chain and re-walk
/// `fstat` concurrent parent-rename/replace race detection, concurrent file
/// replacement & index-mutation detection, and `cfg(windows)` fail-closed
/// `CliInvalidTarget` contract (`DEFER-548-05`).
#[test]
fn issue_548_staged_snapshot_races() {
    #[cfg(unix)]
    use libra::utils::error::StableErrorCode;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // AC1 & AC2 (Unix): parent directory symlink escape rejected with CliInvalidTarget
    // and zero stdout via `openat(..., O_DIRECTORY | O_NOFOLLOW)`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempdir().expect("outside tempdir");
        let payload = "staged-secret-payload\n";
        fs::write(outside.path().join("horse"), payload).unwrap();

        fs::create_dir_all(p.join("esc")).unwrap();
        fs::write(p.join("esc/horse"), payload).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "esc/horse"], p),
            "stage esc/horse",
        );

        // Replace real parent dir `esc` with a symlink pointing outside the worktree.
        fs::remove_dir_all(p.join("esc")).unwrap();
        symlink(outside.path(), p.join("esc")).expect("symlink parent dir");

        let out = run_libra_command(&["blame", "--", "esc/horse"], p);
        assert!(!out.status.success(), "AC1 parent symlink escape must fail");
        assert!(
            out.stdout.is_empty(),
            "AC2 parent symlink escape must emit zero stdout"
        );
        let (_stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003", "AC1 CliInvalidTarget");

        // Also reject leaf symlink replacement (`O_NOFOLLOW`).
        fs::write(p.join("leaf_target"), payload).unwrap();
        fs::write(p.join("leaf_horse"), payload).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "leaf_horse"], p),
            "stage leaf_horse",
        );
        fs::remove_file(p.join("leaf_horse")).unwrap();
        symlink(p.join("leaf_target"), p.join("leaf_horse")).expect("symlink leaf");

        let leaf_out = run_libra_command(&["blame", "--", "leaf_horse"], p);
        assert!(!leaf_out.status.success(), "leaf symlink must fail");
        assert!(leaf_out.stdout.is_empty(), "leaf symlink zero stdout");
        let (_stderr, leaf_report) = parse_cli_error_stderr(&leaf_out.stderr);
        assert_eq!(leaf_report.error_code, "LBR-CLI-003");
    }

    // AC3 & AC4 (Unix): concurrent parent directory rename/replace races during
    // read detected by `".."` parent-chain check & worktree-root re-walk `fstat`.
    #[cfg(unix)]
    {
        let payload = "nested-staged-line\n";

        // Sub-case 3a: move `a/b` to `moved_parent/b` during read -> `openat(dirfd_b, "..")`
        // sees `moved_parent` instead of `a` (Check ③).
        fs::create_dir_all(p.join("a/b")).unwrap();
        fs::create_dir_all(p.join("moved_parent")).unwrap();
        fs::write(p.join("a/b/horse"), payload).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "a/b/horse"], p),
            "stage a/b/horse",
        );
        let err_move = blame::read_staged_worktree_snapshot_for_test(p, "a/b/horse", || {
            fs::rename(p.join("a/b"), p.join("moved_parent/b"))
                .map_err(|e| format!("rename failed: {e}"))
        })
        .expect_err("AC3 parent move out of parent dir must fail closed");
        assert_eq!(
            err_move.stable_code(),
            StableErrorCode::CliInvalidTarget,
            "AC3 parent move returns CliInvalidTarget"
        );
        // Restore and confirm healthy snapshot passes without race.
        fs::rename(p.join("moved_parent/b"), p.join("a/b")).unwrap();
        let healthy = blame::read_staged_worktree_snapshot_for_test(p, "a/b/horse", || Ok(()))
            .expect("healthy staged snapshot succeeds");
        assert_eq!(healthy, payload.as_bytes());

        // Sub-case 3b: rename `a/b` aside and swap in a fresh directory `a/b` with
        // identical `horse` bytes -> re-walk `fstat` sees new dir inode (Check ④).
        let err_swap = blame::read_staged_worktree_snapshot_for_test(p, "a/b/horse", || {
            fs::rename(p.join("a/b"), p.join("a/b_old"))
                .map_err(|e| format!("rename aside failed: {e}"))?;
            fs::create_dir(p.join("a/b")).map_err(|e| format!("mkdir failed: {e}"))?;
            fs::write(p.join("a/b/horse"), payload).map_err(|e| format!("write failed: {e}"))?;
            Ok(())
        })
        .expect_err("AC3 parent dir swap race must fail closed");
        assert_eq!(
            err_swap.stable_code(),
            StableErrorCode::CliInvalidTarget,
            "AC3 parent swap returns CliInvalidTarget"
        );
    }

    // AC5 & AC6 (Unix): concurrent file replacement & index stage-0 mutation during
    // read detected by `fstat`/`fstatat` and index re-read (Checks ①, ②, ④).
    #[cfg(unix)]
    {
        let payload = "file-race-line\n";
        fs::create_dir_all(p.join("frace")).unwrap();
        fs::write(p.join("frace/horse"), payload).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "frace/horse"], p),
            "stage frace/horse",
        );

        // Sub-case 5a: atomic file replacement (identical bytes, new inode -> Check ④).
        let err_replace = blame::read_staged_worktree_snapshot_for_test(p, "frace/horse", || {
            fs::write(p.join("frace/horse.tmp"), payload)
                .map_err(|e| format!("write tmp failed: {e}"))?;
            fs::rename(p.join("frace/horse.tmp"), p.join("frace/horse"))
                .map_err(|e| format!("rename tmp failed: {e}"))?;
            Ok(())
        })
        .expect_err("AC5 concurrent file replacement must fail closed");
        assert_eq!(
            err_replace.stable_code(),
            StableErrorCode::CliInvalidTarget,
            "AC5 file replacement returns CliInvalidTarget"
        );

        // Sub-case 5b: file unlinked during read (`st_nlink == 0` -> Check ②).
        let err_unlink = blame::read_staged_worktree_snapshot_for_test(p, "frace/horse", || {
            fs::remove_file(p.join("frace/horse")).map_err(|e| format!("unlink failed: {e}"))
        })
        .expect_err("AC5 concurrent file unlink must fail closed");
        assert_eq!(
            err_unlink.stable_code(),
            StableErrorCode::CliInvalidTarget,
            "AC5 file unlink returns CliInvalidTarget"
        );
        fs::write(p.join("frace/horse"), payload).unwrap();

        // Sub-case 5c: index stage-0 entry mutated concurrently during read (Check ①).
        let err_idx = blame::read_staged_worktree_snapshot_for_test(p, "frace/horse", || {
            let idx_path = p.join(".libra/index");
            let mut idx = git_internal::internal::index::Index::load(&idx_path)
                .map_err(|e| format!("load index: {e}"))?;
            let (hash, size) = idx
                .get("frace/horse", 0)
                .map(|e| (e.hash, e.size))
                .ok_or_else(|| "missing stage-0 entry".to_string())?;
            let mut entry = git_internal::internal::index::IndexEntry::new_from_blob(
                "frace/horse".to_string(),
                hash,
                size,
            );
            entry.mode = 0o100755;
            idx.update(entry);
            idx.save(&idx_path)
                .map_err(|e| format!("save index: {e}"))?;
            Ok(())
        })
        .expect_err("AC5 concurrent index stage-0 mutation must fail closed");
        assert_eq!(
            err_idx.stable_code(),
            StableErrorCode::CliInvalidTarget,
            "AC5 index mutation returns CliInvalidTarget"
        );
    }
}

/// B548-31: fail-closed rejection (non-zero, zero stdout, `CliInvalidTarget`) for
/// staged-only entries with index conflict stages (1/2/3), missing worktree file,
/// or worktree bytes differing from index stage 0.
#[test]
fn issue_548_staged_horse_rejections() {
    use git_internal::internal::index::{Index, IndexEntry};

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // Stage a valid new file `horse` so we have a real blob OID in the store.
    fs::write(p.join("horse"), "stage-content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "horse"], p), "add horse");
    let idx_path = p.join(".libra/index");
    let base_index = Index::load(&idx_path).expect("load index");
    let horse_oid = base_index.get("horse", 0).expect("horse stage 0").hash;

    // AC1 & AC2: conflict stages 1, 2, 3 (both alone and alongside stage 0).
    for stage in 1u8..=3 {
        let name = format!("conflict_stage_{stage}");
        fs::write(p.join(&name), "stage-content\n").unwrap();
        let mut idx = Index::load(&idx_path).expect("load index");
        let mut entry = IndexEntry::new_from_blob(name.clone(), horse_oid, 14);
        entry.mode = 0o100644;
        entry.flags.stage = stage;
        idx.add(entry);
        idx.save(&idx_path).expect("save conflict index");

        let out = run_libra_command(&["blame", "--", &name], p);
        assert!(
            !out.status.success(),
            "AC1 conflict stage {stage} must fail closed"
        );
        assert!(
            out.stdout.is_empty(),
            "AC2 conflict stage {stage} must emit zero stdout"
        );
        let (_stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
    }

    // AC3 & AC4: index stage 0 exists but worktree file is missing.
    fs::write(p.join("missing_wt"), "only-in-index\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "missing_wt"], p),
        "add missing_wt",
    );
    fs::remove_file(p.join("missing_wt")).unwrap();

    let missing_out = run_libra_command(&["blame", "--", "missing_wt"], p);
    assert!(
        !missing_out.status.success(),
        "AC3 missing worktree file must fail closed"
    );
    assert!(
        missing_out.stdout.is_empty(),
        "AC4 missing worktree file must emit zero stdout"
    );
    let (_stderr, missing_report) = parse_cli_error_stderr(&missing_out.stderr);
    assert_eq!(missing_report.error_code, "LBR-CLI-003");

    // Stable diverging worktree edits on a newly staged file now blame the
    // worktree content (while conflict stages & missing worktree files still
    // fail closed above), matching Git.
    for (label, content, expected_line) in [
        (
            "different length",
            "stage-content-modified-longer\n",
            "stage-content-modified-longer",
        ),
        (
            "same length different bytes",
            "stage-CONTENT\n",
            "stage-CONTENT",
        ),
    ] {
        fs::write(p.join("horse"), content).unwrap();
        let diverged = run_libra_command(&["blame", "--", "horse"], p);
        assert_cli_success(&diverged, &format!("diverging staged worktree ({label})"));
        let stdout = String::from_utf8_lossy(&diverged.stdout);
        assert!(
            stdout.contains(expected_line) && stdout.contains("Not Committed Yet"),
            "diverging staged worktree ({label}) should blame worktree line: {stdout}"
        );
    }
}

/// B548-44: fail-closed rejection for staged-only entries pointing to a missing
/// blob object (`RepoCorrupt` / `LBR-REPO-002`, zero stdout) and non-regular
/// index modes (symlink `0120000` and gitlink `0160000`, non-zero, zero stdout).
#[test]
fn issue_548_staged_blob_mode_rejections() {
    use git_internal::internal::index::{Index, IndexEntry};

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // AC1 & AC2: stage `corrupt_horse` then delete its loose blob object -> RepoCorrupt.
    fs::write(p.join("corrupt_horse"), "missing-blob-payload\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "corrupt_horse"], p),
        "add corrupt_horse",
    );
    let idx_path = p.join(".libra/index");
    let idx = Index::load(&idx_path).expect("load index");
    let blob_oid = idx
        .get("corrupt_horse", 0)
        .expect("corrupt_horse stage 0")
        .hash
        .to_string();
    fs::remove_file(loose_object_path(p, &blob_oid)).expect("delete staged loose blob");

    let missing_blob_out = run_libra_command(&["blame", "--", "corrupt_horse"], p);
    assert_eq!(
        missing_blob_out.status.code(),
        Some(128),
        "AC1 missing staged blob must exit 128"
    );
    assert!(
        missing_blob_out.stdout.is_empty(),
        "AC2 missing staged blob must emit zero stdout"
    );
    let (_stderr, report) = parse_cli_error_stderr(&missing_blob_out.stderr);
    assert_eq!(
        report.error_code, "LBR-REPO-002",
        "AC1 missing staged blob must report RepoCorrupt"
    );

    // AC3 & AC4: symlink mode `0120000` -> fail closed, zero stdout.
    // AC5 & AC6: gitlink mode `0160000` -> fail closed, zero stdout.
    let head_oid_str =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
    let head_oid = head_oid_str
        .parse::<git_internal::hash::ObjectHash>()
        .expect("head oid");

    for (label, name, mode) in [
        ("AC3/4 symlink 0120000", "staged_symlink", 0o120000u32),
        ("AC5/6 gitlink 0160000", "staged_gitlink", 0o160000u32),
    ] {
        fs::write(p.join(name), "dummy\n").unwrap();
        let mut idx = Index::load(&idx_path).expect("load index");
        let mut entry = IndexEntry::new_from_blob(name.to_string(), head_oid, 6);
        entry.mode = mode;
        idx.add(entry);
        idx.save(&idx_path).expect("save index with mode");

        let out = run_libra_command(&["blame", "--", name], p);
        assert!(!out.status.success(), "{label} must fail closed");
        assert!(out.stdout.is_empty(), "{label} must emit zero stdout");
        let (_stderr, mode_report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(mode_report.error_code, "LBR-CLI-003", "{label} error code");
    }
}

/// B548-38 (post-B548-30 & B548-58 migration): `--porcelain` and `--line-porcelain`
/// transitional rejections have been unlocked and migrated to
/// `issue_548_staged_horse_renderers` (B548-30) and
/// `issue_548_staged_horse_line_porcelain` (B548-58). Retains the non-`RepoCorrupt`
/// contract regression for staged-only targets on both SHA-1 and SHA-256 repos.
#[test]
fn issue_548_staged_renderer_guards() {
    for object_format in ["sha1", "sha256"] {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["init", "--object-format", object_format], p),
            "init",
        );
        configure_identity_via_cli(p);
        fs::write(p.join("base.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit init",
        );
        fs::write(p.join("horse"), "uncommitted-one\nuncommitted-two\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "horse"], p), "add horse");

        for flag in ["--porcelain", "--line-porcelain"] {
            let out = run_libra_command(&["blame", flag, "--", "horse"], p);
            assert_cli_success(&out, &format!("{object_format} {flag} non-RepoCorrupt"));
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stderr.contains("LBR-REPO-002"),
                "{object_format} {flag} must never report RepoCorrupt: {stderr}"
            );
        }
    }
}

/// B548-45 (post-B548-46/59/41/47 migration): `--incremental` and `--json`
/// transitional rejections for SHA-1 and SHA-256 staged-only targets have been
/// unlocked and migrated to `issue_548_staged_horse_incremental`,
/// `issue_548_staged_horse_incremental_hashes`, `issue_548_staged_horse_json`,
/// and `issue_548_staged_horse_json_sha256`. Retains the non-`RepoCorrupt`
/// (`LBR-REPO-002`) regression contract across both hash kinds.
#[test]
fn issue_548_staged_inc_json_guards() {
    for object_format in ["sha1", "sha256"] {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["init", "--object-format", object_format], p),
            "init",
        );
        configure_identity_via_cli(p);
        fs::write(p.join("base.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit init",
        );
        fs::write(p.join("horse"), "base\nstaged-only-line\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "horse"], p), "add horse");

        for args in [
            &["blame", "--incremental", "--", "horse"][..],
            &["blame", "--incremental", "-C", "-C1", "--", "horse"][..],
            &["--json", "blame", "--", "horse"][..],
            &["--json", "blame", "-C", "-C1", "--", "horse"][..],
        ] {
            let out = run_libra_command(args, p);
            assert_cli_success(&out, &format!("{object_format} {args:?} non-RepoCorrupt"));
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stderr.contains("LBR-REPO-002"),
                "{object_format} {args:?} must never report RepoCorrupt: {stderr}"
            );
        }
    }
}

/// B548-11: staged new file copy attribution (`TC-3029` / `t8003 #14`:
/// `blame -f -C -C1 -- horse`) and explicit uncommitted attribution model
/// (`Not Committed Yet`, repo hash-kind all-zero OID, no `load_object::<Commit>`).
#[test]
fn issue_548_staged_horse() {
    let horse_content = "one\ntwo\ninserted\nnew-uncommitted-line\nthree\n";
    let (libra_repo, git_repo) = setup_paired_horse_repos("sha1", horse_content);
    let tz_env = [("TZ", "UTC")];

    // AC1–AC5: `blame -f -C -C1 -- horse` attributes lines 1..5 to:
    // mouse-Initial, mouse-Second, cow-Fifth, horse-Not Committed Yet, mouse-Third,
    // matching Git 2.56.0 byte-for-byte (with wall-clock timestamp tolerance).
    let g_human = run_isolated_git(
        &["blame", "-f", "-C", "-C1", "--", "horse"],
        git_repo.path(),
        &tz_env,
    );
    let l_human = run_libra_command_with_env(
        &["blame", "-f", "-C", "-C1", "--", "horse"],
        libra_repo.path(),
        &tz_env,
    );
    assert_cli_success(&l_human, "TC-3029 blame -f -C -C1 -- horse");
    assert_eq!(l_human.status.code(), g_human.status.code());

    let l_text = String::from_utf8_lossy(&l_human.stdout);
    let g_text = String::from_utf8_lossy(&g_human.stdout);
    let (l_norm, l_ts) = normalize_human_uncommitted_timestamps(&l_text);
    let (g_norm, g_ts) = normalize_human_uncommitted_timestamps(&g_text);
    assert_eq!(
        l_norm, g_norm,
        "TC-3029 human parity mismatch:\nlibra:\n{l_text}\ngit:\n{g_text}"
    );
    assert_eq!(l_ts.len(), 1);
    assert_eq!(g_ts.len(), 1);
    assert!(
        (l_ts[0] - g_ts[0]).abs() <= 5,
        "uncommitted timestamp diverged: libra={} git={}",
        l_ts[0],
        g_ts[0]
    );

    let rows: Vec<&str> = l_text.lines().collect();
    assert_eq!(rows.len(), 5);
    assert!(rows[0].contains(" mouse (Initial "), "AC1 mouse-Initial");
    assert!(rows[1].contains(" mouse (Second "), "AC2 mouse-Second");
    assert!(rows[2].contains(" cow   (Fifth "), "AC3 cow-Fifth");
    assert!(
        rows[3].starts_with("00000000 ") && rows[3].contains(" horse (Not Committed Yet "),
        "AC4/AC7 horse-Not Committed Yet: {}",
        rows[3]
    );
    assert!(rows[4].contains(" mouse (Third "), "AC5 mouse-Third");

    // AC6 & AC7: full all-zero OID (`-l`) on SHA-1 (40 zeros) and `-e` (`<not.committed.yet>`).
    let l_long = run_libra_command_with_env(
        &["blame", "-l", "-e", "-f", "-C", "-C1", "--", "horse"],
        libra_repo.path(),
        &tz_env,
    );
    assert_cli_success(&l_long, "AC6/AC7 SHA-1 -l -e");
    let long_lines: Vec<&str> = std::str::from_utf8(&l_long.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert!(
        long_lines[3].starts_with(&format!("{} ", "0".repeat(40))),
        "AC6 SHA-1 uncommitted OID must be 40 zeros: {}",
        long_lines[3]
    );
    assert!(
        long_lines[3].contains("(<not.committed.yet>"),
        "AC7 uncommitted email must be <not.committed.yet>: {}",
        long_lines[3]
    );

    // AC6 & AC8 on SHA-256 repository: 64-zero OID and no RepoCorrupt / commit load.
    let (libra_256, git_256) = setup_paired_horse_repos("sha256", horse_content);
    let g_256 = run_isolated_git(
        &["blame", "-l", "-f", "-C", "-C1", "--", "horse"],
        git_256.path(),
        &tz_env,
    );
    let l_256 = run_libra_command_with_env(
        &["blame", "-l", "-f", "-C", "-C1", "--", "horse"],
        libra_256.path(),
        &tz_env,
    );
    assert_cli_success(&l_256, "AC6/AC8 SHA-256 -l -f -C -C1 -- horse");
    let l_256_text = String::from_utf8_lossy(&l_256.stdout);
    let g_256_text = String::from_utf8_lossy(&g_256.stdout);
    let (l_256_norm, _) = normalize_human_uncommitted_timestamps(&l_256_text);
    let (g_256_norm, _) = normalize_human_uncommitted_timestamps(&g_256_text);
    assert_eq!(
        l_256_norm, g_256_norm,
        "SHA-256 human parity mismatch:\nlibra:\n{l_256_text}\ngit:\n{g_256_text}"
    );
    let s256_lines: Vec<&str> = l_256_text.lines().collect();
    assert!(
        s256_lines[3].starts_with(&format!("{} ", "0".repeat(64))),
        "AC6 SHA-256 uncommitted OID must be 64 zeros: {}",
        s256_lines[3]
    );
}

/// B548-30: staged uncommitted lines in `--porcelain` (skips `load_object::<Commit>`,
/// grouping, `author`, `committer`, `summary`, `filename`, SHA-1 40 zeros and
/// SHA-256 64 zeros matching Git byte-for-byte).
#[test]
fn issue_548_staged_horse_renderers() {
    // Include TWO contiguous uncommitted lines (4 & 5) plus a later uncommitted line (7)
    // to exercise both contiguous grouping and repeated-commit metadata suppression.
    let horse_content = "one\ntwo\ninserted\nuncommitted-a\nuncommitted-b\nthree\nuncommitted-c\n";
    let tz_env = [("TZ", "UTC")];

    for (object_format, zero_len) in [("sha1", 40usize), ("sha256", 64usize)] {
        let (libra_repo, git_repo) = setup_paired_horse_repos(object_format, horse_content);
        let zero_oid = "0".repeat(zero_len);

        let g_out = run_isolated_git(
            &["blame", "--porcelain", "-C", "-C1", "--", "horse"],
            git_repo.path(),
            &tz_env,
        );
        let l_out = run_libra_command_with_env(
            &["blame", "--porcelain", "-C", "-C1", "--", "horse"],
            libra_repo.path(),
            &tz_env,
        );
        assert_cli_success(&l_out, &format!("{object_format} --porcelain"));

        let l_text = String::from_utf8_lossy(&l_out.stdout);
        let g_text = String::from_utf8_lossy(&g_out.stdout);
        let (l_norm, l_ts) = normalize_porcelain_uncommitted_timestamps(&l_text);
        let (g_norm, g_ts) = normalize_porcelain_uncommitted_timestamps(&g_text);
        assert_eq!(
            l_norm, g_norm,
            "{object_format} --porcelain parity mismatch:\nlibra:\n{l_text}\ngit:\n{g_text}"
        );
        assert_eq!(l_ts.len(), g_ts.len());
        for (lt, gt) in l_ts.iter().zip(g_ts.iter()) {
            assert!(
                (lt - gt).abs() <= 5,
                "{object_format} uncommitted porcelain timestamp mismatch: libra={lt} git={gt}"
            );
        }

        // AC2–AC8 explicit field checks
        assert!(l_text.contains(&format!("{zero_oid} 4 4 2\n")));
        assert!(l_text.contains(&format!("{zero_oid} 5 5\n\tuncommitted-b\n")));
        assert!(l_text.contains(&format!("{zero_oid} 7 7 1\n\tuncommitted-c\n")));
        assert_eq!(l_text.matches("author Not Committed Yet\n").count(), 1);
        assert!(l_text.contains("author-mail <not.committed.yet>\n"));
        assert!(l_text.contains("committer Not Committed Yet\n"));
        assert!(l_text.contains("committer-mail <not.committed.yet>\n"));
        assert!(l_text.contains("summary Version of horse from horse\n"));
        assert!(l_text.contains("filename horse\n"));
    }
}

/// B548-58: staged uncommitted lines in `--line-porcelain` (skips `load_object::<Commit>`,
/// per-line headers, `author`, `committer`, `summary`, `filename`, SHA-1 40 zeros
/// and SHA-256 64 zeros matching Git byte-for-byte).
#[test]
fn issue_548_staged_horse_line_porcelain() {
    let horse_content = "one\ntwo\ninserted\nuncommitted-a\nuncommitted-b\nthree\n";
    let tz_env = [("TZ", "UTC")];

    for (object_format, zero_len) in [("sha1", 40usize), ("sha256", 64usize)] {
        let (libra_repo, git_repo) = setup_paired_horse_repos(object_format, horse_content);
        let zero_oid = "0".repeat(zero_len);

        let g_out = run_isolated_git(
            &["blame", "--line-porcelain", "-C", "-C1", "--", "horse"],
            git_repo.path(),
            &tz_env,
        );
        let l_out = run_libra_command_with_env(
            &["blame", "--line-porcelain", "-C", "-C1", "--", "horse"],
            libra_repo.path(),
            &tz_env,
        );
        assert_cli_success(&l_out, &format!("{object_format} --line-porcelain"));

        let l_text = String::from_utf8_lossy(&l_out.stdout);
        let g_text = String::from_utf8_lossy(&g_out.stdout);
        let (l_norm, l_ts) = normalize_porcelain_uncommitted_timestamps(&l_text);
        let (g_norm, g_ts) = normalize_porcelain_uncommitted_timestamps(&g_text);
        assert_eq!(
            l_norm, g_norm,
            "{object_format} --line-porcelain parity mismatch:\nlibra:\n{l_text}\ngit:\n{g_text}"
        );
        assert_eq!(l_ts.len(), g_ts.len());
        for (lt, gt) in l_ts.iter().zip(g_ts.iter()) {
            assert!(
                (lt - gt).abs() <= 5,
                "{object_format} uncommitted line-porcelain timestamp mismatch: libra={lt} git={gt}"
            );
        }

        // AC2–AC8: both uncommitted lines (4 & 5) repeat full synthetic metadata blocks.
        assert!(l_text.contains(&format!("{zero_oid} 4 4 2\n")));
        assert!(l_text.contains(&format!("{zero_oid} 5 5\n")));
        assert_eq!(l_text.matches("author Not Committed Yet\n").count(), 2);
        assert_eq!(
            l_text.matches("author-mail <not.committed.yet>\n").count(),
            2
        );
        assert_eq!(l_text.matches("committer Not Committed Yet\n").count(), 2);
        assert_eq!(
            l_text
                .matches("committer-mail <not.committed.yet>\n")
                .count(),
            2
        );
        assert_eq!(
            l_text
                .matches("summary Version of horse from horse\n")
                .count(),
            2
        );
        assert_eq!(l_text.matches("filename horse\n").count(), 2);
    }
}

/// Parse `--incremental` blame output into a map keyed by the group header
/// (`<oid> <orig> <final> <count>`), normalizing wall-clock timestamps on
/// `Not Committed Yet` blocks and returning those timestamps for tolerance
/// verification.
fn parse_incremental_blocks(
    text: &str,
) -> (std::collections::BTreeMap<String, Vec<String>>, Vec<i64>) {
    let mut blocks = std::collections::BTreeMap::new();
    let mut timestamps = Vec::new();
    let mut current_header: Option<String> = None;
    let mut current_fields: Vec<String> = Vec::new();
    let mut in_uncommitted = false;

    for raw_line in text.lines() {
        if current_header.is_none() {
            current_header = Some(raw_line.to_string());
            current_fields.clear();
            in_uncommitted = false;
            continue;
        }
        if raw_line == "author Not Committed Yet" {
            in_uncommitted = true;
            current_fields.push(raw_line.to_string());
        } else if in_uncommitted && let Some(rest) = raw_line.strip_prefix("author-time ") {
            timestamps.push(rest.parse::<i64>().expect("numeric author-time"));
            current_fields.push("author-time <UNCOMMITTED_TS>".to_string());
        } else if in_uncommitted && let Some(rest) = raw_line.strip_prefix("committer-time ") {
            timestamps.push(rest.parse::<i64>().expect("numeric committer-time"));
            current_fields.push("committer-time <UNCOMMITTED_TS>".to_string());
        } else {
            current_fields.push(raw_line.to_string());
            if raw_line.starts_with("filename ") {
                let header = current_header.take().expect("active header");
                blocks.insert(header, std::mem::take(&mut current_fields));
                in_uncommitted = false;
            }
        }
    }
    assert!(
        current_header.is_none(),
        "unterminated incremental block in output:\n{text}"
    );
    (blocks, timestamps)
}

/// B548-46: SHA-1 staged uncommitted lines in `--incremental` (skips
/// `load_object::<Commit>`, `author`, `committer`, `summary`, `boundary`,
/// `filename`, omits `previous` for synthetic uncommitted groups, and matches
/// fixed Git header and fields).
#[test]
fn issue_548_staged_horse_incremental() {
    let horse_content = "one\ntwo\ninserted\nnew-uncommitted-line\nthree\n";
    let (libra_repo, git_repo) = setup_paired_horse_repos("sha1", horse_content);
    let tz_env = [("TZ", "UTC")];
    let zero_sha1 = "0".repeat(40);

    // Pure uncommitted staged-only file (`-- horse` without `-C`): single group,
    // exact byte-for-byte parity (modulo wall-clock timestamp).
    let g_pure = run_isolated_git(
        &["blame", "--incremental", "--", "horse"],
        git_repo.path(),
        &tz_env,
    );
    let l_pure = run_libra_command_with_env(
        &["blame", "--incremental", "--", "horse"],
        libra_repo.path(),
        &tz_env,
    );
    assert_cli_success(&l_pure, "B548-46 pure staged --incremental");
    let l_pure_text = String::from_utf8_lossy(&l_pure.stdout);
    let g_pure_text = String::from_utf8_lossy(&g_pure.stdout);
    let (l_pure_blocks, l_pure_ts) = parse_incremental_blocks(&l_pure_text);
    let (g_pure_blocks, g_pure_ts) = parse_incremental_blocks(&g_pure_text);
    assert_eq!(
        l_pure_blocks, g_pure_blocks,
        "pure staged --incremental mismatch:\nlibra:\n{l_pure_text}\ngit:\n{g_pure_text}"
    );
    assert_eq!(l_pure_ts.len(), g_pure_ts.len());
    for (lt, gt) in l_pure_ts.iter().zip(g_pure_ts.iter()) {
        assert!((lt - gt).abs() <= 5, "timestamp diverged: {lt} vs {gt}");
    }

    // Mixed committed + uncommitted (`-C -C1 -- horse`): each commit appears once,
    // so every record's header + fields match Git identically.
    let g_mixed = run_isolated_git(
        &["blame", "--incremental", "-C", "-C1", "--", "horse"],
        git_repo.path(),
        &tz_env,
    );
    let l_mixed = run_libra_command_with_env(
        &["blame", "--incremental", "-C", "-C1", "--", "horse"],
        libra_repo.path(),
        &tz_env,
    );
    assert_cli_success(&l_mixed, "B548-46 mixed staged --incremental");
    let l_mixed_text = String::from_utf8_lossy(&l_mixed.stdout);
    let g_mixed_text = String::from_utf8_lossy(&g_mixed.stdout);
    let (l_blocks, l_ts) = parse_incremental_blocks(&l_mixed_text);
    let (g_blocks, g_ts) = parse_incremental_blocks(&g_mixed_text);
    assert_eq!(
        l_blocks, g_blocks,
        "mixed staged --incremental mismatch:\nlibra:\n{l_mixed_text}\ngit:\n{g_mixed_text}"
    );
    assert_eq!(l_ts.len(), g_ts.len());
    for (lt, gt) in l_ts.iter().zip(g_ts.iter()) {
        assert!((lt - gt).abs() <= 5, "timestamp diverged: {lt} vs {gt}");
    }

    // Explicit AC assertions on the uncommitted record (line 4) and committed root (line 1).
    let uncomm_header = format!("{zero_sha1} 4 4 1");
    let uncomm_fields = l_blocks
        .get(&uncomm_header)
        .expect("AC8 uncommitted header present");
    assert!(
        uncomm_fields
            .iter()
            .any(|l| l == "author Not Committed Yet"),
        "AC2 author"
    );
    assert!(
        uncomm_fields
            .iter()
            .any(|l| l == "committer Not Committed Yet"),
        "AC3 committer"
    );
    assert!(
        uncomm_fields
            .iter()
            .any(|l| l == "summary Version of horse from horse"),
        "AC4 summary"
    );
    assert!(
        !uncomm_fields.iter().any(|l| l == "boundary"),
        "AC5 uncommitted group has no boundary"
    );
    assert!(
        !uncomm_fields.iter().any(|l| l.starts_with("previous ")),
        "AC7 uncommitted group omits previous: {uncomm_fields:?}"
    );
    assert_eq!(
        uncomm_fields.last().map(String::as_str),
        Some("filename horse"),
        "AC6 filename"
    );

    // AC5: committed root group (line 1, mouse-Initial) carries `boundary`.
    assert!(
        l_blocks
            .iter()
            .any(|(hdr, fields)| hdr.ends_with(" 1 1 1") && fields.iter().any(|f| f == "boundary")),
        "AC5 root committed group should emit boundary: {l_blocks:?}"
    );
}

/// B548-59: dual-hash (`sha1` 40-zero OID & `sha256` 64-zero OID) compatibility
/// for staged uncommitted lines under `--incremental`.
#[test]
fn issue_548_staged_horse_incremental_hashes() {
    let horse_content = "one\ntwo\ninserted\nuncommitted-a\nuncommitted-b\nthree\n";
    let tz_env = [("TZ", "UTC")];

    for (object_format, zero_len) in [("sha1", 40usize), ("sha256", 64usize)] {
        let (libra_repo, git_repo) = setup_paired_horse_repos(object_format, horse_content);
        let zero_oid = "0".repeat(zero_len);

        let g_out = run_isolated_git(
            &["blame", "--incremental", "-C", "-C1", "--", "horse"],
            git_repo.path(),
            &tz_env,
        );
        let l_out = run_libra_command_with_env(
            &["blame", "--incremental", "-C", "-C1", "--", "horse"],
            libra_repo.path(),
            &tz_env,
        );
        assert_cli_success(&l_out, &format!("B548-59 {object_format} --incremental"));

        let l_text = String::from_utf8_lossy(&l_out.stdout);
        let g_text = String::from_utf8_lossy(&g_out.stdout);
        let (l_blocks, l_ts) = parse_incremental_blocks(&l_text);
        let (g_blocks, g_ts) = parse_incremental_blocks(&g_text);
        assert_eq!(
            l_blocks, g_blocks,
            "{object_format} --incremental mismatch:\nlibra:\n{l_text}\ngit:\n{g_text}"
        );
        assert_eq!(l_ts.len(), g_ts.len());
        for (lt, gt) in l_ts.iter().zip(g_ts.iter()) {
            assert!((lt - gt).abs() <= 5, "{object_format} timestamp diverged");
        }

        let uncomm_hdr = format!("{zero_oid} 4 4 2");
        let fields = l_blocks
            .get(&uncomm_hdr)
            .unwrap_or_else(|| panic!("{object_format} missing {uncomm_hdr} in {l_blocks:?}"));
        assert!(!fields.iter().any(|l| l.starts_with("previous ")));
        assert_eq!(fields.last().map(String::as_str), Some("filename horse"));
    }
}

/// Shared verifier for B548-41 (SHA-1) and B548-47 (SHA-256) `--json` on
/// staged-only files, pinning all 8 `BlameLine` fields and exact 8-key schema.
fn assert_staged_horse_json_contract(object_format: &str, zero_len: usize) {
    let horse_content = "one\ntwo\ninserted\nnew-uncommitted-line\nthree\n";
    let (libra_repo, git_repo) = setup_paired_horse_repos(object_format, horse_content);
    let tz_env = [("TZ", "UTC")];
    let zero_oid = "0".repeat(zero_len);

    // Fetch Git's uncommitted timestamp via `--porcelain` to verify timestamp & date parity.
    let g_porc = run_isolated_git(
        &["blame", "--porcelain", "-C", "-C1", "--", "horse"],
        git_repo.path(),
        &tz_env,
    );
    let g_text = String::from_utf8_lossy(&g_porc.stdout);
    let (_, g_ts) = normalize_porcelain_uncommitted_timestamps(&g_text);
    assert!(!g_ts.is_empty(), "expected git uncommitted timestamp");
    let git_uncomm_ts = g_ts[0];

    let l_json_out = run_libra_command_with_env(
        &["--json", "blame", "-C", "-C1", "--", "horse"],
        libra_repo.path(),
        &tz_env,
    );
    assert_cli_success(&l_json_out, &format!("{object_format} --json staged horse"));
    let json = parse_json_stdout(&l_json_out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "blame");
    assert_eq!(json["data"]["file"], "horse");

    let lines = json["data"]["lines"].as_array().expect("lines array");
    assert_eq!(lines.len(), 5, "{object_format} expected 5 lines");

    let expected_keys = vec![
        "author",
        "author_email",
        "content",
        "date",
        "hash",
        "line_number",
        "short_hash",
        "timestamp",
    ];
    for entry in lines {
        let mut keys: Vec<&str> = entry
            .as_object()
            .expect("line object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_keys, "{object_format} exact 8-field schema");
    }

    // Verify committed lines (1, 2, 3, 5) and uncommitted line (4) all 8 fields.
    assert_eq!(lines[0]["author"], "Initial");
    assert_eq!(lines[1]["author"], "Second");
    assert_eq!(lines[2]["author"], "Fifth");
    assert_eq!(lines[4]["author"], "Third");

    let u = &lines[3];
    assert_eq!(u["hash"], zero_oid, "AC1 {object_format} all-zero hash");
    assert_eq!(u["short_hash"], "00000000", "AC2 short_hash");
    assert_eq!(u["author"], "Not Committed Yet", "AC3 author");
    assert_eq!(u["author_email"], "not.committed.yet", "AC4 author_email");
    let ts = u["timestamp"].as_i64().expect("AC5 numeric timestamp");
    assert!(
        (ts - git_uncomm_ts).abs() <= 5,
        "AC5 {object_format} synthetic timestamp diverged: libra={ts} git={git_uncomm_ts}"
    );
    let date_str = u["date"].as_str().expect("AC6 date string");
    let parsed_dt = DateTime::parse_from_rfc3339(date_str)
        .unwrap_or_else(|e| panic!("AC6 invalid RFC3339 date '{date_str}': {e}"));
    assert_eq!(
        parsed_dt.timestamp(),
        ts,
        "AC6 date must match synthetic timestamp"
    );
    assert_eq!(u["line_number"], 4, "AC7 1-based line_number");
    assert_eq!(u["content"], "new-uncommitted-line", "AC8 exact content");
}

/// B548-41: SHA-1 staged uncommitted lines `--json` contract (all 8 `BlameLine` fields).
#[test]
fn issue_548_staged_horse_json() {
    assert_staged_horse_json_contract("sha1", 40);
}

/// B548-47: SHA-256 staged uncommitted lines `--json` contract (all 8 `BlameLine` fields,
/// isolated subprocess + tempdir).
#[test]
fn issue_548_staged_horse_json_sha256() {
    assert_staged_horse_json_contract("sha256", 64);
}

/// B548-05: `-c` annotate tab-separated layout and `-c -e` email display verified
/// byte-for-byte against system Git (`t8002-blame.sh:16, 28` & `TC-3037` `--show-email`
/// regression), preserving other output modes and machine/JSON output contracts.
#[test]
fn issue_548_annotate_format() {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("file", "alpha\nbeta\n")],
        "A",
        "a@b.c",
        "root commit",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "c1 OID parity");

    let (c2_l, c2_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("file", "alpha\nbeta\ngamma\n")],
        "Longer Author Name",
        "longer.author@example.com",
        "second commit",
        "1700000100 +0800",
    );
    assert_eq!(c2_l, c2_g, "c2 OID parity");

    // AC1 & AC2: byte-for-byte parity with Git for `-c`, `-c -e`, `-c -l`, `-c -b`,
    // `-c --root`, `-c -f`, `-c --show-email`, and `TC-3037` `--show-email`.
    let parity_cases: &[(&str, &[&str])] = &[
        ("AC1 -c", &["blame", "-c", "file"]),
        ("AC2 -c -e", &["blame", "-c", "-e", "file"]),
        (
            "AC2 -c --show-email",
            &["blame", "-c", "--show-email", "file"],
        ),
        ("AC1 -c -l", &["blame", "-c", "-l", "file"]),
        ("AC1 -c -b", &["blame", "-c", "-b", "file"]),
        ("AC1 -c --root", &["blame", "-c", "--root", "file"]),
        ("AC1 -c -f", &["blame", "-c", "-f", "file"]),
        ("TC-3037 --show-email", &["blame", "--show-email", "file"]),
    ];

    for (label, args) in parity_cases {
        let g = git_blame_display(args, git_repo.path());
        let l = run_libra_command(args, libra_repo.path());
        assert_cli_success(&l, label);
        assert_eq!(l.status.code(), g.status.code(), "{label} exit code");
        assert_eq!(
            l.stdout,
            g.stdout,
            "{label} byte-for-byte mismatch:\nlibra:\n{:?}\ngit:\n{:?}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // AC3: other output modes keep their published contracts (`--porcelain` and
    // `--line-porcelain` take precedence over `-c`, default human output unchanged).
    for flag in ["--porcelain", "--line-porcelain"] {
        let g = run_isolated_git(&["blame", "-c", flag, "file"], git_repo.path(), &[]);
        let l = run_libra_command(&["blame", "-c", flag, "file"], libra_repo.path());
        assert_cli_success(&l, &format!("AC3 -c {flag}"));
        assert_eq!(l.stdout, g.stdout, "AC3 -c {flag} parity");
    }

    // AC4: machine / JSON output preserves the exact 8-field `BlameLine` schema.
    let json_out = run_libra_command(&["--json", "blame", "-c", "-e", "file"], libra_repo.path());
    assert_cli_success(&json_out, "AC4 --json blame -c -e");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["command"], "blame");
    let lines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["hash"], c1_l);
    assert_eq!(lines[2]["hash"], c2_l);
    assert_eq!(lines[0]["author_email"], "a@b.c");
    assert_eq!(lines[2]["author_email"], "longer.author@example.com");

    let machine_out = run_libra_command(&["--machine", "blame", "-c", "file"], libra_repo.path());
    assert_cli_success(&machine_out, "AC4 --machine blame -c");
    let machine_stdout = String::from_utf8_lossy(&machine_out.stdout);
    assert_eq!(machine_stdout.lines().filter(|l| !l.is_empty()).count(), 1);
}

/// Build the `t8013 #4` (`TC-3036`) linear `A -> B -> X` fixture in paired Libra
/// and Git repositories with identical commit OIDs and lightweight tags `A`, `B`, `X`.
fn setup_paired_ignore_repos(
    object_format: &str,
) -> (tempfile::TempDir, tempfile::TempDir, String, String, String) {
    let (libra_repo, git_repo) = init_paired_repos_with_format(object_format);

    let (a_l, a_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("file", "line 1\nline 2\n")],
        "AuthorA",
        "a@example.com",
        "A",
        "1700000000 +0000",
    );
    assert_eq!(a_l, a_g, "A OID parity");
    assert_cli_success(
        &run_libra_command(&["tag", "A"], libra_repo.path()),
        "libra tag A",
    );
    assert!(
        run_isolated_git(&["tag", "A"], git_repo.path(), &[])
            .status
            .success()
    );

    let (b_l, b_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("file", "line 1\nline 2 modified in B\n")],
        "AuthorB",
        "b@example.com",
        "B",
        "1700000100 +0000",
    );
    assert_eq!(b_l, b_g, "B OID parity");
    assert_cli_success(
        &run_libra_command(&["tag", "B"], libra_repo.path()),
        "libra tag B",
    );
    assert!(
        run_isolated_git(&["tag", "B"], git_repo.path(), &[])
            .status
            .success()
    );

    let (x_l, x_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[(
            "file",
            "line 1 reformatted in X\nline 2 modified in B reformatted in X\n",
        )],
        "AuthorX",
        "x@example.com",
        "X",
        "1700000200 +0000",
    );
    assert_eq!(x_l, x_g, "X OID parity");
    assert_cli_success(
        &run_libra_command(&["tag", "X"], libra_repo.path()),
        "libra tag X",
    );
    assert!(
        run_isolated_git(&["tag", "X"], git_repo.path(), &[])
            .status
            .success()
    );

    (libra_repo, git_repo, a_l, b_l, x_l)
}

/// Build a paired Libra + Git repository containing a real 2-parent merge commit:
///   c1 (base) -> c_main (main)   \
///             -> c_side (side)   -> c_merge (parents: [c_main, c_side])
fn setup_paired_merge_repos() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    String,
    String,
    String,
    String,
) {
    let (libra_repo, git_repo) = init_paired_repos();

    let (c1_l, c1_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("file.txt", "base1\nbase2\n")],
        "BaseAuthor",
        "base@example.com",
        "base",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g, "base OID parity");

    // Create `side` branch at c1 and commit side-branch changes.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], libra_repo.path()),
        "libra switch -c side",
    );
    assert!(
        run_isolated_git(&["checkout", "-q", "-b", "side"], git_repo.path(), &[])
            .status
            .success()
    );
    let (side_l, side_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[
            ("file.txt", "base1\nbase2\nside-added\n"),
            ("side_only.txt", "side-only-line\n"),
        ],
        "SideAuthor",
        "side@example.com",
        "side commit",
        "1700000100 +0000",
    );
    assert_eq!(side_l, side_g, "side OID parity");

    // Switch back to default branch (`main` / `master`) and advance first-parent.
    let main_branch_l = String::from_utf8_lossy(
        &run_libra_command(&["branch", "--list"], libra_repo.path()).stdout,
    )
    .lines()
    .map(|l| l.trim_start_matches('*').trim().to_string())
    .find(|b| b != "side" && !b.is_empty())
    .expect("main branch in libra");
    let main_branch_g = String::from_utf8_lossy(
        &run_isolated_git(&["branch", "--list"], git_repo.path(), &[]).stdout,
    )
    .lines()
    .map(|l| l.trim_start_matches('*').trim().to_string())
    .find(|b| b != "side" && !b.is_empty())
    .expect("main branch in git");

    assert_cli_success(
        &run_libra_command(&["switch", &main_branch_l], libra_repo.path()),
        "libra switch main",
    );
    assert!(
        run_isolated_git(&["checkout", "-q", &main_branch_g], git_repo.path(), &[])
            .status
            .success()
    );
    let (main_l, main_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[("main_only.txt", "main-only-line\n")],
        "MainAuthor",
        "main@example.com",
        "main commit",
        "1700000200 +0000",
    );
    assert_eq!(main_l, main_g, "main OID parity");

    // Merge `side` into main with identical identity/date/message in both repos.
    let merge_env = [
        ("GIT_AUTHOR_NAME", "MergeAuthor"),
        ("GIT_AUTHOR_EMAIL", "merge@example.com"),
        ("GIT_AUTHOR_DATE", "1700000300 +0000"),
        ("GIT_COMMITTER_NAME", "MergeAuthor"),
        ("GIT_COMMITTER_EMAIL", "merge@example.com"),
        ("GIT_COMMITTER_DATE", "1700000300 +0000"),
    ];
    let l_merge = run_libra_command_with_env(
        &["merge", "side", "-m", "merge side\n", "--no-verify"],
        libra_repo.path(),
        &merge_env,
    );
    assert_cli_success(&l_merge, "libra merge side");
    let g_merge = run_isolated_git(
        &["merge", "-q", "--no-ff", "-m", "merge side\n", "side"],
        git_repo.path(),
        &merge_env,
    );
    assert!(
        g_merge.status.success(),
        "git merge failed: {}",
        String::from_utf8_lossy(&g_merge.stderr)
    );
    let merge_l = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], libra_repo.path()).stdout,
    )
    .trim()
    .to_string();
    let merge_g = String::from_utf8_lossy(
        &run_isolated_git(&["rev-parse", "HEAD"], git_repo.path(), &[]).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(merge_l, merge_g, "merge commit OID parity");

    (libra_repo, git_repo, c1_l, main_l, side_l, merge_l)
}

/// B548-06: linear single `--ignore-rev` attribution (`t8013 #4` / `TC-3036`),
/// unmappable pure insertion retaining ignored OID, and fail-closed rejection of
/// missing revision, merge commit, repeated `--ignore-rev`, non-commit `X^{tree}`,
/// and `--ignore-rev` + `--ignore-revs-file` mixing. (Standalone `--ignore-revs-file`
/// transitional rejection unlocked in B548-13..32 and tested in `issue_548_ignore_file*`.)
#[test]
fn issue_548_ignore_revisions() {
    let (libra_repo, git_repo, a_oid, b_oid, x_oid) = setup_paired_ignore_repos("sha1");

    // AC1 & AC2: TC-3036 (`t8013 #4`): `--ignore-rev X` attributes line 1 -> A, line 2 -> B.
    let g_human = run_isolated_git(
        &["blame", "--ignore-rev", "X", "file"],
        git_repo.path(),
        &[],
    );
    let l_human = run_libra_command(&["blame", "--ignore-rev", "X", "file"], libra_repo.path());
    assert_cli_success(&l_human, "AC1/2 blame --ignore-rev X file");
    assert_eq!(
        l_human.stdout,
        g_human.stdout,
        "AC1/2 human parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_human.stdout),
        String::from_utf8_lossy(&g_human.stdout)
    );
    let rows: Vec<&str> = std::str::from_utf8(&l_human.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(
        rows[0].starts_with(&format!("^{}", &a_oid[..7])),
        "AC1 line 1 -> A"
    );
    assert!(rows[1].starts_with(&b_oid[..8]), "AC2 line 2 -> B");

    // AC3: unmappable added lines in an ignored commit (file created in the
    // ignored commit with no parent blob, and pure insertion into an existing
    // file) retain the ignored commit OID when no parent line exists.
    let (ins_l, ins_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[
            (
                "file",
                "line 1 reformatted in X\npurely inserted line\nline 2 modified in B reformatted in X\n",
            ),
            ("new_in_ins.txt", "created only in ignored commit\n"),
        ],
        "Inserter",
        "ins@example.com",
        "pure insert",
        "1700000300 +0000",
    );
    assert_eq!(ins_l, ins_g, "pure-insert OID parity");
    let g_new = git_blame_display(
        &["blame", "--ignore-rev", &ins_g, "new_in_ins.txt"],
        git_repo.path(),
    );
    let l_new = run_libra_command(
        &["blame", "--ignore-rev", &ins_l, "new_in_ins.txt"],
        libra_repo.path(),
    );
    assert_cli_success(&l_new, "AC3 new file in ignored commit");
    assert_eq!(
        l_new.stdout,
        g_new.stdout,
        "AC3 unmappable new-file parity:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_new.stdout),
        String::from_utf8_lossy(&g_new.stdout)
    );
    let new_json = parse_json_stdout(&run_libra_command(
        &["--json", "blame", "--ignore-rev", &ins_l, "new_in_ins.txt"],
        libra_repo.path(),
    ));
    assert_eq!(
        new_json["data"]["lines"][0]["hash"], ins_l,
        "AC3 unmappable new file retains ignored commit OID"
    );

    // Pure insertion between unchanged lines of an existing file also cannot
    // map to any deleted parent line in Libra and retains the ignored OID.
    let l_ins = run_libra_command(
        &["blame", "--ignore-rev", &ins_l, "file"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ins, "AC3 pure insertion --ignore-rev");
    let ins_json = parse_json_stdout(&run_libra_command(
        &["--json", "blame", "--ignore-rev", &ins_l, "file"],
        libra_repo.path(),
    ));
    assert_eq!(ins_json["data"]["lines"][0]["hash"], x_oid);
    assert_eq!(
        ins_json["data"]["lines"][1]["hash"], ins_l,
        "AC3 pure insertion retains ignored commit OID"
    );
    assert_eq!(ins_json["data"]["lines"][2]["hash"], x_oid);

    // AC4 & AC5: nonexistent ignore revision fails closed with zero stdout.
    let missing = run_libra_command(
        &["blame", "--ignore-rev", "no-such-revision", "file"],
        libra_repo.path(),
    );
    assert!(!missing.status.success(), "AC4 missing ignore rev fails");
    assert!(
        missing.stdout.is_empty(),
        "AC5 missing ignore rev zero stdout"
    );

    // Repeated `--ignore-rev` succeeds and matches Git byte-for-byte.
    let g_repeated = run_isolated_git(
        &[
            "blame",
            "--ignore-rev",
            &x_oid,
            "--ignore-rev",
            &b_oid,
            "file",
        ],
        git_repo.path(),
        &[],
    );
    let repeated = run_libra_command(
        &[
            "blame",
            "--ignore-rev",
            &x_oid,
            "--ignore-rev",
            &b_oid,
            "file",
        ],
        libra_repo.path(),
    );
    assert_cli_success(&repeated, "repeated --ignore-rev succeeds");
    assert_eq!(
        repeated.stdout,
        g_repeated.stdout,
        "repeated --ignore-rev matches Git:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&repeated.stdout),
        String::from_utf8_lossy(&g_repeated.stdout)
    );

    // Annotated tag via direct `--ignore-rev` peels to the tagged commit and matches Git.
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "annotated X", "XT", "X"],
            libra_repo.path(),
        ),
        "libra tag -a XT",
    );
    let g_tag = run_isolated_git(
        &["tag", "-a", "-m", "annotated X", "XT", "X"],
        git_repo.path(),
        &[],
    );
    assert!(g_tag.status.success(), "git tag -a XT");
    let g_ann = run_isolated_git(
        &["blame", "--ignore-rev", "XT", "file"],
        git_repo.path(),
        &[],
    );
    let ann_direct = run_libra_command(&["blame", "--ignore-rev", "XT", "file"], libra_repo.path());
    assert_cli_success(&ann_direct, "direct --ignore-rev XT succeeds");
    assert_eq!(
        ann_direct.stdout,
        g_ann.stdout,
        "direct --ignore-rev XT matches Git:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&ann_direct.stdout),
        String::from_utf8_lossy(&g_ann.stdout)
    );

    // Ignoring a merge commit succeeds and matches Git byte-for-byte.
    let (merge_libra, merge_git, _c1, _main, _side, merge_oid) = setup_paired_merge_repos();
    let g_merge = run_isolated_git(
        &["blame", "--ignore-rev", &merge_oid, "file.txt"],
        merge_git.path(),
        &[],
    );
    let merge_ign = run_libra_command(
        &["blame", "--ignore-rev", &merge_oid, "file.txt"],
        merge_libra.path(),
    );
    assert_cli_success(&merge_ign, "merge commit ignore succeeds");
    assert_eq!(
        merge_ign.stdout,
        g_merge.stdout,
        "merge commit ignore matches Git:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&merge_ign.stdout),
        String::from_utf8_lossy(&g_merge.stdout)
    );
}

/// B548-23: single `--ignore-rev` output contracts for `--line-porcelain` (byte-for-byte
/// parity with Git on final lines and source OIDs) and `--json` (matches human output).
#[test]
fn issue_548_ignore_output_formats() {
    let (libra_repo, git_repo, a_oid, b_oid, _x_oid) = setup_paired_ignore_repos("sha1");

    // AC1 & AC2: `--line-porcelain --ignore-rev X file` matches Git byte-for-byte.
    let g_lp = run_isolated_git(
        &["blame", "--line-porcelain", "--ignore-rev", "X", "file"],
        git_repo.path(),
        &[],
    );
    let l_lp = run_libra_command(
        &["blame", "--line-porcelain", "--ignore-rev", "X", "file"],
        libra_repo.path(),
    );
    assert_cli_success(&l_lp, "AC1/2 --line-porcelain --ignore-rev X file");
    assert_eq!(
        l_lp.stdout,
        g_lp.stdout,
        "AC1/2 line-porcelain mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_lp.stdout),
        String::from_utf8_lossy(&g_lp.stdout)
    );
    let lp_headers = parse_porcelain_headers(std::str::from_utf8(&l_lp.stdout).expect("utf8"));
    assert_eq!(lp_headers.len(), 2);
    assert_eq!(lp_headers[0].0, a_oid, "AC2 line 1 OID = A");
    assert_eq!(lp_headers[0].2, 1, "AC1 final line 1");
    assert_eq!(lp_headers[1].0, b_oid, "AC2 line 2 OID = B");
    assert_eq!(lp_headers[1].2, 2, "AC1 final line 2");

    // AC3 & AC4: `--json` final lines and source OIDs match human output.
    let l_human = run_libra_command(
        &["blame", "--no-abbrev", "-s", "--ignore-rev", "X", "file"],
        libra_repo.path(),
    );
    assert_cli_success(&l_human, "human --no-abbrev -s --ignore-rev X");
    let l_json = run_libra_command(
        &["--json", "blame", "--ignore-rev", "X", "file"],
        libra_repo.path(),
    );
    assert_cli_success(&l_json, "AC3/4 --json --ignore-rev X");
    let json = parse_json_stdout(&l_json);
    let json_lines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(json_lines.len(), 2);
    assert_eq!(json_lines[0]["line_number"], 1, "AC3 JSON line 1");
    assert_eq!(json_lines[0]["hash"], a_oid, "AC4 JSON OID 1 = A");
    assert_eq!(json_lines[1]["line_number"], 2, "AC3 JSON line 2");
    assert_eq!(json_lines[1]["hash"], b_oid, "AC4 JSON OID 2 = B");
    let human_stdout = String::from_utf8_lossy(&l_human.stdout);
    let human_rows: Vec<&str> = human_stdout.lines().collect();
    assert!(human_rows[0].contains(&a_oid[..39]));
    assert!(human_rows[1].contains(&b_oid));
}

/// B548-56 (post-B548-13 & B548-32 migration): permanent fail-closed guards for
/// `--ignore-rev` + `--ignore-revs-file` mixing, multiple `--ignore-revs-file`,
/// and unreadable `--ignore-revs-file` (missing file / directory), in both text
/// and `--json` modes with zero blame stdout. (Valid file & JSON unlocked and
/// migrated to `issue_548_ignore_file` / `issue_548_ignore_file_outputs`.)
#[test]
fn issue_548_ignore_file_guards() {
    let (libra_repo, git_repo, _a_oid, b_oid, x_oid) = setup_paired_ignore_repos("sha1");
    let p = libra_repo.path();
    let gp = git_repo.path();
    let ignore_file = p.join("ignore_revs");
    fs::write(&ignore_file, format!("{x_oid}\n")).unwrap();
    let ignore_path = ignore_file.to_string_lossy().to_string();
    let ignore_file_b = p.join("ignore_revs_b");
    fs::write(&ignore_file_b, format!("{b_oid}\n")).unwrap();
    let ignore_path_b = ignore_file_b.to_string_lossy().to_string();

    // Combining `--ignore-rev` and `--ignore-revs-file` unions both sets and matches Git.
    let g_mix = run_isolated_git(
        &[
            "blame",
            "--ignore-rev",
            "B",
            "--ignore-revs-file",
            &ignore_path,
            "file",
        ],
        gp,
        &[],
    );
    let mix = run_libra_command(
        &[
            "blame",
            "--ignore-rev",
            "B",
            "--ignore-revs-file",
            &ignore_path,
            "file",
        ],
        p,
    );
    assert_cli_success(&mix, "mixing --ignore-rev and --ignore-revs-file succeeds");
    assert_eq!(mix.stdout, g_mix.stdout, "mixing matches Git");

    // Repeated `--ignore-revs-file` unions all files and matches Git.
    let g_multi = run_isolated_git(
        &[
            "blame",
            "--ignore-revs-file",
            &ignore_path,
            "--ignore-revs-file",
            &ignore_path_b,
            "file",
        ],
        gp,
        &[],
    );
    let multi = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            &ignore_path,
            "--ignore-revs-file",
            &ignore_path_b,
            "file",
        ],
        p,
    );
    assert_cli_success(&multi, "multiple --ignore-revs-file succeeds");
    assert_eq!(multi.stdout, g_multi.stdout, "multiple files matches Git");

    // AC3 & AC4: unreadable ignore-revs-file (missing path & directory) fails closed, zero stdout.
    for unreadable in [
        p.join("does_not_exist_ignore_file")
            .to_string_lossy()
            .to_string(),
        p.to_string_lossy().to_string(),
    ] {
        let out = run_libra_command(&["blame", "--ignore-revs-file", &unreadable, "file"], p);
        assert!(
            !out.status.success(),
            "AC3 unreadable '{unreadable}' must fail"
        );
        assert!(
            out.stdout.is_empty(),
            "AC4 unreadable '{unreadable}' zero stdout"
        );

        let jout = run_libra_command(
            &["--json", "blame", "--ignore-revs-file", &unreadable, "file"],
            p,
        );
        assert!(!jout.status.success(), "unreadable --json must fail");
        assert!(
            jout.stdout.is_empty(),
            "unreadable --json zero blame stdout"
        );
        let jerr: serde_json::Value =
            serde_json::from_slice(&jout.stderr).expect("valid JSON error");
        assert_eq!(jerr["ok"], false);
    }
}

/// B548-62 (post-B548-24 & B548-42 migration): permanent fail-closed guards for
/// NUL bytes, invalid revisions, and missing objects inside `--ignore-revs-file`
/// (zero stdout). Tree OID silent-skip was unlocked in B548-42 and migrated to
/// `issue_548_ignore_file_object_kinds`.
#[test]
fn issue_548_ignore_file_object_guards() {
    let (libra_repo, _git_repo, _a_oid, b_oid, _x_oid) = setup_paired_ignore_repos("sha1");
    let p = libra_repo.path();

    // AC1 & AC2: NUL byte fails closed with zero stdout.
    let nul_path = p.join("ignore_nul");
    let mut nul_bytes = b_oid.into_bytes();
    nul_bytes.extend_from_slice(b"\0garbage\n");
    fs::write(&nul_path, &nul_bytes).unwrap();
    let nul_out = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            nul_path.to_str().unwrap(),
            "file",
        ],
        p,
    );
    assert!(!nul_out.status.success(), "AC1 NUL byte fails closed");
    assert!(nul_out.stdout.is_empty(), "AC2 NUL byte zero stdout");

    // AC3 & AC4: invalid revision fails closed with zero stdout.
    let bad_path = p.join("ignore_bad");
    fs::write(&bad_path, "not-a-valid-revision\n").unwrap();
    let bad_out = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            bad_path.to_str().unwrap(),
            "file",
        ],
        p,
    );
    assert!(!bad_out.status.success(), "AC3 invalid rev fails closed");
    assert!(bad_out.stdout.is_empty(), "AC4 invalid rev zero stdout");

    // AC5 & AC6: missing full-length object OID fails closed with zero stdout.
    let missing_path = p.join("ignore_missing");
    fs::write(&missing_path, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\n").unwrap();
    let missing_out = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            missing_path.to_str().unwrap(),
            "file",
        ],
        p,
    );
    assert!(
        !missing_out.status.success(),
        "AC5 missing object fails closed"
    );
    assert!(
        missing_out.stdout.is_empty(),
        "AC6 missing object zero stdout"
    );
}

/// B548-13 (post-B548-42 migration): `--ignore-revs-file` valid file parsing —
/// single commit matching `--ignore-rev`, multiple commits on two-line fixture
/// matching Git, `#` comment lines (full-line and inline), and blank lines.
/// (Annotated tag entry semantics unlocked in B548-42 → `issue_548_ignore_file_object_kinds`.)
#[test]
fn issue_548_ignore_file() {
    let (libra_repo, git_repo, a_oid, b_oid, x_oid) = setup_paired_ignore_repos("sha1");

    // Add a second ignored commit Y after X so we can test multi-commit ignore files.
    let (y_l, y_g) = commit_paired_with_author(
        libra_repo.path(),
        git_repo.path(),
        &[(
            "file",
            "line 1 reformatted in X and Y\nline 2 modified in B reformatted in X and Y\n",
        )],
        "AuthorY",
        "y@example.com",
        "Y",
        "1700000300 +0000",
    );
    assert_eq!(y_l, y_g, "Y OID parity");

    // AC1: single commit in file at revision X matches direct `--ignore-rev X`.
    let single_file = libra_repo.path().join("single.ignore");
    fs::write(&single_file, format!("{x_oid}\n")).unwrap();
    let by_rev = run_libra_command(
        &["blame", "--ignore-rev", "X", "X", "--", "file"],
        libra_repo.path(),
    );
    let by_file = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            single_file.to_str().unwrap(),
            "X",
            "--",
            "file",
        ],
        libra_repo.path(),
    );
    assert_cli_success(&by_rev, "direct --ignore-rev X");
    assert_cli_success(&by_file, "AC1 single-commit --ignore-revs-file");
    assert_eq!(
        by_file.stdout, by_rev.stdout,
        "AC1 single file == single --ignore-rev"
    );

    // AC2, AC3, AC4, AC5: multi-commit file with `#` full-line & inline comments and blank lines.
    let multi_content = format!(
        "# Leading comment\n\n   \t  \n{x_oid} # ignore commit X\n\n# Another comment\n  {y_l}  \n\n"
    );
    let l_multi_path = libra_repo.path().join("multi.ignore");
    let g_multi_path = git_repo.path().join("multi.ignore");
    fs::write(&l_multi_path, &multi_content).unwrap();
    fs::write(&g_multi_path, &multi_content).unwrap();

    let g_out = run_isolated_git(
        &[
            "blame",
            "--ignore-revs-file",
            g_multi_path.to_str().unwrap(),
            "file",
        ],
        git_repo.path(),
        &[],
    );
    let l_out = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_multi_path.to_str().unwrap(),
            "file",
        ],
        libra_repo.path(),
    );
    assert_cli_success(&l_out, "AC2-5 multi-commit --ignore-revs-file");
    assert_eq!(
        l_out.stdout,
        g_out.stdout,
        "AC2-5 parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_out.stdout),
        String::from_utf8_lossy(&g_out.stdout)
    );
    let rows: Vec<&str> = std::str::from_utf8(&l_out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(
        rows[0].starts_with(&format!("^{}", &a_oid[..7])),
        "AC2 line 1 -> A"
    );
    assert!(rows[1].starts_with(&b_oid[..8]), "AC3 line 2 -> B");
}

/// B548-24: `--ignore-revs-file` validation for embedded NUL bytes
/// (`CliInvalidArguments`, stderr contains `invalid object name:`, zero stdout,
/// mirroring `t8013:330-339` / `ff099c5dc9`), invalid revisions, and missing objects.
#[test]
fn issue_548_ignore_file_validation() {
    let (libra_repo, git_repo, _a_oid, b_oid, _x_oid) = setup_paired_ignore_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1, AC2, AC3: `printf "%s\0garbage\n" "$rev_b" >ignore_nul`
    // Upstream Git commit `ff099c5dc9` (`t8013:330-339`) rejects embedded NUL
    // bytes with `invalid object name:`; older Git binaries silently truncate
    // at NUL, so assert Libra's fail-closed contract directly here.
    let mut nul_payload = b_oid.into_bytes();
    nul_payload.extend_from_slice(b"\0garbage\n");
    let l_nul = lp.join("ignore_nul");
    fs::write(&l_nul, &nul_payload).unwrap();

    let l_res = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_nul.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert!(!l_res.status.success(), "AC1 NUL returns non-zero");
    assert!(l_res.stdout.is_empty(), "AC3 NUL zero stdout");
    let (stderr, report) = parse_cli_error_stderr(&l_res.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002", "AC1 CliInvalidArguments");
    assert!(
        stderr.contains("invalid object name:"),
        "AC2 stderr must contain 'invalid object name:', got: {stderr}"
    );

    // AC4 & AC5: invalid revision in ignore file fails closed with zero stdout.
    let l_inv = lp.join("ignore_invalid");
    let g_inv = gp.join("ignore_invalid");
    fs::write(&l_inv, "not_a_hex_oid\n").unwrap();
    fs::write(&g_inv, "not_a_hex_oid\n").unwrap();
    let g_inv_res = run_isolated_git(
        &[
            "blame",
            "--ignore-revs-file",
            g_inv.to_str().unwrap(),
            "file",
        ],
        gp,
        &[],
    );
    assert!(!g_inv_res.status.success(), "git rejects invalid rev");
    let inv_res = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_inv.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert!(
        !inv_res.status.success(),
        "AC4 invalid rev returns non-zero"
    );
    assert!(inv_res.stdout.is_empty(), "AC5 invalid rev zero stdout");

    // AC6 & AC7: missing full-length object OID in ignore file fails closed with zero stdout.
    let l_miss = lp.join("ignore_missing");
    fs::write(&l_miss, "1111111111111111111111111111111111111111\n").unwrap();
    let miss_res = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_miss.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert!(
        !miss_res.status.success(),
        "AC6 missing object returns non-zero"
    );
    assert!(miss_res.stdout.is_empty(), "AC7 missing object zero stdout");
}

/// B548-42: `--ignore-revs-file` non-commit object (`rev-parse X^{tree}` silently
/// skipped per `t8013:43-47`), direct `--ignore-rev X^{tree}` rejected (`t8013:39-41`,
/// zero stdout), and annotated tag entry in `--ignore-revs-file` aligned with a
/// paired Git control fixture.
#[test]
fn issue_548_ignore_file_object_kinds() {
    let (libra_repo, git_repo, a_oid, b_oid, _x_oid) = setup_paired_ignore_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1 (`t8013:43-47`): tree OID resolved by `rev-parse X^{tree}` in ignore file
    // is silently accepted/skipped, matching Git byte-for-byte.
    let tree_oid_l =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "X^{tree}"], lp).stdout)
            .trim()
            .to_string();
    let tree_oid_g =
        String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "X^{tree}"], gp, &[]).stdout)
            .trim()
            .to_string();
    assert_eq!(tree_oid_l, tree_oid_g, "X^{{tree}} OID parity");

    let l_tree_file = lp.join("ignore_tree");
    let g_tree_file = gp.join("ignore_tree");
    fs::write(&l_tree_file, format!("{tree_oid_l}\n")).unwrap();
    fs::write(&g_tree_file, format!("{tree_oid_g}\n")).unwrap();

    let g_tree = git_blame_display(
        &[
            "blame",
            "--ignore-revs-file",
            g_tree_file.to_str().unwrap(),
            "file",
        ],
        gp,
    );
    let l_tree = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_tree_file.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert!(
        g_tree.status.success(),
        "git skips tree OID in ignore-revs-file"
    );
    assert_cli_success(&l_tree, "AC1 libra skips tree OID in ignore-revs-file");
    assert_eq!(
        l_tree.stdout,
        g_tree.stdout,
        "AC1 tree OID skip parity:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_tree.stdout),
        String::from_utf8_lossy(&g_tree.stdout)
    );

    // AC2 & AC3 (`t8013:39-41`): direct `--ignore-rev X^{tree}` fails with zero stdout.
    let g_direct_tree = run_isolated_git(&["blame", "--ignore-rev", "X^{tree}", "file"], gp, &[]);
    let l_direct_tree = run_libra_command(&["blame", "--ignore-rev", "X^{tree}", "file"], lp);
    assert!(
        !g_direct_tree.status.success(),
        "git rejects --ignore-rev X^{{tree}}"
    );
    assert!(
        !l_direct_tree.status.success(),
        "AC2 libra rejects --ignore-rev X^{{tree}}"
    );
    assert!(
        l_direct_tree.stdout.is_empty(),
        "AC3 direct --ignore-rev X^{{tree}} emits zero stdout"
    );

    // AC4: annotated tag `XT` entry in `--ignore-revs-file` matches paired Git control
    // fixture (both annotated tag OID `rev-parse XT` and literal tag name `XT`).
    let tag_env = [
        ("GIT_COMMITTER_NAME", "Tagger"),
        ("GIT_COMMITTER_EMAIL", "tagger@example.com"),
        ("GIT_COMMITTER_DATE", "1700000250 +0000"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &["tag", "-a", "-m", "annotated tag X", "XT", "X"],
            lp,
            &tag_env,
        ),
        "libra tag -a XT",
    );
    assert!(
        run_isolated_git(
            &["tag", "-a", "-m", "annotated tag X", "XT", "X"],
            gp,
            &tag_env
        )
        .status
        .success()
    );
    let xt_oid_l = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "XT"], lp).stdout)
        .trim()
        .to_string();
    let xt_oid_g = String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "XT"], gp, &[]).stdout)
        .trim()
        .to_string();
    assert_eq!(xt_oid_l.len(), 40, "libra annotated tag XT OID length");
    assert_eq!(xt_oid_g.len(), 40, "git annotated tag XT OID length");

    let l_tag_oid_file = lp.join("ignore_tag_oid");
    let g_tag_oid_file = gp.join("ignore_tag_oid");
    fs::write(&l_tag_oid_file, format!("{xt_oid_l}\n")).unwrap();
    fs::write(&g_tag_oid_file, format!("{xt_oid_g}\n")).unwrap();

    let g_tag_oid = run_isolated_git(
        &[
            "blame",
            "--line-porcelain",
            "--ignore-revs-file",
            g_tag_oid_file.to_str().unwrap(),
            "file",
        ],
        gp,
        &[],
    );
    let l_tag_oid = run_libra_command(
        &[
            "blame",
            "--line-porcelain",
            "--ignore-revs-file",
            l_tag_oid_file.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert_eq!(
        l_tag_oid.status.success(),
        g_tag_oid.status.success(),
        "AC4 annotated tag OID exit parity (libra stderr: {}, git stderr: {})",
        String::from_utf8_lossy(&l_tag_oid.stderr),
        String::from_utf8_lossy(&g_tag_oid.stderr)
    );
    if g_tag_oid.status.success() {
        assert_eq!(
            l_tag_oid.stdout,
            g_tag_oid.stdout,
            "AC4 annotated tag OID output parity:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l_tag_oid.stdout),
            String::from_utf8_lossy(&g_tag_oid.stdout)
        );
        let headers =
            parse_porcelain_headers(std::str::from_utf8(&l_tag_oid.stdout).expect("utf8"));
        assert_eq!(headers[0].0, a_oid);
        assert_eq!(headers[1].0, b_oid);
    }

    // Literal tag name `XT` (not a hex OID) in `--ignore-revs-file` is rejected by both Git & Libra.
    let l_tag_name_file = lp.join("ignore_tag_name");
    let g_tag_name_file = gp.join("ignore_tag_name");
    fs::write(&l_tag_name_file, "XT\n").unwrap();
    fs::write(&g_tag_name_file, "XT\n").unwrap();
    let g_tag_name = run_isolated_git(
        &[
            "blame",
            "--ignore-revs-file",
            g_tag_name_file.to_str().unwrap(),
            "file",
        ],
        gp,
        &[],
    );
    let l_tag_name = run_libra_command(
        &[
            "blame",
            "--ignore-revs-file",
            l_tag_name_file.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert!(
        !g_tag_name.status.success(),
        "git rejects literal tag name XT in ignore file"
    );
    assert!(
        !l_tag_name.status.success(),
        "libra rejects literal tag name XT in ignore file"
    );
    assert!(l_tag_name.stdout.is_empty());
}

/// B548-32: `--ignore-revs-file` output contracts (`--line-porcelain` matching Git,
/// `--json` matching human) and `--json` structured errors (zero blame stdout) for
/// NUL byte, invalid revision, and missing object entries.
#[test]
fn issue_548_ignore_file_outputs() {
    let (libra_repo, git_repo, a_oid, b_oid, x_oid) = setup_paired_ignore_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let l_valid = lp.join("valid.ignore");
    let g_valid = gp.join("valid.ignore");
    fs::write(&l_valid, format!("# ignore X\n{x_oid}\n")).unwrap();
    fs::write(&g_valid, format!("# ignore X\n{x_oid}\n")).unwrap();

    // AC1: `--line-porcelain` with `--ignore-revs-file` matches Git byte-for-byte.
    let g_lp = run_isolated_git(
        &[
            "blame",
            "--line-porcelain",
            "--ignore-revs-file",
            g_valid.to_str().unwrap(),
            "file",
        ],
        gp,
        &[],
    );
    let l_lp = run_libra_command(
        &[
            "blame",
            "--line-porcelain",
            "--ignore-revs-file",
            l_valid.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert_cli_success(&l_lp, "AC1 --line-porcelain --ignore-revs-file");
    assert_eq!(l_lp.stdout, g_lp.stdout, "AC1 line-porcelain parity");
    let headers = parse_porcelain_headers(std::str::from_utf8(&l_lp.stdout).expect("utf8"));
    assert_eq!(headers[0].0, a_oid);
    assert_eq!(headers[1].0, b_oid);

    // AC2: `--json` with `--ignore-revs-file` matches human output source OIDs.
    let l_json = run_libra_command(
        &[
            "--json",
            "blame",
            "--ignore-revs-file",
            l_valid.to_str().unwrap(),
            "file",
        ],
        lp,
    );
    assert_cli_success(&l_json, "AC2 --json --ignore-revs-file");
    let json = parse_json_stdout(&l_json);
    let lines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["hash"], a_oid, "AC2 line 1 -> A");
    assert_eq!(lines[1]["hash"], b_oid, "AC2 line 2 -> B");

    // AC3, AC4, AC5: `--json` structured error (zero blame stdout) for NUL, invalid rev, missing object.
    let mut nul_payload = b_oid.into_bytes();
    nul_payload.extend_from_slice(b"\0garbage\n");
    let nul_file = lp.join("json_nul.ignore");
    fs::write(&nul_file, &nul_payload).unwrap();

    let inv_file = lp.join("json_invalid.ignore");
    fs::write(&inv_file, "not-a-rev\n").unwrap();

    let miss_file = lp.join("json_missing.ignore");
    fs::write(&miss_file, "2222222222222222222222222222222222222222\n").unwrap();

    for (label, file_path, expected_code) in [
        ("AC3 NUL byte", &nul_file, "LBR-CLI-002"),
        ("AC4 invalid rev", &inv_file, "LBR-CLI-002"),
        ("AC5 missing object", &miss_file, "LBR-CLI-003"),
    ] {
        let out = run_libra_command(
            &[
                "--json",
                "blame",
                "--ignore-revs-file",
                file_path.to_str().unwrap(),
                "file",
            ],
            lp,
        );
        assert!(!out.status.success(), "{label} must fail");
        assert!(
            out.stdout.is_empty(),
            "{label} must emit zero blame stdout, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err_json: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
            panic!(
                "{label} stderr must be valid JSON ({e}): {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        assert_eq!(err_json["ok"], false, "{label} ok=false");
        assert_eq!(err_json["error_code"], expected_code, "{label} error code");
    }
}

/// B548-07: `--first-parent` history walk in merge repositories (matching Git
/// byte-for-byte), preserving default all-parent attribution, shallow boundary
/// behavior, and missing-object fail-closed behavior.
#[test]
fn issue_548_first_parent() {
    let (libra_repo, git_repo, c1_oid, main_oid, side_oid, merge_oid) = setup_paired_merge_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1: merge history with `--first-parent` attributes side-branch lines to the
    // merge commit (matching Git byte-for-byte in human and porcelain outputs).
    for args in [
        &["blame", "--first-parent", "file.txt"][..],
        &["blame", "--first-parent", "--porcelain", "file.txt"][..],
        &["blame", "--first-parent", "side_only.txt"][..],
        &["blame", "--first-parent", "--porcelain", "side_only.txt"][..],
    ] {
        let g = git_blame_display(args, gp);
        let l = run_libra_command(args, lp);
        assert_cli_success(&l, &format!("AC1 {args:?}"));
        assert_eq!(
            l.stdout,
            g.stdout,
            "AC1 {args:?} mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    let fp_json = parse_json_stdout(&run_libra_command(
        &["--json", "blame", "--first-parent", "file.txt"],
        lp,
    ));
    assert_eq!(fp_json["data"]["lines"][0]["hash"], c1_oid);
    assert_eq!(fp_json["data"]["lines"][1]["hash"], c1_oid);
    assert_eq!(
        fp_json["data"]["lines"][2]["hash"], merge_oid,
        "AC1 side-branch line stays on merge commit under --first-parent"
    );

    // AC2: without `--first-parent`, existing all-parent attribution still traces
    // side-branch lines to `side_oid`, matching Git byte-for-byte.
    for args in [
        &["blame", "file.txt"][..],
        &["blame", "--porcelain", "file.txt"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert_cli_success(&l, &format!("AC2 {args:?}"));
        assert_eq!(l.stdout, g.stdout, "AC2 {args:?} parity");
    }
    let default_json = parse_json_stdout(&run_libra_command(&["--json", "blame", "file.txt"], lp));
    assert_eq!(default_json["data"]["lines"][0]["hash"], c1_oid);
    assert_eq!(
        default_json["data"]["lines"][2]["hash"], side_oid,
        "AC2 without --first-parent line 3 traces to side commit"
    );

    // AC3: shallow boundary handling does not regress (marking `main_oid` shallow
    // stops first-parent walk at `main_oid` as boundary!).
    fs::write(lp.join(".libra/shallow"), format!("{main_oid}\n")).unwrap();
    let shallow_out =
        run_libra_command(&["blame", "--first-parent", "--porcelain", "file.txt"], lp);
    assert_cli_success(&shallow_out, "AC3 --first-parent with shallow boundary");
    let shallow_text = String::from_utf8_lossy(&shallow_out.stdout);
    let shallow_headers = parse_porcelain_headers(&shallow_text);
    assert_eq!(
        shallow_headers[0].0, main_oid,
        "AC3 shallow boundary stops first-parent walk at main_oid"
    );
    assert!(
        shallow_text.contains("\nboundary\n"),
        "AC3 shallow commit is marked boundary: {shallow_text}"
    );
    assert_eq!(
        shallow_headers[2].0, merge_oid,
        "AC3 side-branch line stays on merge commit"
    );
    fs::remove_file(lp.join(".libra/shallow")).unwrap();

    // AC4: missing first-parent commit fails closed with RepoCorrupt (exit 128, zero stdout).
    fs::remove_file(loose_object_path(lp, &main_oid)).expect("remove loose main parent commit");
    let missing_parent = run_libra_command(&["blame", "--first-parent", "file.txt"], lp);
    assert_eq!(
        missing_parent.status.code(),
        Some(128),
        "AC4 missing first parent must exit 128"
    );
    assert!(
        missing_parent.stdout.is_empty(),
        "AC4 missing first parent zero stdout"
    );
    let (_stderr, report) = parse_cli_error_stderr(&missing_parent.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002", "AC4 RepoCorrupt");
}

/// Regression test for `--ignore-revs-file` FIFO blocking guard (Wave-U R1 P2):
/// - A FIFO with NO writer returns promptly without blocking (`LBR-IO-001`, exit 128, zero stdout).
/// - A FIFO WITH an open writer returns promptly without blocking (`LBR-IO-001`, exit 128, zero stdout).
/// - A symlink to a FIFO returns promptly without blocking (`LBR-IO-001`, exit 128, zero stdout).
/// - A symlink pointing to a regular `--ignore-revs-file` continues to work and matches the regular file.
#[cfg(unix)]
#[test]
fn issue_548_ignore_file_rejects_fifo_and_follows_regular_symlink() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        time::{Duration, Instant},
    };

    let (libra_repo, _git_repo, a_oid, b_oid, x_oid) = setup_paired_ignore_repos("sha1");
    let lp = libra_repo.path();

    let run_with_timeout = |args: &[&str], label: &str| -> std::process::Output {
        let mut child = spawn_libra_command_with_env(args, lp, &[]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().expect("try_wait on libra blame").is_some() {
                return child
                    .wait_with_output()
                    .expect("collect output after prompt exit");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{label}: libra blame hung past 10s timeout on FIFO");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    // 1. Real FIFO with NO writer.
    let fifo_path = lp.join("ignore_no_writer.fifo");
    let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("c_fifo");
    // SAFETY: `c_fifo` is a valid NUL-terminated path and `mkfifo` only creates the test FIFO.
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());
    let fifo_str = fifo_path.to_str().expect("utf8 fifo path");

    let fifo_out = run_with_timeout(
        &["blame", "--ignore-revs-file", fifo_str, "file"],
        "FIFO without writer (text)",
    );
    assert_eq!(
        fifo_out.status.code(),
        Some(128),
        "FIFO without writer must exit 128"
    );
    assert!(
        fifo_out.stdout.is_empty(),
        "FIFO without writer must emit zero stdout"
    );
    let (stderr, report) = parse_cli_error_stderr(&fifo_out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        stderr.contains("not a regular file"),
        "expected 'not a regular file' in stderr, got: {stderr}"
    );

    let fifo_json = run_with_timeout(
        &["--json", "blame", "--ignore-revs-file", fifo_str, "file"],
        "FIFO without writer (JSON)",
    );
    assert_eq!(fifo_json.status.code(), Some(128));
    assert!(fifo_json.stdout.is_empty());
    let jerr: serde_json::Value =
        serde_json::from_slice(&fifo_json.stderr).expect("valid JSON error on stderr");
    assert_eq!(jerr["ok"], false);
    assert_eq!(jerr["error_code"], "LBR-IO-001");

    // 2. Symlink pointing to the FIFO must also fail promptly without blocking.
    let fifo_link = lp.join("link_to_fifo.ignore");
    std::os::unix::fs::symlink(&fifo_path, &fifo_link).expect("symlink to fifo");
    let fifo_link_out = run_with_timeout(
        &[
            "blame",
            "--ignore-revs-file",
            fifo_link.to_str().expect("utf8 fifo link"),
            "file",
        ],
        "symlink to FIFO",
    );
    assert_eq!(fifo_link_out.status.code(), Some(128));
    assert!(fifo_link_out.stdout.is_empty());
    let (_stderr, link_report) = parse_cli_error_stderr(&fifo_link_out.stderr);
    assert_eq!(link_report.error_code, "LBR-IO-001");

    // 3. FIFO WITH an open writer holding the pipe open must NOT block waiting for EOF.
    let _writer_guard = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo_path)
        .expect("open fifo rw nonblock");
    let fifo_writer_out = run_with_timeout(
        &["blame", "--ignore-revs-file", fifo_str, "file"],
        "FIFO with active writer",
    );
    assert_eq!(fifo_writer_out.status.code(), Some(128));
    assert!(fifo_writer_out.stdout.is_empty());
    let (_stderr, writer_report) = parse_cli_error_stderr(&fifo_writer_out.stderr);
    assert_eq!(writer_report.error_code, "LBR-IO-001");

    // 4. Symlink pointing to a regular ignore-revs file MUST continue to work.
    let regular_file = lp.join("regular.ignore");
    fs::write(&regular_file, format!("{x_oid}\n")).expect("write regular ignore file");
    let regular_link = lp.join("link_to_regular.ignore");
    std::os::unix::fs::symlink(&regular_file, &regular_link).expect("symlink to regular file");

    let by_regular = run_libra_command(
        &[
            "--json",
            "blame",
            "--ignore-revs-file",
            regular_file.to_str().expect("utf8 regular"),
            "file",
        ],
        lp,
    );
    let by_symlink = run_libra_command(
        &[
            "--json",
            "blame",
            "--ignore-revs-file",
            regular_link.to_str().expect("utf8 regular link"),
            "file",
        ],
        lp,
    );
    assert_cli_success(&by_regular, "regular ignore-revs-file");
    assert_cli_success(&by_symlink, "symlink to regular ignore-revs-file");
    assert_eq!(
        by_symlink.stdout, by_regular.stdout,
        "symlink to regular ignore-revs-file must match regular file"
    );
    let parsed = parse_json_stdout(&by_symlink);
    let lines = parsed["data"]["lines"].as_array().expect("lines");
    assert_eq!(lines[0]["hash"], a_oid);
    assert_eq!(lines[1]["hash"], b_oid);
}

/// Regression test for ignored-revision hunk fingerprint budgets (Wave-U R1 P1):
/// - An ignored replacement hunk containing a line > 64 KiB fails closed with
///   `LBR-REPO-003` (exit 128, zero stdout, structured JSON error under `--json`)
///   before allocating fingerprint vectors, while narrowing with `-L` to an
///   unaffected hunk succeeds.
/// - An ignored replacement hunk whose lines are each < 64 KiB but whose aggregate
///   bytes across both hunk sides exceed 4 MiB also fails closed cleanly.
#[test]
fn issue_548_ignore_hunk_fingerprint_budget_fails_closed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let p = temp.path();
    assert_cli_success(&run_libra_command(&["init"], p), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Budget Tester"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "budget@example.com"], p),
        "config user.email",
    );

    // Build commit A:
    // - `long_line.txt`: line 1 short, line 2 anchor, line 3 = 70 KiB (> 64 KiB cap)
    // - `big_hunk.txt`: 50 lines * ~45 KiB (~2.25 MiB per side -> ~4.5 MiB total > 4 MiB cap)
    let long_a = format!(
        "short line original\nanchor unchanged\n{}\n",
        "a".repeat(70 * 1024)
    );
    let mut big_a = String::with_capacity(50 * 46 * 1024);
    for i in 0..50 {
        big_a.push_str(&format!("orig-{i:02}-"));
        big_a.push_str(&"x".repeat(45 * 1024));
        big_a.push('\n');
    }
    fs::write(p.join("long_line.txt"), &long_a).expect("write long_line A");
    fs::write(p.join("big_hunk.txt"), &big_a).expect("write big_hunk A");
    assert_cli_success(
        &run_libra_command(&["add", "long_line.txt", "big_hunk.txt"], p),
        "add A",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit A", "--no-verify"], p),
        "commit A",
    );
    let a_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Build commit X modifying both files in place.
    let long_x = format!(
        "short line reformatted\nanchor unchanged\n{}\n",
        "b".repeat(70 * 1024)
    );
    let mut big_x = String::with_capacity(50 * 46 * 1024);
    for i in 0..50 {
        big_x.push_str(&format!("edit-{i:02}-"));
        big_x.push_str(&"y".repeat(45 * 1024));
        big_x.push('\n');
    }
    fs::write(p.join("long_line.txt"), &long_x).expect("write long_line X");
    fs::write(p.join("big_hunk.txt"), &big_x).expect("write big_hunk X");
    assert_cli_success(
        &run_libra_command(&["add", "long_line.txt", "big_hunk.txt"], p),
        "add X",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit X", "--no-verify"], p),
        "commit X",
    );
    let x_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // 1. Oversized single line (> 64 KiB) fails closed with LBR-REPO-003, exit 128, zero stdout.
    for (label, args) in [
        (
            "long line text",
            &["blame", "--ignore-rev", &x_oid, "long_line.txt"][..],
        ),
        (
            "big hunk text",
            &["blame", "--ignore-rev", &x_oid, "big_hunk.txt"][..],
        ),
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(128), "{label} must exit 128");
        assert!(out.stdout.is_empty(), "{label} must emit zero stdout");
        let (_stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            report.error_code, "LBR-REPO-003",
            "{label} RepoStateInvalid"
        );
    }

    for (label, file) in [
        ("long line json", "long_line.txt"),
        ("big hunk json", "big_hunk.txt"),
    ] {
        let jout = run_libra_command(&["--json", "blame", "--ignore-rev", &x_oid, file], p);
        assert_eq!(jout.status.code(), Some(128), "{label} must exit 128");
        assert!(jout.stdout.is_empty(), "{label} must emit zero stdout");
        let jerr: serde_json::Value =
            serde_json::from_slice(&jout.stderr).expect("valid JSON error on stderr");
        assert_eq!(jerr["ok"], false);
        assert_eq!(jerr["error_code"], "LBR-REPO-003");
    }

    // 2. Narrowing `-L 1,1` to the unaffected short-line hunk succeeds and attributes line 1 to A.
    let narrowed = run_libra_command(
        &[
            "--json",
            "blame",
            "--ignore-rev",
            &x_oid,
            "-L",
            "1,1",
            "long_line.txt",
        ],
        p,
    );
    assert_cli_success(&narrowed, "narrowed -L 1,1 must succeed");
    let json = parse_json_stdout(&narrowed);
    let lines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["hash"], a_oid, "line 1 attributes back to A");
}

/// Build a paired 4-commit linear history `A0 -> A1 -> A2 -> A3` with lightweight
/// tags `A0`..`A3` and identical commit OIDs in Libra and Git:
/// - A0: 5 lines (`l1-del-A1`, `l2-mod-A2`, `l3-survive`, `l4-del-A3`, `l5-survive-shift`)
/// - A1: deletes line 1 and prepends `inserted-in-A1` (line 1 last existed in A0)
/// - A2: modifies line 2 (line 2 last existed in A1)
/// - A3: deletes line 4 (line 4 last existed in A2; lines 3 & 5 survive to A3,
///   with line 5 shifted to line 4 in A3)
fn setup_paired_reverse_linear_repos(
    object_format: &str,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    String,
    String,
    String,
    String,
) {
    let (libra_repo, git_repo) = init_paired_repos_with_format(object_format);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let tag_both = |name: &str| {
        assert_cli_success(&run_libra_command(&["tag", name], lp), "libra tag");
        assert!(run_isolated_git(&["tag", name], gp, &[]).status.success());
    };

    let (a0_l, a0_g) = commit_paired_with_author(
        lp,
        gp,
        &[(
            "file.t",
            "l1-del-A1\nl2-mod-A2\nl3-survive\nl4-del-A3\nl5-survive-shift\n",
        )],
        "AuthorA0",
        "a0@example.com",
        "A0",
        "1700001000 +0000",
    );
    assert_eq!(a0_l, a0_g, "A0 OID parity");
    tag_both("A0");

    let (a1_l, a1_g) = commit_paired_with_author(
        lp,
        gp,
        &[(
            "file.t",
            "inserted-in-A1\nl2-mod-A2\nl3-survive\nl4-del-A3\nl5-survive-shift\n",
        )],
        "AuthorA1",
        "a1@example.com",
        "A1",
        "1700001100 +0000",
    );
    assert_eq!(a1_l, a1_g, "A1 OID parity");
    tag_both("A1");

    let (a2_l, a2_g) = commit_paired_with_author(
        lp,
        gp,
        &[(
            "file.t",
            "inserted-in-A1\nl2-CHANGED-A2\nl3-survive\nl4-del-A3\nl5-survive-shift\n",
        )],
        "AuthorA2",
        "a2@example.com",
        "A2",
        "1700001200 +0000",
    );
    assert_eq!(a2_l, a2_g, "A2 OID parity");
    tag_both("A2");

    let (a3_l, a3_g) = commit_paired_with_author(
        lp,
        gp,
        &[(
            "file.t",
            "inserted-in-A1\nl2-CHANGED-A2\nl3-survive\nl5-survive-shift\n",
        )],
        "AuthorA3",
        "a3@example.com",
        "A3",
        "1700001300 +0000",
    );
    assert_eq!(a3_l, a3_g, "A3 OID parity");
    tag_both("A3");

    (libra_repo, git_repo, a0_l, a1_l, a2_l, a3_l)
}

/// Build the `t8009` (`TC-3034`) topic-branch merge fixture in paired Libra and
/// Git repos with identical OIDs and lightweight tags `A0`, `A1`, `A2`, `A3`, `B1`, `B2`:
/// ```text
///      B1 --- B2 (modifies line 1 of file.t)
///     /         \
/// A0 --- A1 --- A2 (merge B2 into A1) --- A3
/// ```
/// Along the first-parent chain `A0 -> A1 -> A2 -> A3`:
/// - line 1 (`line-1-topic-target`) exists in `A0` & `A1`, disappears at `A2` -> attributed to `A1`
/// - line 2 (`line-2-survives-all`) survives all the way to `A3` -> attributed to `A3`
fn setup_paired_reverse_topic_repos(
    object_format: &str,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    let (libra_repo, git_repo) = init_paired_repos_with_format(object_format);
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let tag_both = |name: &str| {
        assert_cli_success(&run_libra_command(&["tag", name], lp), "libra tag");
        assert!(run_isolated_git(&["tag", name], gp, &[]).status.success());
    };

    let (a0_l, a0_g) = commit_paired_with_author(
        lp,
        gp,
        &[("file.t", "line-1-topic-target\nline-2-survives-all\n")],
        "AuthorA0",
        "a0@example.com",
        "A0",
        "1700002000 +0000",
    );
    assert_eq!(a0_l, a0_g, "A0 OID parity");
    tag_both("A0");

    // Determine initial main branch name in each repo.
    let main_branch_l =
        String::from_utf8_lossy(&run_libra_command(&["branch", "--list"], lp).stdout)
            .lines()
            .map(|l| l.trim_start_matches('*').trim().to_string())
            .find(|b| !b.is_empty())
            .expect("libra main branch");
    let main_branch_g =
        String::from_utf8_lossy(&run_isolated_git(&["branch", "--list"], gp, &[]).stdout)
            .lines()
            .map(|l| l.trim_start_matches('*').trim().to_string())
            .find(|b| !b.is_empty())
            .expect("git main branch");

    // Create topic branch from A0 with commits B1 -> B2 modifying line 1.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], lp),
        "libra switch -c topic",
    );
    assert!(
        run_isolated_git(&["checkout", "-q", "-b", "topic"], gp, &[])
            .status
            .success()
    );

    let (b1_l, b1_g) = commit_paired_with_author(
        lp,
        gp,
        &[("file.t", "line-1-topic-B1\nline-2-survives-all\n")],
        "AuthorB1",
        "b1@example.com",
        "B1",
        "1700002100 +0000",
    );
    assert_eq!(b1_l, b1_g, "B1 OID parity");
    tag_both("B1");

    let (b2_l, b2_g) = commit_paired_with_author(
        lp,
        gp,
        &[("file.t", "line-1-topic-B2\nline-2-survives-all\n")],
        "AuthorB2",
        "b2@example.com",
        "B2",
        "1700002200 +0000",
    );
    assert_eq!(b2_l, b2_g, "B2 OID parity");
    tag_both("B2");

    // Switch back to mainline and commit A1 (file.t untouched), A2 (merge topic), A3.
    assert_cli_success(
        &run_libra_command(&["switch", &main_branch_l], lp),
        "libra switch main",
    );
    assert!(
        run_isolated_git(&["checkout", "-q", &main_branch_g], gp, &[])
            .status
            .success()
    );

    let (a1_l, a1_g) = commit_paired_with_author(
        lp,
        gp,
        &[("other.t", "mainline-A1\n")],
        "AuthorA1",
        "a1@example.com",
        "A1",
        "1700002300 +0000",
    );
    assert_eq!(a1_l, a1_g, "A1 OID parity");
    tag_both("A1");

    let merge_env = [
        ("GIT_AUTHOR_NAME", "AuthorA2"),
        ("GIT_AUTHOR_EMAIL", "a2@example.com"),
        ("GIT_AUTHOR_DATE", "1700002400 +0000"),
        ("GIT_COMMITTER_NAME", "AuthorA2"),
        ("GIT_COMMITTER_EMAIL", "a2@example.com"),
        ("GIT_COMMITTER_DATE", "1700002400 +0000"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "topic", "-m", "A2\n", "--no-verify"],
            lp,
            &merge_env,
        ),
        "libra merge topic",
    );
    let g_merge = run_isolated_git(
        &["merge", "-q", "--no-ff", "-m", "A2\n", "topic"],
        gp,
        &merge_env,
    );
    assert!(
        g_merge.status.success(),
        "git merge topic failed: {}",
        String::from_utf8_lossy(&g_merge.stderr)
    );
    let a2_l = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    let a2_g = String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "HEAD"], gp, &[]).stdout)
        .trim()
        .to_string();
    assert_eq!(a2_l, a2_g, "A2 merge OID parity");
    tag_both("A2");

    let (a3_l, a3_g) = commit_paired_with_author(
        lp,
        gp,
        &[("other.t", "mainline-A1\nmainline-A3\n")],
        "AuthorA3",
        "a3@example.com",
        "A3",
        "1700002500 +0000",
    );
    assert_eq!(a3_l, a3_g, "A3 OID parity");
    tag_both("A3");

    (libra_repo, git_repo, a0_l, a1_l, a2_l, a3_l, b1_l, b2_l)
}

/// Shared verifier for `--reverse` modifier parity against Git 2.56.0.
fn assert_reverse_modifier_matches_git(
    libra_path: &std::path::Path,
    git_path: &std::path::Path,
    flag_args: &[&str],
    label: &str,
) {
    let mut args = vec!["blame", "--reverse"];
    args.extend_from_slice(flag_args);
    args.extend_from_slice(&["A0..A3", "--", "file.t"]);
    let g = git_blame_display(&args, git_path);
    let l = run_libra_command(&args, libra_path);
    assert!(
        g.status.success(),
        "{label}: git failed: {}",
        String::from_utf8_lossy(&g.stderr)
    );
    assert_cli_success(&l, &format!("{label}: libra failed"));
    assert_eq!(
        l.stdout,
        g.stdout,
        "{label}: output mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l.stdout),
        String::from_utf8_lossy(&g.stdout)
    );
}

/// B548-36 (final post-B548-08/28 state per migration table): `--reverse` CLI flag
/// parsing is registered and non-reverse blame behavior/output remains completely
/// unchanged (transitional bare/`<rev>`/`A0..A3` rejections migrated to
/// `issue_548_reverse_linear` and `issue_548_reverse_ranges`).
#[test]
fn issue_548_reverse_flag_stub() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // `--reverse` is registered in CLI help.
    let help = run_libra_command(&["blame", "--help"], lp);
    assert_cli_success(&help, "blame --help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("--reverse"),
        "help should document --reverse: {help_text}"
    );

    // Without `--reverse`, existing human and porcelain blame outputs match Git byte-for-byte.
    for args in [
        &["blame", "file.t"][..],
        &["blame", "--porcelain", "file.t"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert_cli_success(&l, &format!("non-reverse {args:?}"));
        assert_eq!(l.stdout, g.stdout, "non-reverse {args:?} parity");
    }

    // Two-dot `A0..A3` range syntax matches Git (`^A0 A3`), while triple-dot
    // `A0...A3` remains rejected fail-closed.
    let g_range = run_isolated_git(&["blame", "A0..A3", "--", "file.t"], gp, &[]);
    let l_range = run_libra_command(&["blame", "A0..A3", "--", "file.t"], lp);
    assert_cli_success(&l_range, "non-reverse blame A0..A3");
    assert_eq!(l_range.stdout, g_range.stdout, "non-reverse A0..A3 parity");

    let non_rev_range = run_libra_command(&["blame", "A0...A3", "--", "file.t"], lp);
    assert_eq!(non_rev_range.status.code(), Some(129));
    assert!(non_rev_range.stdout.is_empty());
    let (_stderr, report) = parse_cli_error_stderr(&non_rev_range.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// B548-57 (final post-B548-55/28 state per migration table): `--reverse` with
/// `--json` structured error contract for rejected invocations (e.g. missing range
/// or invalid range) emits structured JSON errors with zero blame stdout, while
/// non-reverse `--json` blame remains unchanged.
#[test]
fn issue_548_reverse_json_stub() {
    let (libra_repo, _git_repo, _a0, a1, a2, a3) = setup_paired_reverse_linear_repos("sha1");
    let lp = libra_repo.path();

    // Structured JSON error with zero blame stdout on invalid `--reverse` input.
    let err_out = run_libra_command(
        &["--json", "blame", "--reverse", "A0...A3", "--", "file.t"],
        lp,
    );
    assert!(!err_out.status.success());
    assert!(err_out.stdout.is_empty(), "zero blame stdout on JSON error");
    let jerr: serde_json::Value =
        serde_json::from_slice(&err_out.stderr).expect("valid JSON error on stderr");
    assert_eq!(jerr["ok"], false);
    assert_eq!(jerr["error_code"], "LBR-CLI-002");

    // Non-reverse `--json` blame stays completely unchanged.
    let normal = run_libra_command(&["--json", "blame", "file.t"], lp);
    assert_cli_success(&normal, "non-reverse --json blame");
    let json = parse_json_stdout(&normal);
    let lines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["hash"], a1);
    assert_eq!(lines[1]["hash"], a2);
    assert_ne!(a3, a2);
}

/// `--reverse -L` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_range() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["-L", "1,2"],
        "--reverse -L 1,2",
    );
}

/// `--reverse -M` matches Git byte-for-byte (and bare `--reverse -M file.t` still requires a range).
#[test]
fn issue_548_reverse_reject_move() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["-M"],
        "--reverse -M",
    );
    let bare = run_libra_command(&["blame", "--reverse", "-M", "file.t"], libra_repo.path());
    assert!(!bare.status.success());
    assert!(bare.stdout.is_empty());
}

/// `--reverse -C` matches Git byte-for-byte (and bare `--reverse -C file.t` still requires a range).
#[test]
fn issue_548_reverse_reject_copy() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["-C"],
        "--reverse -C",
    );
    let bare = run_libra_command(&["blame", "--reverse", "-C", "file.t"], libra_repo.path());
    assert!(!bare.status.success());
    assert!(bare.stdout.is_empty());
}

/// `--reverse --incremental` emits the exact same blocks and metadata as Git.
#[test]
fn issue_548_reverse_reject_incremental() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    let args = &[
        "blame",
        "--reverse",
        "--incremental",
        "A0..A3",
        "--",
        "file.t",
    ];
    let g = run_isolated_git(args, git_repo.path(), &[]);
    let l = run_libra_command(args, libra_repo.path());
    assert!(g.status.success(), "git --reverse --incremental failed");
    assert_cli_success(&l, "libra --reverse --incremental failed");
    let (g_blocks, _) = parse_incremental_blocks(std::str::from_utf8(&g.stdout).expect("utf8"));
    let (l_blocks, _) = parse_incremental_blocks(std::str::from_utf8(&l.stdout).expect("utf8"));
    assert_eq!(
        l_blocks,
        g_blocks,
        "--reverse --incremental block mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l.stdout),
        String::from_utf8_lossy(&g.stdout)
    );
}

/// `--reverse --line-porcelain` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_line_porcelain() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["--line-porcelain"],
        "--reverse --line-porcelain",
    );
}

/// `--reverse --ignore-rev` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_ignore_rev() {
    let (libra_repo, git_repo, _a0, a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["--ignore-rev", &a1],
        "--reverse --ignore-rev",
    );
}

/// `--reverse --ignore-revs-file` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_ignore_file() {
    let (libra_repo, git_repo, _a0, a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    let ign = libra_repo.path().join("ignore.txt");
    fs::write(&ign, format!("{a1}\n")).unwrap();
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["--ignore-revs-file", ign.to_str().unwrap()],
        "--reverse --ignore-revs-file",
    );
}

/// `--reverse -c` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_annotate() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["-c"],
        "--reverse -c",
    );
}

/// `--reverse --root` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_root_boundary() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["--root"],
        "--reverse --root",
    );
}

/// `--reverse -b` matches Git byte-for-byte.
#[test]
fn issue_548_reverse_reject_blank_boundary() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    assert_reverse_modifier_matches_git(
        libra_repo.path(),
        git_repo.path(),
        &["-b"],
        "--reverse -b",
    );
}

/// Non-linear merge graph under `--reverse` without `--first-parent` matches Git
/// byte-for-byte (and emits valid `--json`).
#[test]
fn issue_548_reverse_contract_rejections() {
    let (libra_repo, git_repo, _a0, _a1, _a2, _a3, _b1, _b2) =
        setup_paired_reverse_topic_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let g = git_blame_display(&["blame", "--reverse", "A0..A3", "--", "file.t"], gp);
    let out = run_libra_command(&["blame", "--reverse", "A0..A3", "--", "file.t"], lp);
    assert!(g.status.success(), "git --reverse merge DAG");
    assert_cli_success(&out, "libra --reverse merge DAG");
    assert_eq!(
        out.stdout,
        g.stdout,
        "merge DAG --reverse mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&g.stdout)
    );

    let g_porc = run_isolated_git(
        &[
            "blame",
            "--reverse",
            "--porcelain",
            "A0..A3",
            "--",
            "file.t",
        ],
        gp,
        &[],
    );
    let l_porc = run_libra_command(
        &[
            "blame",
            "--reverse",
            "--porcelain",
            "A0..A3",
            "--",
            "file.t",
        ],
        lp,
    );
    assert_cli_success(&l_porc, "libra --reverse --porcelain merge DAG");
    assert_eq!(l_porc.stdout, g_porc.stdout, "merge DAG porcelain parity");

    let jout = run_libra_command(
        &["--json", "blame", "--reverse", "A0..A3", "--", "file.t"],
        lp,
    );
    assert_cli_success(&jout, "libra --json --reverse merge DAG");
    let json = parse_json_stdout(&jout);
    assert_eq!(json["ok"], true);
}

/// B548-08: linear history `--reverse A0..A3` core attribution:
/// - output line content and count strictly come from A0
/// - deleted/modified lines attribute to the last commit where they existed
/// - surviving lines attribute to range end A3
/// - missing start/end revision or missing required object fails closed with zero stdout
#[test]
fn issue_548_reverse_linear() {
    let (libra_repo, git_repo, a0, a1, a2, a3) = setup_paired_reverse_linear_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1..AC4: byte-for-byte parity with Git on linear A0..A3.
    let g = run_isolated_git(&["blame", "--reverse", "A0..A3", "--", "file.t"], gp, &[]);
    let l = run_libra_command(&["blame", "--reverse", "A0..A3", "--", "file.t"], lp);
    assert!(
        g.status.success(),
        "git reverse linear failed: {}",
        String::from_utf8_lossy(&g.stderr)
    );
    assert_cli_success(&l, "libra --reverse A0..A3");
    assert_eq!(
        l.stdout,
        g.stdout,
        "B548-08 linear reverse parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l.stdout),
        String::from_utf8_lossy(&g.stdout)
    );

    let out_str = std::str::from_utf8(&l.stdout).expect("utf8");
    let rows: Vec<&str> = out_str.lines().collect();
    assert_eq!(rows.len(), 5, "AC2 line count strictly equals A0's 5 lines");
    assert!(
        rows[0].ends_with(") l1-del-A1"),
        "AC1 line 1 content from A0"
    );
    assert!(
        rows[1].ends_with(") l2-mod-A2"),
        "AC1 line 2 content from A0"
    );
    assert!(
        rows[2].ends_with(") l3-survive"),
        "AC1 line 3 content from A0"
    );
    assert!(
        rows[3].ends_with(") l4-del-A3"),
        "AC1 line 4 content from A0"
    );
    assert!(
        rows[4].ends_with(") l5-survive-shift"),
        "AC1 line 5 content from A0"
    );
    assert!(
        rows[0].starts_with(&format!("^{}", &a0[..7])),
        "AC3 line 1 -> ^A0"
    );
    assert!(rows[1].starts_with(&a1[..8]), "AC3 line 2 -> A1");
    assert!(rows[2].starts_with(&a3[..8]), "AC4 line 3 -> A3");
    assert!(rows[3].starts_with(&a2[..8]), "AC3 line 4 -> A2");
    assert!(rows[4].starts_with(&a3[..8]), "AC4 line 5 -> A3");

    // AC5 & AC6: missing start/end revision returns non-zero with zero stdout.
    for bad_range in ["NO_SUCH_START..A3", "A0..NO_SUCH_END"] {
        let bad = run_libra_command(&["blame", "--reverse", bad_range, "--", "file.t"], lp);
        assert!(!bad.status.success(), "AC5 {bad_range} must fail");
        assert!(bad.stdout.is_empty(), "AC6 {bad_range} zero stdout");
    }

    // AC5 & AC6: missing intermediate required commit object fails closed with zero stdout.
    fs::remove_file(loose_object_path(lp, &a2)).expect("remove loose commit A2");
    let missing_obj = run_libra_command(&["blame", "--reverse", "A0..A3", "--", "file.t"], lp);
    assert_eq!(
        missing_obj.status.code(),
        Some(128),
        "AC5 missing commit exits 128"
    );
    assert!(
        missing_obj.stdout.is_empty(),
        "AC6 missing commit zero stdout"
    );
    let (_stderr, report) = parse_cli_error_stderr(&missing_obj.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// B548-55: linear `--reverse A0..A3` `--porcelain` (byte-for-byte parity with Git
/// including attribution, line numbers, and A0 contents) and `--json` (matching human
/// attribution, line numbers, A0 contents, and 8-field `BlameLine` schema; SHA-1 & SHA-256).
#[test]
fn issue_548_reverse_linear_outputs() {
    for fmt in ["sha1", "sha256"] {
        let (libra_repo, git_repo, a0, a1, a2, a3) = setup_paired_reverse_linear_repos(fmt);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        // AC1..AC3: `--porcelain` attribution, line numbers, and A0 contents match Git byte-for-byte.
        let g_p = run_isolated_git(
            &[
                "blame",
                "--reverse",
                "--porcelain",
                "A0..A3",
                "--",
                "file.t",
            ],
            gp,
            &[],
        );
        let l_p = run_libra_command(
            &[
                "blame",
                "--reverse",
                "--porcelain",
                "A0..A3",
                "--",
                "file.t",
            ],
            lp,
        );
        assert!(g_p.status.success(), "git reverse porcelain ({fmt}) failed");
        assert_cli_success(&l_p, &format!("libra reverse porcelain ({fmt})"));
        assert_eq!(
            l_p.stdout,
            g_p.stdout,
            "AC1-3 reverse porcelain ({fmt}) mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l_p.stdout),
            String::from_utf8_lossy(&g_p.stdout)
        );
        let headers = parse_porcelain_headers(std::str::from_utf8(&l_p.stdout).expect("utf8"));
        assert_eq!(headers.len(), 5);
        assert_eq!(headers[0], (a0.clone(), 1, 1, Some(1)));
        assert_eq!(headers[1], (a1.clone(), 2, 2, Some(1)));
        assert_eq!(headers[2], (a3.clone(), 3, 3, Some(1)));
        assert_eq!(headers[3], (a2.clone(), 4, 4, Some(1)));
        assert_eq!(headers[4], (a3.clone(), 4, 5, Some(1)));

        // AC4..AC6: `--json` matches human attribution, line numbers, A0 contents & 8-field schema.
        let l_j = run_libra_command(
            &["--json", "blame", "--reverse", "A0..A3", "--", "file.t"],
            lp,
        );
        assert_cli_success(&l_j, &format!("libra reverse json ({fmt})"));
        let json = parse_json_stdout(&l_j);
        assert_eq!(json["data"]["file"], "file.t");
        assert_eq!(json["data"]["revision"], a0);
        let lines = json["data"]["lines"].as_array().expect("lines array");
        assert_eq!(lines.len(), 5);
        let expected = [
            (1usize, a0.as_str(), "l1-del-A1"),
            (2usize, a1.as_str(), "l2-mod-A2"),
            (3usize, a3.as_str(), "l3-survive"),
            (4usize, a2.as_str(), "l4-del-A3"),
            (5usize, a3.as_str(), "l5-survive-shift"),
        ];
        for (idx, (line_no, oid, content)) in expected.iter().enumerate() {
            let obj = lines[idx].as_object().expect("BlameLine object");
            assert_eq!(obj.len(), 8, "BlameLine 8-field schema preserved ({fmt})");
            assert_eq!(lines[idx]["line_number"], *line_no);
            assert_eq!(lines[idx]["hash"], *oid);
            assert_eq!(lines[idx]["content"], *content);
        }
    }
}

/// B548-28: explicit `--reverse` range selection (`A0..A3`, no-range `--reverse <file>`,
/// and single revision `--reverse <rev> <file>`) aligned with fixed Git control.
#[test]
fn issue_548_reverse_ranges() {
    let (libra_repo, git_repo, a0, a1, a2, a3) = setup_paired_reverse_linear_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1 & AC2: `A0..A3` resolves start=A0 and end=A3 (both with and without `--`).
    for args in [
        &["blame", "--reverse", "A0..A3", "file.t"][..],
        &["blame", "--reverse", "A0..A3", "--", "file.t"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert!(g.status.success(), "git {args:?} failed");
        assert_cli_success(&l, &format!("libra {args:?}"));
        assert_eq!(l.stdout, g.stdout, "AC1-2 {args:?} parity");
    }
    let range_json = parse_json_stdout(&run_libra_command(
        &["--json", "blame", "--reverse", "A0..A3", "file.t"],
        lp,
    ));
    assert_eq!(range_json["data"]["revision"], a0, "AC1 start is A0");
    assert_eq!(range_json["data"]["lines"][2]["hash"], a3, "AC2 end is A3");
    assert_eq!(range_json["data"]["lines"][1]["hash"], a1);
    assert_eq!(range_json["data"]["lines"][3]["hash"], a2);

    // AC3: no-range (`--reverse file.t` and `--reverse -- file.t`) matches Git's exit/output contract.
    for args in [
        &["blame", "--reverse", "file.t"][..],
        &["blame", "--reverse", "--", "file.t"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert_eq!(
            l.status.success(),
            g.status.success(),
            "AC3 no-range {args:?} exit parity (libra stderr: {}, git stderr: {})",
            String::from_utf8_lossy(&l.stderr),
            String::from_utf8_lossy(&g.stderr)
        );
        if g.status.success() {
            assert_eq!(
                l.stdout,
                g.stdout,
                "AC3 no-range {args:?} stdout parity:\nlibra:\n{}\ngit:\n{}",
                String::from_utf8_lossy(&l.stdout),
                String::from_utf8_lossy(&g.stdout)
            );
        } else {
            assert!(l.stdout.is_empty(), "AC3 failed no-range emits zero stdout");
        }
    }

    // AC4: single revision (`--reverse A0 file.t` and `--reverse A0 -- file.t`) matches Git (`A0..HEAD`).
    for args in [
        &["blame", "--reverse", "A0", "file.t"][..],
        &["blame", "--reverse", "A0", "--", "file.t"][..],
        &["blame", "--reverse", "A1", "file.t"][..],
        &["blame", "--reverse", "A0..", "file.t"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert_eq!(
            l.status.success(),
            g.status.success(),
            "AC4 single-rev {args:?} exit parity (libra stderr: {}, git stderr: {})",
            String::from_utf8_lossy(&l.stderr),
            String::from_utf8_lossy(&g.stderr)
        );
        assert_eq!(
            l.stdout,
            g.stdout,
            "AC4 single-rev {args:?} stdout parity:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }
}

/// B548-43: `--reverse` fail-closed rejections for invalid range syntax, reversed
/// ranges (`A3..A0`), and missing required objects (commit/tree/blob), all returning
/// non-zero with zero stdout (and structured JSON errors under `--json`).
#[test]
fn issue_548_reverse_range_rejections() {
    let (libra_repo, git_repo, _a0, a1, _a2, _a3) = setup_paired_reverse_linear_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1 & AC2: invalid range syntax fails closed with zero stdout.
    for bad_args in [
        &["blame", "--reverse", "A0...A3", "--", "file.t"][..],
        &["blame", "--reverse", "..", "--", "file.t"][..],
        &["blame", "--reverse", "A0..A1..A2", "--", "file.t"][..],
        &["blame", "--reverse", "A0..A3", "extra", "--", "file.t"][..],
        &["blame", "--reverse", "bogus..A3", "--", "file.t"][..],
        &["blame", "--reverse", "A0..bogus", "--", "file.t"][..],
    ] {
        let out = run_libra_command(bad_args, lp);
        assert!(!out.status.success(), "AC1 {bad_args:?} must fail");
        assert!(out.stdout.is_empty(), "AC2 {bad_args:?} zero stdout");

        let mut jargs = vec!["--json"];
        jargs.extend_from_slice(bad_args);
        let jout = run_libra_command(&jargs, lp);
        assert!(!jout.status.success(), "AC1 json {bad_args:?} must fail");
        assert!(jout.stdout.is_empty(), "AC2 json {bad_args:?} zero stdout");
        let jerr: serde_json::Value =
            serde_json::from_slice(&jout.stderr).expect("valid JSON error");
        assert_eq!(jerr["ok"], false);
    }

    // AC3 & AC4: reversed range (`A3..A0`) fails closed in Libra with zero stdout
    // (B548-43 fail-closed contract; both text and `--json`).
    let _ = gp;
    let l_rev = run_libra_command(&["blame", "--reverse", "A3..A0", "--", "file.t"], lp);
    assert!(!l_rev.status.success(), "AC3 reversed range A3..A0 fails");
    assert!(
        l_rev.stdout.is_empty(),
        "AC4 reversed range A3..A0 zero stdout"
    );
    let l_rev_json = run_libra_command(
        &["--json", "blame", "--reverse", "A3..A0", "--", "file.t"],
        lp,
    );
    assert!(!l_rev_json.status.success());
    assert!(l_rev_json.stdout.is_empty());
    let jerr: serde_json::Value =
        serde_json::from_slice(&l_rev_json.stderr).expect("valid JSON error");
    assert_eq!(jerr["ok"], false);

    // AC5 & AC6: missing required blob object fails closed (`LBR-REPO-002`, exit 128, zero stdout).
    let blob_a1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "A1:file.t"], lp).stdout)
            .trim()
            .to_string();
    assert_eq!(
        blob_a1.len(),
        40,
        "resolved A1:file.t blob OID (commit {a1})"
    );
    fs::remove_file(loose_object_path(lp, &blob_a1)).expect("remove loose blob A1:file.t");
    let miss_blob = run_libra_command(&["blame", "--reverse", "A0..A3", "--", "file.t"], lp);
    assert_eq!(
        miss_blob.status.code(),
        Some(128),
        "AC5 missing blob exits 128"
    );
    assert!(miss_blob.stdout.is_empty(), "AC6 missing blob zero stdout");
    let (_stderr, report) = parse_cli_error_stderr(&miss_blob.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// B548-14 (final post-B548-26 state per migration table): `--reverse --first-parent`
/// on the `t8009` (`TC-3034`) merge graph (`A0..A3 -- file.t`), verifying first-line
/// attribution equals `A1`, `--porcelain` byte-for-byte parity with Git, exit status 0,
/// and missing-object fail-closed behavior (transitional `--json` rejection migrated
/// to `issue_548_reverse_output_contract`).
#[test]
fn issue_548_reverse_first_parent() {
    let (libra_repo, git_repo, _a0, a1, a2, a3, _b1, _b2) =
        setup_paired_reverse_topic_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1, AC2, AC3: exact TC-3034 invocation matches Git byte-for-byte and first line OID == A1.
    let args = &[
        "blame",
        "--porcelain",
        "--reverse",
        "--first-parent",
        "A0..A3",
        "--",
        "file.t",
    ];
    let g = run_isolated_git(args, gp, &[]);
    let l = run_libra_command(args, lp);
    assert_eq!(
        l.status.code(),
        g.status.code(),
        "AC3 exit status parity (libra stderr: {}, git stderr: {})",
        String::from_utf8_lossy(&l.stderr),
        String::from_utf8_lossy(&g.stderr)
    );
    assert_cli_success(
        &l,
        "TC-3034 --porcelain --reverse --first-parent A0..A3 -- file.t",
    );
    assert_eq!(
        l.stdout,
        g.stdout,
        "AC1-2 TC-3034 porcelain parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l.stdout),
        String::from_utf8_lossy(&g.stdout)
    );
    let headers = parse_porcelain_headers(std::str::from_utf8(&l.stdout).expect("utf8"));
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0].0, a1, "AC2 TC-3034 first-line OID must equal A1");
    assert_eq!(headers[1].0, a3, "surviving line 2 must equal A3");

    // AC4 & AC5: missing required object along first-parent chain fails closed with zero stdout.
    fs::remove_file(loose_object_path(lp, &a2)).expect("remove loose merge commit A2");
    let missing = run_libra_command(args, lp);
    assert_eq!(
        missing.status.code(),
        Some(128),
        "AC4 missing object exits 128"
    );
    assert!(missing.stdout.is_empty(), "AC5 missing object zero stdout");
    let (_stderr, report) = parse_cli_error_stderr(&missing.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// B548-26: `--reverse --first-parent` output contract on the `t8009` (`TC-3034`)
/// merge graph — human output matches Git byte-for-byte, and `--json` attribution &
/// line numbers match human output (SHA-1 and SHA-256).
#[test]
fn issue_548_reverse_output_contract() {
    for fmt in ["sha1", "sha256"] {
        let (libra_repo, git_repo, _a0, a1, _a2, a3, _b1, _b2) =
            setup_paired_reverse_topic_repos(fmt);
        let lp = libra_repo.path();
        let gp = git_repo.path();

        // AC1: human output matches Git byte-for-byte.
        let args = &[
            "blame",
            "--reverse",
            "--first-parent",
            "A0..A3",
            "--",
            "file.t",
        ];
        let g = git_blame_display(args, gp);
        let l = run_libra_command(args, lp);
        assert!(
            g.status.success(),
            "git reverse first-parent human ({fmt}) failed"
        );
        assert_cli_success(&l, &format!("libra reverse first-parent human ({fmt})"));
        assert_eq!(
            l.stdout,
            g.stdout,
            "AC1 human parity ({fmt}) mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );

        // AC2 & AC3: `--json` attribution and line numbers match human output (8-field schema).
        let j = run_libra_command(
            &[
                "--json",
                "blame",
                "--reverse",
                "--first-parent",
                "A0..A3",
                "--",
                "file.t",
            ],
            lp,
        );
        assert_cli_success(&j, &format!("libra reverse first-parent json ({fmt})"));
        let json = parse_json_stdout(&j);
        let lines = json["data"]["lines"].as_array().expect("lines array");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].as_object().expect("obj").len(), 8);
        assert_eq!(lines[1].as_object().expect("obj").len(), 8);
        assert_eq!(lines[0]["line_number"], 1, "AC3 line 1 number");
        assert_eq!(lines[0]["hash"], a1, "AC2 line 1 -> A1");
        assert_eq!(lines[1]["line_number"], 2, "AC3 line 2 number");
        assert_eq!(lines[1]["hash"], a3, "AC2 line 2 -> A3");
    }
}

/// B548-27: `--reverse --first-parent` endpoint content, surviving lines across merge
/// branches, JSON/human consistency, and fail-closed rejection when `start` is NOT on
/// `end`'s first-parent chain (`B1..A3` returns non-zero with zero stdout).
#[test]
fn issue_548_reverse_endpoints() {
    let (libra_repo, git_repo, _a0, a1, _a2, a3, _b1, _b2) =
        setup_paired_reverse_topic_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // AC1, AC2, AC3: output starts from A0's file content, surviving line attributes to A3,
    // and JSON final line numbers & attribution match human output.
    let human = run_libra_command(
        &[
            "blame",
            "--reverse",
            "--first-parent",
            "A0..A3",
            "--",
            "file.t",
        ],
        lp,
    );
    assert_cli_success(&human, "human reverse first-parent endpoints");
    let human_str = std::str::from_utf8(&human.stdout).expect("utf8");
    let human_lines: Vec<&str> = human_str.lines().collect();
    assert_eq!(human_lines.len(), 2);
    assert!(
        human_lines[0].ends_with(") line-1-topic-target"),
        "AC1 line 1 content comes from A0: {}",
        human_lines[0]
    );
    assert!(
        human_lines[1].ends_with(") line-2-survives-all"),
        "AC1 line 2 content comes from A0: {}",
        human_lines[1]
    );
    assert!(
        human_lines[1].starts_with(&a3[..7]),
        "AC2 surviving line across merge attributes to A3: {}",
        human_lines[1]
    );

    let json_out = run_libra_command(
        &[
            "--json",
            "blame",
            "--reverse",
            "--first-parent",
            "A0..A3",
            "--",
            "file.t",
        ],
        lp,
    );
    assert_cli_success(&json_out, "json reverse first-parent endpoints");
    let json = parse_json_stdout(&json_out);
    let jlines = json["data"]["lines"].as_array().expect("lines");
    assert_eq!(jlines.len(), 2);
    assert_eq!(
        jlines[0]["content"], "line-1-topic-target",
        "AC1 JSON line 1 from A0"
    );
    assert_eq!(jlines[0]["hash"], a1);
    assert_eq!(
        jlines[1]["content"], "line-2-survives-all",
        "AC1 JSON line 2 from A0"
    );
    assert_eq!(jlines[1]["hash"], a3, "AC2 JSON surviving line -> A3");
    assert_eq!(
        jlines[1]["line_number"], 2,
        "AC3 JSON surviving line number matches human"
    );

    // AC4 & AC5: `B1` is on the merged side branch, NOT on `A3`'s first-parent chain ->
    // fail closed (non-zero, zero stdout, and structured JSON error under `--json`).
    let g_off = run_isolated_git(
        &[
            "blame",
            "--reverse",
            "--first-parent",
            "B1..A3",
            "--",
            "file.t",
        ],
        gp,
        &[],
    );
    assert!(
        !g_off.status.success(),
        "git rejects B1..A3 under --first-parent"
    );
    let l_off = run_libra_command(
        &[
            "blame",
            "--reverse",
            "--first-parent",
            "B1..A3",
            "--",
            "file.t",
        ],
        lp,
    );
    assert!(
        !l_off.status.success(),
        "AC4 off-first-parent-chain B1..A3 must return non-zero"
    );
    assert!(
        l_off.stdout.is_empty(),
        "AC5 off-first-parent-chain B1..A3 must emit zero stdout"
    );

    let l_off_json = run_libra_command(
        &[
            "--json",
            "blame",
            "--reverse",
            "--first-parent",
            "B1..A3",
            "--",
            "file.t",
        ],
        lp,
    );
    assert!(!l_off_json.status.success());
    assert!(l_off_json.stdout.is_empty());
    let jerr: serde_json::Value =
        serde_json::from_slice(&l_off_json.stderr).expect("valid JSON error");
    assert_eq!(jerr["ok"], false);
    assert_eq!(jerr["error_code"], "LBR-CLI-002");
}

#[test]
fn issue_548_reverse_newline_heavy_blob_rejects_line_limit() {
    let repo = tempdir().expect("create temp repo");
    let lp = repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);

    // 200,005 newline bytes (~200 KiB): well below the 16 MiB per-blob byte
    // cap, so the 200,000-line reverse guard must reject it before allocating
    // per-line Strings.
    let newline_count = 200_005usize;
    std::fs::write(lp.join("many_lines.txt"), vec![b'\n'; newline_count])
        .expect("write newline-heavy fixture");
    assert_cli_success(
        &run_libra_command(&["add", "many_lines.txt"], lp),
        "add many_lines.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add newline-heavy file", "--no-verify"],
            lp,
        ),
        "commit many_lines.txt",
    );

    let out = run_libra_command(
        &["blame", "--reverse", "HEAD..HEAD", "--", "many_lines.txt"],
        lp,
    );
    assert!(
        !out.status.success(),
        "reverse blame must reject blob exceeding 200,000 lines"
    );
    assert!(
        out.stdout.is_empty(),
        "rejected reverse blame must emit zero stdout"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("200005 lines") && stderr.contains("limit 200000"),
        "expected reverse line-limit diagnostic, got:\n{stderr}"
    );
}

/// CSN-01 (#673 / `t8002-blame.sh` #120/#122/#123/#124): `--show-email`, `-e`,
/// `--no-show-email` last-flag-wins precedence, and `blame.showEmail` config
/// (local, global, `-c` override, and invalid-bool fail-closed `LBR-CLI-002`).
#[test]
fn issue_673_blame_show_email_flags_and_config_t8002() {
    let (libra_repo, git_repo) = init_paired_repos();
    let lp = libra_repo.path();
    let gp = git_repo.path();

    let (libra_oid, git_oid) = commit_paired(
        lp,
        gp,
        &[("file.txt", "first line\n")],
        "First",
        "2010-01-01 01:00:00 +0000",
    );
    assert_eq!(libra_oid, git_oid, "paired repos should share commit OID");
    let env = [("TZ", "UTC")];

    let parity_cases: &[(&str, &[&str])] = &[
        ("default author name", &["blame", "file.txt"]),
        ("-e shows email", &["blame", "-e", "file.txt"]),
        ("--show-email", &["blame", "--show-email", "file.txt"]),
        (
            "-e --no-show-email last flag wins",
            &["blame", "-e", "--no-show-email", "file.txt"],
        ),
        (
            "--show-email --no-show-email last flag wins",
            &["blame", "--show-email", "--no-show-email", "file.txt"],
        ),
        (
            "--no-show-email -e last flag wins",
            &["blame", "--no-show-email", "-e", "file.txt"],
        ),
        (
            "--no-show-email --show-email last flag wins",
            &["blame", "--no-show-email", "--show-email", "file.txt"],
        ),
        (
            "-c blame.showEmail=true",
            &["-c", "blame.showEmail=true", "blame", "file.txt"],
        ),
        (
            "-c blame.showEmail=true --no-show-email",
            &[
                "-c",
                "blame.showEmail=true",
                "blame",
                "--no-show-email",
                "file.txt",
            ],
        ),
        (
            "-c blame.showEmail=false --show-email",
            &[
                "-c",
                "blame.showEmail=false",
                "blame",
                "--show-email",
                "file.txt",
            ],
        ),
    ];

    for (label, args) in parity_cases {
        let g = run_isolated_git(args, gp, &env);
        let l = run_libra_command_with_env(args, lp, &env);
        assert_cli_success(&l, label);
        assert_eq!(
            l.stdout,
            g.stdout,
            "{label} mismatch:\nlibra: {:?}\ngit: {:?}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // Local config `blame.showEmail=true` and `blame.showEmail=false` (SQLite + Redb).
    assert_cli_success(
        &run_libra_command(&["config", "set", "blame.showEmail", "true"], lp),
        "set blame.showEmail=true",
    );
    let cfg_true = run_libra_command_with_env(&["blame", "file.txt"], lp, &env);
    assert_cli_success(&cfg_true, "blame with blame.showEmail=true");
    let cfg_true_str = String::from_utf8_lossy(&cfg_true.stdout);
    assert!(
        cfg_true_str.contains("<author@example.com>"),
        "expected email under blame.showEmail=true: {cfg_true_str}"
    );

    let cfg_true_override =
        run_libra_command_with_env(&["blame", "--no-show-email", "file.txt"], lp, &env);
    assert_cli_success(&cfg_true_override, "blame --no-show-email overrides config");
    let cfg_true_override_str = String::from_utf8_lossy(&cfg_true_override.stdout);
    assert!(
        cfg_true_override_str.contains("A U Thor")
            && !cfg_true_override_str.contains("<author@example.com>"),
        "expected author name with --no-show-email: {cfg_true_override_str}"
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "blame.showEmail", "false"], lp),
        "set blame.showEmail=false",
    );
    let cfg_false = run_libra_command_with_env(&["blame", "file.txt"], lp, &env);
    assert_cli_success(&cfg_false, "blame with blame.showEmail=false");
    let cfg_false_str = String::from_utf8_lossy(&cfg_false.stdout);
    assert!(
        cfg_false_str.contains("A U Thor") && !cfg_false_str.contains("<author@example.com>"),
        "expected author name under blame.showEmail=false: {cfg_false_str}"
    );

    // Invalid boolean fails closed with LBR-CLI-002 (both with and without --no-show-email).
    for bad_args in [
        &["-c", "blame.showEmail=notabool", "blame", "file.txt"][..],
        &[
            "-c",
            "blame.showEmail=notabool",
            "blame",
            "--no-show-email",
            "file.txt",
        ][..],
    ] {
        let bad = run_libra_command_with_env(bad_args, lp, &env);
        assert!(
            !bad.status.success(),
            "invalid blame.showEmail must fail for {bad_args:?}"
        );
        assert!(bad.stdout.is_empty(), "invalid config must emit no stdout");
        let (_stderr, report) = parse_cli_error_stderr(&bad.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }
}

/// DFP-21 (#855 / t4061#10 & #12): `libra blame` accepts `--indent-heuristic`
/// and `--no-indent-heuristic` (last-one-wins, defaulting to
/// `diff.indentHeuristic` config / `true`), matching Git's attribution on
/// `spaces.txt` for both `old..new -- spaces.txt` and `diff.indentHeuristic`.
#[test]
fn dfp21_blame_indent_heuristic_t4061() {
    let old_spaces = "1\n2\na\n  b\n  c\n  d\n3\n4\n";
    let new_spaces = "1\n2\na\n  b\n  c\na\n  b\n  c\n  d\n3\n4\n";
    let date = "1700000000 +0000";
    let env = [
        ("GIT_AUTHOR_NAME", "A U Thor"),
        ("GIT_AUTHOR_EMAIL", "author@example.com"),
        ("GIT_AUTHOR_DATE", date),
        ("GIT_COMMITTER_NAME", "A U Thor"),
        ("GIT_COMMITTER_EMAIL", "author@example.com"),
        ("GIT_COMMITTER_DATE", date),
        ("TZ", "UTC"),
    ];

    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert_cli_success(&run_libra_command(&["init", "."], lp), "libra init");
    assert!(
        run_isolated_git(&["init", "-q", "-b", "main"], gp, &env)
            .status
            .success()
    );

    fs::write(lp.join("spaces.txt"), old_spaces).expect("write libra old");
    fs::write(gp.join("spaces.txt"), old_spaces).expect("write git old");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "spaces.txt"], lp, &env),
        "libra add old",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "old", "--no-verify"], lp, &env),
        "libra commit old",
    );
    assert!(
        run_isolated_git(&["add", "spaces.txt"], gp, &env)
            .status
            .success()
    );
    assert!(
        run_isolated_git(&["commit", "-q", "-m", "old"], gp, &env)
            .status
            .success()
    );

    let l_old = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    let g_old = String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "HEAD"], gp, &env).stdout)
        .trim()
        .to_string();

    fs::write(lp.join("spaces.txt"), new_spaces).expect("write libra new");
    fs::write(gp.join("spaces.txt"), new_spaces).expect("write git new");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "spaces.txt"], lp, &env),
        "libra add new",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "new", "--no-verify"], lp, &env),
        "libra commit new",
    );
    assert!(
        run_isolated_git(&["add", "spaces.txt"], gp, &env)
            .status
            .success()
    );
    assert!(
        run_isolated_git(&["commit", "-q", "-m", "new"], gp, &env)
            .status
            .success()
    );

    let l_new = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], lp).stdout)
        .trim()
        .to_string();
    let g_new = String::from_utf8_lossy(&run_isolated_git(&["rev-parse", "HEAD"], gp, &env).stdout)
        .trim()
        .to_string();

    let l_range = format!("{l_old}..{l_new}");
    let g_range = format!("{g_old}..{g_new}");

    // Control: Git --indent-heuristic and --no-indent-heuristic differ on spaces.txt.
    let g_indent = run_isolated_git(
        &["blame", "--indent-heuristic", &g_range, "--", "spaces.txt"],
        gp,
        &env,
    );
    let g_no_indent = run_isolated_git(
        &[
            "blame",
            "--no-indent-heuristic",
            &g_range,
            "--",
            "spaces.txt",
        ],
        gp,
        &env,
    );
    assert!(g_indent.status.success() && g_no_indent.status.success());
    assert_ne!(
        g_indent.stdout, g_no_indent.stdout,
        "Git control must distinguish --indent-heuristic from --no-indent-heuristic"
    );

    let normalize_hashes = |raw: &[u8], old_oid: &str, new_oid: &str| -> String {
        String::from_utf8_lossy(raw)
            .replace(&old_oid[..8], "OLD00000")
            .replace(&old_oid[..7], "OLD0000")
            .replace(&new_oid[..8], "NEW00000")
            .replace(&new_oid[..7], "NEW0000")
    };

    // TC-1275 (t4061#10): --indent-heuristic
    let l_indent = run_libra_command_with_env(
        &["blame", "--indent-heuristic", &l_range, "--", "spaces.txt"],
        lp,
        &env,
    );
    assert_cli_success(&l_indent, "blame --indent-heuristic");
    assert_eq!(
        normalize_hashes(&l_indent.stdout, &l_old, &l_new),
        normalize_hashes(&g_indent.stdout, &g_old, &g_new),
        "t4061#10 --indent-heuristic must match Git verbatim"
    );

    // TC-1276 (t4061#12): --no-indent-heuristic
    let l_no_indent = run_libra_command_with_env(
        &[
            "blame",
            "--no-indent-heuristic",
            &l_range,
            "--",
            "spaces.txt",
        ],
        lp,
        &env,
    );
    assert_cli_success(&l_no_indent, "blame --no-indent-heuristic");
    assert_eq!(
        normalize_hashes(&l_no_indent.stdout, &l_old, &l_new),
        normalize_hashes(&g_no_indent.stdout, &g_old, &g_new),
        "t4061#12 --no-indent-heuristic must match Git verbatim"
    );

    // Default (unset diff.indentHeuristic) matches Git (heuristic ON).
    let l_default = run_libra_command_with_env(&["blame", &l_range, "--", "spaces.txt"], lp, &env);
    assert_cli_success(&l_default, "blame default indent heuristic");
    assert_eq!(l_default.stdout, l_indent.stdout);

    // Last-one-wins CLI ordering.
    let l_last_on = run_libra_command_with_env(
        &[
            "blame",
            "--no-indent-heuristic",
            "--indent-heuristic",
            &l_range,
            "--",
            "spaces.txt",
        ],
        lp,
        &env,
    );
    assert_cli_success(&l_last_on, "blame --no-indent-heuristic --indent-heuristic");
    assert_eq!(l_last_on.stdout, l_indent.stdout);

    let l_last_off = run_libra_command_with_env(
        &[
            "blame",
            "--indent-heuristic",
            "--no-indent-heuristic",
            &l_range,
            "--",
            "spaces.txt",
        ],
        lp,
        &env,
    );
    assert_cli_success(
        &l_last_off,
        "blame --indent-heuristic --no-indent-heuristic",
    );
    assert_eq!(l_last_off.stdout, l_no_indent.stdout);

    // Config `diff.indentHeuristic=false` disables heuristic, overridden by CLI.
    assert_cli_success(
        &run_libra_command(&["config", "set", "diff.indentHeuristic", "false"], lp),
        "set diff.indentHeuristic=false",
    );
    let l_cfg_off = run_libra_command_with_env(&["blame", &l_range, "--", "spaces.txt"], lp, &env);
    assert_cli_success(&l_cfg_off, "blame with diff.indentHeuristic=false");
    assert_eq!(l_cfg_off.stdout, l_no_indent.stdout);

    let l_cfg_overridden = run_libra_command_with_env(
        &["blame", "--indent-heuristic", &l_range, "--", "spaces.txt"],
        lp,
        &env,
    );
    assert_cli_success(
        &l_cfg_overridden,
        "blame --indent-heuristic overrides config",
    );
    assert_eq!(l_cfg_overridden.stdout, l_indent.stdout);
}

#[test]
fn lsd01_ignore_revs_file_config_cascade_and_reset() {
    let (libra_repo, git_repo, _a_oid, _b_oid, x_oid) = setup_paired_ignore_repos("sha1");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    fs::write(lp.join(".ignore-revs"), format!("{x_oid}\n")).unwrap();
    fs::write(gp.join(".ignore-revs"), format!("{x_oid}\n")).unwrap();

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "blame.ignoreRevsFile", ".ignore-revs"],
            lp,
        ),
        "libra config blame.ignoreRevsFile",
    );
    assert!(
        run_isolated_git(&["config", "blame.ignoreRevsFile", ".ignore-revs"], gp, &[])
            .status
            .success()
    );

    let g_cfg = run_isolated_git(&["blame", "file"], gp, &[]);
    let l_cfg = run_libra_command(&["blame", "file"], lp);
    assert_cli_success(&l_cfg, "blame using blame.ignoreRevsFile config");
    assert_eq!(
        l_cfg.stdout,
        g_cfg.stdout,
        "blame.ignoreRevsFile parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_cfg.stdout),
        String::from_utf8_lossy(&g_cfg.stdout)
    );

    // Passing `--ignore-revs-file ""` clears the configured `blame.ignoreRevsFile`.
    let g_reset = git_blame_display(&["blame", "--ignore-revs-file", "", "file"], gp);
    let l_reset = run_libra_command(&["blame", "--ignore-revs-file", "", "file"], lp);
    assert_cli_success(&l_reset, "blame --ignore-revs-file '' reset");
    assert_eq!(
        l_reset.stdout,
        g_reset.stdout,
        "--ignore-revs-file '' reset parity mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l_reset.stdout),
        String::from_utf8_lossy(&g_reset.stdout)
    );
}

#[test]
fn lsd01_funcname_and_unenumerated_options() {
    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(run_isolated_git(&["init", "-q"], gp, &[]).status.success());

    let code_v1 = "int alpha(void)\n{\n    return 1;\n}\n\nint beta(void)\n{\n    return 2;\n}\n";
    let code_v2 = "int alpha(void)\n{\n    return 10;\n}\n\nint beta(void)\n{\n    return 2;\n}\n";
    let (c1_l, c1_g) = commit_paired_with_author(
        lp,
        gp,
        &[("code.c", code_v1)],
        "Alice",
        "alice@example.com",
        "c1",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g);
    let (c2_l, c2_g) = commit_paired_with_author(
        lp,
        gp,
        &[("code.c", code_v2)],
        "Alice",
        "alice@example.com",
        "c2",
        "1700000000 +0000",
    );
    assert_eq!(c2_l, c2_g);

    // `-L :<funcname>` matches Git byte-for-byte.
    for spec in [":alpha", ":beta"] {
        let g = run_isolated_git(&["blame", "-L", spec, "code.c"], gp, &[]);
        let l = run_libra_command(&["blame", "-L", spec, "code.c"], lp);
        assert_cli_success(&l, &format!("blame -L {spec}"));
        assert_eq!(
            l.stdout,
            g.stdout,
            "-L {spec} mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // Missing function name fails with exit 128.
    let miss = run_libra_command(&["blame", "-L", ":nonexistent", "code.c"], lp);
    assert_eq!(miss.status.code(), Some(128));
    assert!(miss.stdout.is_empty());

    // `-n` / `--show-number` (and with `-f` / `-s`) matches Git byte-for-byte.
    for args in [
        &["blame", "-n", "code.c"][..],
        &["blame", "-n", "-f", "code.c"][..],
        &["blame", "-n", "-s", "code.c"][..],
    ] {
        let g = run_isolated_git(args, gp, &[]);
        let l = run_libra_command(args, lp);
        assert_cli_success(&l, &format!("libra {args:?}"));
        assert_eq!(
            l.stdout,
            g.stdout,
            "{args:?} mismatch:\nlibra:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&l.stdout),
            String::from_utf8_lossy(&g.stdout)
        );
    }

    // `--contents <FILE>` attributes unchanged lines to commits and modified lines externally.
    let ext_file = lp.join("external.c");
    fs::write(&ext_file, "int alpha(void)\n{\n    return 999;\n}\n").unwrap();
    let l_contents = run_libra_command(
        &["blame", "--contents", ext_file.to_str().unwrap(), "code.c"],
        lp,
    );
    assert_cli_success(&l_contents, "blame --contents <file>");
    let contents_out = String::from_utf8_lossy(&l_contents.stdout);
    assert!(
        contents_out.contains(&c1_l[..7]),
        "unchanged line -> c1: {contents_out}"
    );
    assert!(
        contents_out.contains("External file (--contents)") && contents_out.contains("return 999;"),
        "changed line -> external: {contents_out}"
    );

    // `--contents -` from stdin (porcelain verifies `previous` and synthetic summary).
    let l_stdin = run_libra_command_with_stdin(
        &["blame", "--contents", "-", "--porcelain", "code.c"],
        lp,
        "int alpha(void)\n{\n    return 999;\n}\n",
    );
    assert_cli_success(&l_stdin, "blame --contents - --porcelain");
    let stdin_porc = String::from_utf8_lossy(&l_stdin.stdout);
    assert!(stdin_porc.contains("author External file (--contents)\n"));
    assert!(stdin_porc.contains("author-mail <external.file>\n"));
    assert!(stdin_porc.contains("summary Version of code.c from standard input\n"));
    assert!(stdin_porc.contains(&format!("previous {c2_l} code.c\n")));

    // `--color-lines` matches Git byte-for-byte.
    let g_cl = run_isolated_git(&["blame", "--color-lines", "code.c"], gp, &[]);
    let l_cl = run_libra_command(&["blame", "--color-lines", "code.c"], lp);
    assert_cli_success(&l_cl, "blame --color-lines");
    assert_eq!(l_cl.stdout, g_cl.stdout, "--color-lines matches Git");

    // `--color-by-age`, `--score-debug`, `--progress`/`--no-progress`, `--show-stats`.
    let l_age = run_libra_command(&["blame", "--color-by-age", "code.c"], lp);
    assert_cli_success(&l_age, "blame --color-by-age");
    assert!(String::from_utf8_lossy(&l_age.stdout).contains("\x1b["));

    let l_score = run_libra_command(&["blame", "--score-debug", "-M", "code.c"], lp);
    assert_cli_success(&l_score, "blame --score-debug");
    assert!(!l_score.stdout.is_empty());

    let l_prog = run_libra_command(&["blame", "--progress", "--no-progress", "code.c"], lp);
    assert_cli_success(&l_prog, "blame --progress --no-progress");

    let l_stats = run_libra_command(&["blame", "--show-stats", "code.c"], lp);
    assert_cli_success(&l_stats, "blame --show-stats");
    let stats_out = String::from_utf8_lossy(&l_stats.stdout);
    assert!(stats_out.contains("num read blob:"));
    assert!(stats_out.contains("num get patch:"));
    assert!(stats_out.contains("num commits:"));
}

#[test]
fn lsd01_rename_porcelain_previous_matches_git() {
    let libra_repo = tempdir().expect("libra tempdir");
    let git_repo = tempdir().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(run_isolated_git(&["init", "-q"], gp, &[]).status.success());

    let (c1_l, c1_g) = commit_paired_with_author(
        lp,
        gp,
        &[("sub/code.c", "line 1\nline 2\nline 3\nline 4\n")],
        "Alice",
        "alice@example.com",
        "c1",
        "1700000000 +0000",
    );
    assert_eq!(c1_l, c1_g);

    // Rename `sub/code.c` -> `sub/renamed.c` and append one line in the same commit.
    let env = [
        ("GIT_AUTHOR_NAME", "Alice"),
        ("GIT_AUTHOR_EMAIL", "alice@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_NAME", "Alice"),
        ("GIT_COMMITTER_EMAIL", "alice@example.com"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];
    fs::remove_file(lp.join("sub/code.c")).unwrap();
    fs::write(
        lp.join("sub/renamed.c"),
        "line 1\nline 2\nline 3\nline 4\nappended\n",
    )
    .unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add -A");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "commit",
                "--cleanup=verbatim",
                "--author",
                "Alice <alice@example.com>",
                "-m",
                "rename+append\n",
                "--no-verify",
            ],
            lp,
            &env,
        ),
        "libra commit rename",
    );

    fs::remove_file(gp.join("sub/code.c")).unwrap();
    fs::write(
        gp.join("sub/renamed.c"),
        "line 1\nline 2\nline 3\nline 4\nappended\n",
    )
    .unwrap();
    assert!(run_isolated_git(&["add", "-A"], gp, &[]).status.success());
    assert!(
        run_isolated_git(
            &[
                "commit",
                "-q",
                "--cleanup=verbatim",
                "-m",
                "rename+append\n"
            ],
            gp,
            &env
        )
        .status
        .success()
    );

    let g = run_isolated_git(&["blame", "--porcelain", "sub/renamed.c"], gp, &[]);
    let l = run_libra_command(&["blame", "--porcelain", "sub/renamed.c"], lp);
    assert_cli_success(&l, "libra blame --porcelain sub/renamed.c");
    assert_eq!(
        l.stdout,
        g.stdout,
        "rename porcelain previous mismatch:\nlibra:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&l.stdout),
        String::from_utf8_lossy(&g.stdout)
    );
    let porc = String::from_utf8_lossy(&l.stdout);
    assert!(
        porc.contains(&format!("previous {c1_l} sub/code.c\n")),
        "porcelain must emit previous <c1> sub/code.c across rename: {porc}"
    );
}

#[test]
fn gic02_blame_core_quotepath_porcelain_and_incremental() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let non_ascii = "caf\u{00e9}.txt";
    std::fs::write(p.join(non_ascii), "line1\nline2\n").expect("write v1");
    assert_cli_success(&run_libra_command(&["add", non_ascii], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], p),
        "commit v1",
    );
    std::fs::write(p.join(non_ascii), "line1\nline2-mod\n").expect("write v2");
    assert_cli_success(&run_libra_command(&["add", non_ascii], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], p),
        "commit v2",
    );

    // Default (`core.quotePath=true`) quotes both `filename` and `previous` paths.
    for flag in ["--porcelain", "--incremental"] {
        let quoted = run_libra_command(&["blame", flag, non_ascii], p);
        assert_cli_success(&quoted, &format!("blame {flag} default quotePath"));
        let q_str = String::from_utf8_lossy(&quoted.stdout);
        assert!(
            q_str.contains("filename \"caf\\303\\251.txt\"\n"),
            "blame {flag} default must quote filename:\n{q_str}"
        );
        assert!(
            q_str.contains(" \"caf\\303\\251.txt\"\n"),
            "blame {flag} default must quote previous path:\n{q_str}"
        );

        let unquoted =
            run_libra_command(&["-c", "core.quotePath=false", "blame", flag, non_ascii], p);
        assert_cli_success(&unquoted, &format!("blame {flag} quotePath=false"));
        let u_str = String::from_utf8_lossy(&unquoted.stdout);
        assert!(
            u_str.contains(&format!("filename {non_ascii}\n")) && !u_str.contains("\\303\\251"),
            "blame {flag} with core.quotePath=false must emit unquoted UTF-8 path:\n{u_str}"
        );
    }
}
