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
            "two-dot range before --",
            &["blame", "HEAD~1..HEAD", "--", "abbrev.t"][..],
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
        let g = run_isolated_git(args, git_repo.path(), &[]);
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

    // AC7 & AC8: `cfg(windows)` staged worktree branch fail-closed contract (`DEFER-548-05`)
    // returns `CliInvalidTarget`, non-zero exit code, and emits zero stdout.
    let win_err = blame::staged_worktree_windows_fail_closed_error("horse");
    assert_eq!(
        win_err.stable_code(),
        StableErrorCode::CliInvalidTarget,
        "AC7 Windows staged branch must return CliInvalidTarget"
    );
    assert_ne!(win_err.exit_code(), 0, "AC7 Windows branch non-zero exit");
    assert!(
        win_err.to_string().contains("DEFER-548-05"),
        "AC7 Windows branch diagnostic references DEFER-548-05: {win_err}"
    );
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

    // AC5 & AC6: index stage 0 exists but worktree bytes differ (both different length
    // and identical length with different bytes).
    for (label, content) in [
        ("different length", "stage-content-modified-longer\n"),
        ("same length different bytes", "stage-CONTENT\n"),
    ] {
        fs::write(p.join("horse"), content).unwrap();
        let mismatch = run_libra_command(&["blame", "--", "horse"], p);
        assert!(
            !mismatch.status.success(),
            "AC5 worktree mismatch ({label}) must fail closed"
        );
        assert!(
            mismatch.stdout.is_empty(),
            "AC6 worktree mismatch ({label}) must emit zero stdout"
        );
        let (_stderr, report) = parse_cli_error_stderr(&mismatch.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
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

/// B548-45: staged-only targets remain fail-closed guarded for `--incremental`
/// (until B548-46/B548-59) and `--json` (until B548-41/B548-47) on BOTH SHA-1
/// and SHA-256 repos, emitting zero blame stdout, structured JSON error under
/// `--json`, and never reporting `RepoCorrupt` (`LBR-REPO-002`).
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

        // AC1, AC2, AC3: `--incremental` fails closed, zero stdout, never RepoCorrupt.
        for args in [
            &["blame", "--incremental", "--", "horse"][..],
            &["blame", "--incremental", "-C", "-C1", "--", "horse"][..],
        ] {
            let inc = run_libra_command(args, p);
            assert!(
                !inc.status.success(),
                "AC1 {object_format} {args:?} must fail closed"
            );
            assert!(
                inc.stdout.is_empty(),
                "AC2 {object_format} {args:?} must emit zero stdout, got: {}",
                String::from_utf8_lossy(&inc.stdout)
            );
            let (_stderr, report) = parse_cli_error_stderr(&inc.stderr);
            assert_eq!(
                report.error_code, "LBR-CLI-002",
                "AC3 {object_format} {args:?} must not report RepoCorrupt"
            );
        }

        // AC4, AC5, AC6: `--json` emits structured JSON error, zero blame stdout, never RepoCorrupt.
        for args in [
            &["--json", "blame", "--", "horse"][..],
            &["--json", "blame", "-C", "-C1", "--", "horse"][..],
        ] {
            let json_out = run_libra_command(args, p);
            assert!(
                !json_out.status.success(),
                "AC4 {object_format} {args:?} must fail closed"
            );
            assert!(
                json_out.stdout.is_empty(),
                "AC5 {object_format} {args:?} must emit zero blame stdout, got: {}",
                String::from_utf8_lossy(&json_out.stdout)
            );
            let err_json: serde_json::Value = serde_json::from_slice(&json_out.stderr)
                .unwrap_or_else(|e| {
                    panic!(
                        "AC4 {object_format} {args:?} stderr must be valid JSON ({e}): {}",
                        String::from_utf8_lossy(&json_out.stderr)
                    )
                });
            assert_eq!(err_json["ok"], false, "AC4 structured error ok=false");
            assert_eq!(
                err_json["error_code"], "LBR-CLI-002",
                "AC6 {object_format} {args:?} must not report RepoCorrupt"
            );
            assert_ne!(err_json["error_code"], "LBR-REPO-002");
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
