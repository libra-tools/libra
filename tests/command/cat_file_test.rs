//! Tests for the `cat-file` command, verifying object type, size, content
//! display, existence checks, AI object inspection, and structured-error
//! envelopes.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Fixture conventions: each test uses `init_temp_repo()` to spawn a
//! fresh `libra init --vault false` repo in a tempdir, optionally calls
//! `configure_user_identity()` and `create_commit()` to lay down a known
//! object graph, and runs `libra cat-file ...` through `Command`. The
//! tests cross-reference object hashes by parsing the human-readable
//! output (`tree <hash>`, tree entries `mode blob <hash>\t<name>`); these
//! parsers must therefore stay in sync with the cat-file pretty-printer.

use std::{
    io::{Read, Write},
    process::Command,
};

use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::object::types::ObjectType,
};

use super::{
    assert_cli_success, create_committed_repo_via_cli, fixture_cache, loose_object_path,
    parse_cli_error_stderr, parse_json_stdout, run_libra_command, run_libra_command_with_env,
    run_libra_command_with_stdin_and_env,
};

/// Spawn `libra init --vault false` in a tempdir and return the `TempDir` (kept
/// alive by the caller for RAII cleanup).
fn init_temp_repo() -> tempfile::TempDir {
    let temp_dir = tempfile::tempdir().expect("Failed to create temporary directory");
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["init", "--vault", "false"])
        .output()
        .expect("Failed to execute libra binary");

    if !output.status.success() {
        panic!(
            "Failed to initialize libra repository: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    temp_dir
}

/// Configure `user.name` / `user.email` through the CLI so subsequent
/// commits can be authored. Required before `create_commit()`.
fn configure_user_identity(temp_path: &std::path::Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["config", "user.name", "Test User"])
        .output()
        .expect("Failed to configure user.name");
    assert!(output.status.success(), "Failed to configure user.name");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["config", "user.email", "test@example.com"])
        .output()
        .expect("Failed to configure user.email");
    assert!(output.status.success(), "Failed to configure user.email");
}

/// Write `content` to `filename`, stage it, and create a commit through
/// the CLI. Skips the pre-commit hook with `--no-verify` so the test does
/// not rely on hook availability.
fn create_commit(temp_path: &std::path::Path, filename: &str, content: &str, message: &str) {
    std::fs::write(temp_path.join(filename), content).expect("Failed to create file");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["add", filename])
        .output()
        .expect("Failed to add file");
    assert!(
        output.status.success(),
        "Failed to add file: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["commit", "-m", message, "--no-verify"])
        .output()
        .expect("Failed to commit");
    assert!(
        output.status.success(),
        "Failed to commit: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Scenario: `cat-file -t HEAD` against a commit must print exactly
/// `commit` on stdout. Pins the canonical object-type vocabulary.
#[tokio::test]
async fn test_cat_file_type_commit() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        output.status.success(),
        "cat-file -t failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        "commit",
        "Expected type 'commit', got '{}'",
        stdout.trim()
    );
}

/// Scenario: `cat-file -s HEAD` must emit a positive numeric size.
/// Smoke test for the size pathway; the exact bytes are commit-shape
/// dependent so only `> 0` is asserted.
#[tokio::test]
async fn test_cat_file_size_commit() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-s", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        output.status.success(),
        "cat-file -s failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let size: usize = stdout.trim().parse().expect("Expected a numeric size");
    assert!(size > 0, "Commit object size should be > 0, got {}", size);
}

/// Scenario: `cat-file --batch-check` reads object names from stdin and prints
/// `<sha> <type> <size>` per resolvable line and `<input> missing` otherwise.
#[tokio::test]
async fn test_cat_file_batch_check_reports_type_size_and_missing() {
    use std::process::Stdio;

    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("Failed to spawn cat-file --batch-check");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(b"HEAD\nnot-a-real-ref\n")
        .expect("Failed to write batch-check input");
    let output = child
        .wait_with_output()
        .expect("Failed to wait on cat-file");
    assert!(
        output.status.success(),
        "cat-file --batch-check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "expected two output lines, got: {stdout}");
    assert!(
        lines[0].starts_with(&format!("{head_hash} commit ")),
        "first line should be '<hash> commit <size>', got: {}",
        lines[0]
    );
    let size_token = lines[0].rsplit(' ').next().unwrap_or("");
    assert!(
        size_token.parse::<usize>().is_ok(),
        "size should be numeric, got: {}",
        lines[0]
    );
    assert_eq!(lines[1], "not-a-real-ref missing");
}

/// A corrupt object is a repository failure, not an ordinary batch "missing"
/// response. This keeps automation from silently treating damaged storage as an
/// absent user-supplied name.
#[tokio::test]
async fn test_cat_file_batch_check_surfaces_corrupt_object() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    assert!(head.status.success());
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();
    std::fs::write(
        loose_object_path(temp_path, &head_hash),
        b"not a zlib object",
    )
    .expect("Failed to corrupt HEAD object");

    let output = run_libra_command_with_stdin_and_env(
        &["cat-file", "--batch-check"],
        temp_path,
        &format!("{head_hash}\n"),
        &[("LIBRA_ERROR_JSON", "1")],
    );

    assert!(
        !output.status.success(),
        "corrupt object must fail batch mode"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("missing"),
        "corrupt storage must not be reported as a missing object"
    );
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// Scenario: `cat-file --batch` prints the `<sha> <type> <size>` header AND the
/// raw object contents for each resolvable line, and `<input> missing` otherwise.
#[tokio::test]
async fn test_cat_file_batch_reports_header_and_contents() {
    use std::process::Stdio;

    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("Failed to spawn cat-file --batch");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(b"HEAD\nnot-a-real-ref\n")
        .expect("Failed to write batch input");
    let output = child
        .wait_with_output()
        .expect("Failed to wait on cat-file");
    assert!(
        output.status.success(),
        "cat-file --batch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("{head_hash} commit ")),
        "expected '<hash> commit <size>' header, got: {stdout}"
    );
    // The commit contents follow the header line.
    assert!(
        stdout.contains("first commit"),
        "expected the commit message in the contents, got: {stdout}"
    );
    assert!(
        stdout.contains("tree "),
        "expected the commit tree line in the contents, got: {stdout}"
    );
    assert!(
        stdout.contains("not-a-real-ref missing"),
        "expected the missing line, got: {stdout}"
    );
}

/// Scenario: `cat-file --batch-check="%(objecttype) %(objectsize)"` must
/// expand the format atoms instead of the default `<sha> <type> <size>` line.
#[tokio::test]
async fn test_cat_file_batch_check_custom_format_expands_atoms() {
    use std::process::Stdio;

    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--batch-check=%(objecttype) %(objectsize)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn cat-file --batch-check with format");

    {
        let mut stdin = child.stdin.take().expect("Failed to open stdin");
        stdin
            .write_all(format!("{head_hash}\n").as_bytes())
            .expect("Failed to write batch-check input");
    }

    let output = child
        .wait_with_output()
        .expect("Failed to wait for cat-file --batch-check with format");

    assert!(
        output.status.success(),
        "cat-file --batch-check with format failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("commit "),
        "expected format-expanded line starting with 'commit', got: {stdout}"
    );
}

/// `command="cat-file"`, `data.mode="type"`, `data.object="HEAD"` and
/// `data.object_type="commit"`. Schema pin for the type-mode envelope.
#[tokio::test]
async fn test_cat_file_type_json_output() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", "HEAD", "--json"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        output.status.success(),
        "cat-file -t --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "cat-file");
    assert_eq!(json["data"]["mode"], "type");
    assert_eq!(json["data"]["object"], "HEAD");
    assert_eq!(json["data"]["object_type"], "commit");
}

/// Scenario: `cat-file -p HEAD` on a commit must include `tree `,
/// `author `, `committer `, and the commit message. Locks the
/// commit-pretty-printer's stable headers so other tests can grep for
/// them (e.g. tree-hash extraction in subsequent cases).
#[tokio::test]
async fn test_cat_file_pretty_commit() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        output.status.success(),
        "cat-file -p failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("tree "),
        "Commit pretty-print should contain 'tree': {}",
        stdout
    );
    assert!(
        stdout.contains("author "),
        "Commit pretty-print should contain 'author': {}",
        stdout
    );
    assert!(
        stdout.contains("committer "),
        "Commit pretty-print should contain 'committer': {}",
        stdout
    );
    assert!(
        stdout.contains("first commit"),
        "Commit pretty-print should contain message: {}",
        stdout
    );
}

/// Scenario: end-to-end commit → tree path. Extracts the tree hash from
/// the commit's pretty output, then verifies `cat-file -p <tree>` lists
/// the blob entry (`blob` + filename) and `cat-file -t <tree>` returns
/// `tree`. Pins both the tree-pretty format and tree type tagging.
#[tokio::test]
async fn test_cat_file_pretty_tree() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "file.txt", "content\n", "add file");

    // Get the tree hash from the commit
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let tree_hash = stdout
        .lines()
        .find(|l| l.starts_with("tree "))
        .expect("should have tree line")
        .strip_prefix("tree ")
        .unwrap()
        .trim();

    // Now cat-file -p the tree
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", tree_hash])
        .output()
        .expect("Failed to execute cat-file on tree");
    assert!(
        output.status.success(),
        "cat-file -p tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("blob"),
        "Tree pretty-print should contain 'blob': {}",
        stdout
    );
    assert!(
        stdout.contains("file.txt"),
        "Tree pretty-print should contain 'file.txt': {}",
        stdout
    );

    // cat-file -t the tree should return "tree"
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", tree_hash])
        .output()
        .expect("Failed to execute cat-file -t on tree");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "tree");
}

/// Scenario: end-to-end commit → tree → blob. Resolves the blob hash by
/// parsing the tree entry line, then asserts:
/// - `cat-file -p <blob>` echoes the original file content verbatim,
/// - `cat-file -t <blob>` returns `blob`,
/// - `cat-file -s <blob>` returns `14` (matching `"Hello, Libra!\n"`).
/// Pins type/size/content invariants for blob objects.
#[tokio::test]
async fn test_cat_file_pretty_blob() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "readme.txt", "Hello, Libra!\n", "init readme");

    // Get tree hash, then blob hash from tree
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", "HEAD"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let tree_hash = stdout
        .lines()
        .find(|l| l.starts_with("tree "))
        .unwrap()
        .strip_prefix("tree ")
        .unwrap()
        .trim();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", tree_hash])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    // tree line format: "100644 blob <hash>\t<name>"
    let blob_line = stdout
        .lines()
        .find(|l| l.contains("readme.txt"))
        .expect("should find readme.txt in tree");
    let blob_hash = blob_line
        .split_whitespace()
        .nth(2)
        .unwrap()
        // remove the tab and filename suffix: the hash may be followed by \t
        .split('\t')
        .next()
        .unwrap();

    // cat-file -p the blob
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", blob_hash])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cat-file -p blob failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "Hello, Libra!\n", "Blob content should match");

    // cat-file -t the blob should return "blob"
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", blob_hash])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "blob");

    // cat-file -s the blob should be 14 bytes ("Hello, Libra!\n" = 14)
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-s", blob_hash])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "14");
}

/// Scenario: a syntactically-valid but unknown 40-zero hash must surface
/// a structured `LBR-CLI-003` error (exit 129, `fatal:` on stderr). The
/// command must NOT panic when an object is missing — regression guard
/// against unwrap-on-load bugs.
#[tokio::test]
async fn test_cat_file_panic_handling() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    // Test that the command reports a structured invalid-target error rather than panicking
    // when accessing a non-existent object in a valid repository.
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", "0000000000000000000000000000000000000000"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(stderr.contains("fatal:"));
}

#[tokio::test]
async fn test_cat_file_json_invalid_object_returns_cli_003() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args([
            "cat-file",
            "-p",
            "0000000000000000000000000000000000000000",
            "--json",
        ])
        .output()
        .expect("Failed to execute cat-file");

    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(129));
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

/// Scenario: `cat-file -e <object>` must be silent in both directions —
/// existing object → exit 0 with empty stderr; missing object → exit 1
/// with empty stderr. Pins Git-compatible status-only semantics so
/// scripts can `if libra cat-file -e $hash; then ...`.
#[tokio::test]
async fn test_cat_file_exist_check() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "f.txt", "data", "commit");

    // HEAD exists
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            temp_path.join(".libra-test-global-config.db"),
        )
        .args(["cat-file", "-e", "HEAD"])
        .output()
        .expect("Failed to execute cat-file -e");
    assert!(
        output.status.success(),
        "cat-file -e HEAD should succeed for existing object"
    );
    assert!(
        output.stderr.is_empty(),
        "cat-file -e HEAD should not print stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Non-existent hash
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            temp_path.join(".libra-test-global-config.db"),
        )
        .args(["cat-file", "-e", "0000000000000000000000000000000000000000"])
        .output()
        .expect("Failed to execute cat-file -e");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr.is_empty(),
        "cat-file -e missing object should stay silent: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Scenario: `cat-file -e --json`/`--machine` emits a `{ exists: bool }`
/// envelope for agents while preserving the status-only exit contract — a
/// present object exits 0, a well-formed but absent object exits 1 (with the
/// JSON still written to stdout).
#[tokio::test]
async fn test_cat_file_exist_check_json() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "f.txt", "data", "commit");

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_libra"))
            .current_dir(temp_path)
            .env(
                "LIBRA_CONFIG_GLOBAL_DB",
                temp_path.join(".libra-test-global-config.db"),
            )
            .args(args)
            .output()
            .expect("Failed to execute cat-file")
    };

    // Present object → exists:true, exit 0.
    let out = run(&["cat-file", "-e", "HEAD", "--json"]);
    assert!(
        out.status.success(),
        "cat-file -e HEAD --json should exit 0"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"exists\"") && stdout.contains("true"),
        "expected exists:true JSON: {stdout}"
    );

    // Well-formed but absent object → exists:false, exit 1, JSON still emitted.
    let out = run(&[
        "cat-file",
        "-e",
        "0000000000000000000000000000000000000000",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "absent object exits 1 even with --json"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"exists\"") && stdout.contains("false"),
        "expected exists:false JSON: {stdout}"
    );

    // A malformed/unresolvable name is a hard error (LBR-CLI-003 / exit 129,
    // the same as the non-JSON path) and emits no `exists` envelope.
    let out = run(&["cat-file", "-e", "not a valid ref!!", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(129),
        "malformed name should exit 129 (LBR-CLI-003)"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("\"exists\""),
        "malformed name must not emit an exists envelope: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Scenario: `-t -s` together must be rejected — clap's mutual-exclusion
/// guards prevent ambiguous output. Confirms the CLI grammar.
#[tokio::test]
async fn test_cat_file_mutual_exclusion() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", "-s", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        !output.status.success(),
        "cat-file -t -s should fail (mutual exclusion)"
    );
}

/// Test `cat-file -p` with multiple files in a tree.
#[tokio::test]
async fn test_cat_file_tree_multiple_files() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);

    // Create multiple files
    std::fs::write(temp_path.join("a.txt"), "aaa\n").unwrap();
    std::fs::write(temp_path.join("b.txt"), "bbb\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["add", "."])
        .output()
        .unwrap();
    assert!(output.status.success());

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["commit", "-m", "two files", "--no-verify"])
        .output()
        .unwrap();
    assert!(output.status.success());

    // Get tree hash
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", "HEAD"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let tree_hash = stdout
        .lines()
        .find(|l| l.starts_with("tree "))
        .unwrap()
        .strip_prefix("tree ")
        .unwrap()
        .trim();

    // Pretty-print tree
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", tree_hash])
        .output()
        .unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("a.txt"), "Should list a.txt: {}", stdout);
    assert!(stdout.contains("b.txt"), "Should list b.txt: {}", stdout);
}

/// Pipe raw `stdin` bytes into `libra <args>` and collect the output.
fn run_libra_with_stdin_bytes(
    temp_path: &std::path::Path,
    args: &[&str],
    stdin: &[u8],
) -> std::process::Output {
    use std::process::Stdio;

    let mut child = super::base_libra_command(args, temp_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn libra");
    child
        .stdin
        .take()
        .expect("child stdin")
        .write_all(stdin)
        .expect("Failed to write libra stdin");
    child.wait_with_output().expect("Failed to wait on libra")
}

/// Store `body` as a raw object of type `kind` via `hash-object -w --stdin`
/// and return its object id.
fn write_raw_object(temp_path: &std::path::Path, kind: &str, body: &[u8]) -> String {
    let output = run_libra_with_stdin_bytes(
        temp_path,
        &["hash-object", "-t", kind, "-w", "--stdin"],
        body,
    );
    assert!(
        output.status.success(),
        "hash-object -t {kind} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Scenario: `cat-file -p <tree>` renders every entry kind with Git's
/// zero-padded octal mode and the type of the object it points to: regular
/// file, symlink, executable, subtree, and gitlink (submodule, typed
/// `commit`), in both human and JSON output. Regression: modes were printed
/// from the enum discriminant (`000000`, `000004`, `000001`, …) and gitlinks
/// were typed `blob`.
#[test]
fn test_cat_file_pretty_tree_prints_git_modes_and_types() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    const BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
    const SUBTREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    const GITLINK: &str = "0123456789abcdef0123456789abcdef01234567";
    let entries = [
        ("100644", "blob", BLOB, "a.txt"),
        ("120000", "blob", BLOB, "b-link"),
        ("100755", "blob", BLOB, "c.sh"),
        ("040000", "tree", SUBTREE, "d-dir"),
        ("160000", "commit", GITLINK, "e-module"),
    ];
    let mut raw_tree = Vec::new();
    for (mode, _, id, name) in entries {
        // Raw tree entries store the directory mode without its leading zero.
        raw_tree.extend_from_slice(mode.trim_start_matches('0').as_bytes());
        raw_tree.push(b' ');
        raw_tree.extend_from_slice(name.as_bytes());
        raw_tree.push(0);
        raw_tree.extend_from_slice(&hex::decode(id).expect("valid hex object id"));
    }
    let tree = write_raw_object(temp_path, "tree", &raw_tree);

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", &tree])
        .output()
        .expect("Failed to execute cat-file -p");
    assert!(
        output.status.success(),
        "cat-file -p tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: String = entries
        .iter()
        .map(|(mode, kind, id, name)| format!("{mode} {kind} {id}\t{name}\n"))
        .collect();
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["--json", "cat-file", "-p", &tree])
        .output()
        .expect("Failed to execute cat-file -p --json");
    assert!(
        output.status.success(),
        "cat-file -p tree --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_json_stdout(&output);
    let json_entries = json["data"]["entries"]
        .as_array()
        .expect("tree JSON must carry entries");
    assert_eq!(json_entries.len(), entries.len());
    for (entry, (mode, kind, id, name)) in json_entries.iter().zip(entries) {
        assert_eq!(entry["mode"], mode, "{entry}");
        assert_eq!(entry["object_type"], kind, "{entry}");
        assert_eq!(entry["hash"], id, "{entry}");
        assert_eq!(entry["name"], name, "{entry}");
    }
}

/// Scenario: `cat-file -p <commit>` prints the stored object byte-for-byte,
/// like Git: signature and other extra headers stay in the header block and
/// the message keeps its exact whitespace, with no newline appended. The JSON
/// `message` carries only the (trimmed) message, never header lines.
/// Regression: the commit was re-rendered from parsed fields, dropping
/// `gpgsig`, moving extra headers below the blank line, and trimming the
/// message.
#[test]
fn test_cat_file_pretty_commit_prints_raw_object() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let raw_commit = [
        "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        "author Alice <alice@example.com> 1700000000 +0000",
        "committer Bob <bob@example.com> 1700000001 +0100",
        "encoding ISO-8859-1",
        "gpgsig -----BEGIN PGP SIGNATURE-----",
        " ",
        " iQEzBAABCAAdFiEE",
        " -----END PGP SIGNATURE-----",
        "change-id abc",
        "",
        "",
        "  indented subject  ",
        "",
        "body line   ",
    ]
    .join("\n");
    let commit = write_raw_object(temp_path, "commit", raw_commit.as_bytes());

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", &commit])
        .output()
        .expect("Failed to execute cat-file -p");
    assert!(
        output.status.success(),
        "cat-file -p commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), raw_commit);

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["--json", "cat-file", "-p", &commit])
        .output()
        .expect("Failed to execute cat-file -p --json");
    assert!(
        output.status.success(),
        "cat-file -p commit --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["object_type"], "commit");
    assert_eq!(
        json["data"]["tree"],
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
    assert_eq!(json["data"]["message"], "indented subject  \n\nbody line");
}

/// Test `cat-file` with a non-existent reference.
#[tokio::test]
async fn test_cat_file_nonexistent_ref() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "f.txt", "data", "commit");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-t", "nonexistent-branch"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        !output.status.success(),
        "cat-file should fail for non-existent ref"
    );
}

// ═══════════════════════════════════════════════════════════════════════
// AI object tests
// ═══════════════════════════════════════════════════════════════════════

/// Test `cat-file --ai-list-types` on a fresh repo (no AI objects yet).
#[tokio::test]
async fn test_cat_file_ai_list_types_empty() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai-list-types"])
        .output()
        .expect("Failed to execute cat-file --ai-list-types");

    assert!(
        output.status.success(),
        "cat-file --ai-list-types should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Fresh repo has no AI objects, output should be empty or minimal
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Since there are no AI objects, none of the types should appear with counts
    assert!(
        !stdout.contains("(0 objects)"),
        "Should not show types with zero objects"
    );
}

/// Test `cat-file --ai-list <type>` on a fresh repo.
#[tokio::test]
async fn test_cat_file_ai_list_empty_type() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai-list", "intent"])
        .output()
        .expect("Failed to execute cat-file --ai-list");

    assert!(
        output.status.success(),
        "cat-file --ai-list intent should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No intent objects found"),
        "Should report no objects: {}",
        stdout
    );
}

/// Test `cat-file --ai-list <invalid_type>` fails.
#[tokio::test]
async fn test_cat_file_ai_list_invalid_type() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai-list", "foobar"])
        .output()
        .expect("Failed to execute cat-file --ai-list");

    assert!(
        !output.status.success(),
        "cat-file --ai-list foobar should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown AI object type"),
        "Should report unknown type: {}",
        stderr
    );
}

#[tokio::test]
async fn test_cat_file_ai_list_invalid_type_json_returns_cli_003() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai-list", "foobar", "--json"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(!output.status.success());
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[tokio::test]
async fn test_cat_file_json_pretty_print_io_read_failed_when_object_body_corrupted() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head_output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to execute rev-parse");
    assert!(
        head_output.status.success(),
        "rev-parse HEAD failed: {}",
        String::from_utf8_lossy(&head_output.stderr)
    );
    let head = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_string();

    let object_path = loose_object_path(temp_path, &head);
    let raw_data = std::fs::read(&object_path).expect("Failed to read commit object file");

    let mut decoder = ZlibDecoder::new(raw_data.as_slice());
    let mut decompressed = Vec::new();
    decoder
        .read_to_end(&mut decompressed)
        .expect("Failed to decode commit object payload");
    let header_end = decompressed
        .iter()
        .position(|&b| b == b'\0')
        .expect("Malformed object payload");
    let mut corrupted = Vec::with_capacity(header_end + 1 + 5);
    corrupted.extend_from_slice(&decompressed[..=header_end]);
    corrupted.extend_from_slice(b"\xff\xff");

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder
        .write_all(&corrupted)
        .expect("Failed to re-encode corrupted commit object");
    let encoded = encoder
        .finish()
        .expect("Failed to finish corrupted commit object encoding");
    std::fs::write(&object_path, encoded).expect("Failed to write corrupted commit object");

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-p", &head, "--json"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(!output.status.success());
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// Test `cat-file --ai <uuid>` with a non-existent UUID.
#[tokio::test]
async fn test_cat_file_ai_nonexistent_uuid() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai", "00000000-0000-0000-0000-000000000000"])
        .output()
        .expect("Failed to execute cat-file --ai");

    assert!(
        !output.status.success(),
        "cat-file --ai with non-existent UUID should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("AI object not found"),
        "Should report not found: {}",
        stderr
    );
}

/// Test `cat-file --ai-type <uuid>` with a non-existent UUID.
#[tokio::test]
async fn test_cat_file_ai_type_nonexistent() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args([
            "cat-file",
            "--ai-type",
            "00000000-0000-0000-0000-000000000000",
        ])
        .output()
        .expect("Failed to execute cat-file --ai-type");

    assert!(
        !output.status.success(),
        "cat-file --ai-type with non-existent UUID should fail"
    );
}

/// Test that AI flags and Git flags are mutually exclusive.
#[tokio::test]
async fn test_cat_file_ai_git_mutual_exclusion() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--ai-list-types", "-t", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert!(
        !output.status.success(),
        "AI and Git flags should be mutually exclusive"
    );
}

/// Running `cat-file` outside a repository should return exit code 128.
#[test]
fn test_cat_file_cli_outside_repository_returns_fatal_128() {
    let temp = tempfile::tempdir().unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp.path())
        .args(["cat-file", "-t", "HEAD"])
        .output()
        .expect("Failed to execute cat-file");

    assert_eq!(output.status.code(), Some(128));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_cat_file_batch_command_dispatches_info_and_contents() {
    use std::process::Stdio;

    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let run_bc = |stdin_body: String| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
            .current_dir(temp_path)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("Failed to spawn cat-file --batch-command");
        child
            .stdin
            .take()
            .expect("child stdin")
            .write_all(stdin_body.as_bytes())
            .expect("Failed to write batch-command input");
        child
            .wait_with_output()
            .expect("Failed to wait on cat-file")
    };

    // `info` prints the header only; `contents` adds the object body; a missing
    // object reports "<spec> missing".
    let out = run_bc(format!(
        "info {head_hash}\ncontents {head_hash}\ninfo not-a-real-ref\n"
    ));
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.contains(&format!("{head_hash} commit ")),
        "info/contents header: {s}"
    );
    assert!(
        s.contains("first commit") && s.contains("tree "),
        "contents body: {s}"
    );
    assert!(s.contains("not-a-real-ref missing"), "missing line: {s}");

    // `flush` is rejected without --buffer.
    let flush = run_bc("flush\n".to_string());
    assert!(!flush.status.success(), "flush must error without --buffer");

    // An unknown command is a usage error.
    let unknown = run_bc("bogus deadbeef\n".to_string());
    assert!(!unknown.status.success(), "unknown command must error");
}

#[test]
fn test_cat_file_buffer_enables_flush_and_requires_batch_mode() {
    use std::process::Stdio;

    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let run = |args: &[&str], stdin_body: String| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
            .current_dir(temp_path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("Failed to spawn cat-file");
        child
            .stdin
            .take()
            .expect("child stdin")
            .write_all(stdin_body.as_bytes())
            .expect("Failed to write input");
        child
            .wait_with_output()
            .expect("Failed to wait on cat-file")
    };

    // Under --buffer the `flush` command is valid and both `info` outputs are
    // produced (one before flush, one after).
    let buffered = run(
        &["cat-file", "--batch-command", "--buffer"],
        format!("info {head_hash}\nflush\ninfo {head_hash}\n"),
    );
    assert!(
        buffered.status.success(),
        "flush is valid under --buffer: {}",
        String::from_utf8_lossy(&buffered.stderr)
    );
    let buffered_out = String::from_utf8_lossy(&buffered.stdout);
    assert_eq!(
        buffered_out
            .matches(&format!("{head_hash} commit "))
            .count(),
        2,
        "both info outputs are present: {buffered_out}"
    );

    // Buffering does not change the output bytes vs the unbuffered run of the
    // same info commands.
    let unbuffered = run(
        &["cat-file", "--batch-command"],
        format!("info {head_hash}\ninfo {head_hash}\n"),
    );
    assert_eq!(
        buffered.stdout, unbuffered.stdout,
        "buffering must not change the emitted bytes"
    );

    // A `flush` with a stray argument is a usage error even under --buffer.
    let bad_flush = run(
        &["cat-file", "--batch-command", "--buffer"],
        "flush extra\n".to_string(),
    );
    assert!(
        !bad_flush.status.success(),
        "flush takes no argument: {}",
        String::from_utf8_lossy(&bad_flush.stdout)
    );

    // --buffer without a batch mode is a usage error (exit 129).
    let bad = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--buffer", &head_hash])
        .output()
        .expect("Failed to run cat-file --buffer");
    assert_eq!(
        bad.status.code(),
        Some(129),
        "--buffer requires a batch mode: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

#[test]
fn test_cat_file_batch_all_objects_lists_sorted_objects() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let head = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("Failed to resolve HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let out = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--batch-check", "--batch-all-objects"])
        .output()
        .expect("Failed to run cat-file --batch-all-objects");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();

    // The first commit produces at least a commit, a tree, and a blob.
    assert!(lines.len() >= 3, "expected >= 3 objects, got: {stdout}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with(&head_hash) && l.contains(" commit ")),
        "HEAD commit must be listed: {stdout}"
    );
    assert!(
        lines.iter().any(|l| l.contains(" tree ")),
        "a tree must be listed: {stdout}"
    );
    assert!(
        lines.iter().any(|l| l.contains(" blob ")),
        "a blob must be listed: {stdout}"
    );

    // Objects are emitted in ascending object-id order.
    let hashes: Vec<&str> = lines
        .iter()
        .map(|l| l.split(' ').next().unwrap_or(""))
        .collect();
    let mut sorted = hashes.clone();
    sorted.sort_unstable();
    assert_eq!(hashes, sorted, "objects must be sorted by id: {stdout}");

    // Without --batch / --batch-check it is a usage error.
    let bad = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "--batch-all-objects"])
        .output()
        .expect("Failed to run cat-file --batch-all-objects (no mode)");
    assert!(
        !bad.status.success(),
        "--batch-all-objects requires --batch/--batch-check"
    );
}

/// Commit one file and return `(HEAD hash, HEAD commit size)`.
fn commit_and_read_head(temp_path: &std::path::Path) -> (String, String) {
    configure_user_identity(temp_path);
    create_commit(temp_path, "hello.txt", "hello world\n", "first commit");

    let read = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_libra"))
            .current_dir(temp_path)
            .args(args)
            .output()
            .expect("Failed to run libra");
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    (
        read(&["rev-parse", "HEAD"]),
        read(&["cat-file", "-s", "HEAD"]),
    )
}

/// Scenario: batch input is raw bytes. A line that is not valid UTF-8 is
/// answered `<input> missing` with the bytes echoed unchanged, and the lines
/// around it (including a CRLF-terminated one) are still processed.
/// Regression: stdin was decoded with `read_to_string`, so a single invalid
/// byte aborted the whole batch with a read error and no output.
#[test]
fn test_cat_file_batch_accepts_non_utf8_input() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    let (head_hash, head_size) = commit_and_read_head(temp_path);
    let head_line = format!("{head_hash} commit {head_size}\n");

    let check = run_libra_with_stdin_bytes(
        temp_path,
        &["cat-file", "--batch-check"],
        b"HEAD\r\n\xff\xfe-name\nnot-a-real-ref\n",
    );
    assert!(
        check.status.success(),
        "--batch-check must accept non-UTF-8 input: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let mut expected = head_line.clone().into_bytes();
    expected.extend_from_slice(b"\xff\xfe-name missing\nnot-a-real-ref missing\n");
    assert_eq!(
        check.stdout,
        expected,
        "unexpected --batch-check output: {}",
        String::from_utf8_lossy(&check.stdout)
    );

    let batch = run_libra_with_stdin_bytes(temp_path, &["cat-file", "--batch"], b"\xc3\x28\n");
    assert!(
        batch.status.success(),
        "--batch must accept non-UTF-8 input: {}",
        String::from_utf8_lossy(&batch.stderr)
    );
    assert_eq!(batch.stdout, b"\xc3\x28 missing\n");

    for args in [
        ["cat-file", "--batch-command"].as_slice(),
        ["cat-file", "--batch-command", "--buffer"].as_slice(),
    ] {
        let command = run_libra_with_stdin_bytes(temp_path, args, b"info \xff\xfe\ninfo HEAD\n");
        assert!(
            command.status.success(),
            "{args:?} must accept a non-UTF-8 argument: {}",
            String::from_utf8_lossy(&command.stderr)
        );
        let mut expected = b"\xff\xfe missing\n".to_vec();
        expected.extend_from_slice(head_line.as_bytes());
        assert_eq!(
            command.stdout,
            expected,
            "unexpected {args:?} output: {}",
            String::from_utf8_lossy(&command.stdout)
        );
    }

    // A non-UTF-8 command word is an ordinary unknown-command D-type error (exit 128).
    let unknown =
        run_libra_with_stdin_bytes(temp_path, &["cat-file", "--batch-command"], b"\xff HEAD\n");
    assert_eq!(
        unknown.status.code(),
        Some(128),
        "non-UTF-8 command must fail with exit 128: {}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("unknown command"),
        "stderr: {}",
        String::from_utf8_lossy(&unknown.stderr)
    );
}

#[test]
fn cat_file_storage_read_error_is_not_absent() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    let pack_dir = temp_path.join(".libra/objects/pack");
    std::fs::create_dir_all(&pack_dir).expect("pack dir");
    std::fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(["cat-file", "-e", "0123456789abcdef0123456789abcdef01234567"])
        .output()
        .expect("cat-file");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (_message, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "{stderr}");
    assert_ne!(output.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("absent"), "{stderr}");
}

/// Drive `libra <args>` interactively: send each request without closing
/// stdin and wait (bounded) for a stdout line starting with the expected
/// prefix before sending the next request. A batch mode that reads stdin to
/// EOF before answering never produces those lines, so this times out.
fn assert_batch_answers_each_line(
    temp_path: &std::path::Path,
    args: &[&str],
    exchanges: &[(&str, &str)],
) {
    use std::{
        io::BufRead,
        process::Stdio,
        sync::mpsc,
        time::{Duration, Instant},
    };

    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(temp_path)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn libra");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");

    let (tx, rx) = mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        let mut stdout = std::io::BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            match stdout.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx
                        .send(String::from_utf8_lossy(&line).into_owned())
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    for (request, expected_prefix) in exchanges {
        stdin
            .write_all(request.as_bytes())
            .expect("Failed to write batch request");
        stdin.flush().expect("Failed to flush batch request");

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut seen = Vec::new();
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) if line.starts_with(expected_prefix) => break,
                // `--batch` object contents follow the header line.
                Ok(line) => seen.push(line),
                Err(_) => {
                    let _ = child.kill();
                    let output = child.wait_with_output().expect("Failed to reap libra");
                    panic!(
                        "{args:?}: no response starting with {expected_prefix:?} to \
                         {request:?} while stdin stayed open (other lines: {seen:?}; \
                         stderr: {})",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }
    }

    drop(stdin);
    let output = child.wait_with_output().expect("Failed to wait on libra");
    let _ = reader.join();
    assert!(
        output.status.success(),
        "{args:?} failed after stdin closed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Scenario: without `--buffer`, every batch mode answers each input line
/// before the next one arrives, so a caller can keep one cat-file process
/// open and query it interactively (as `git cat-file --batch` allows).
/// Regression: stdin was read to EOF before any output was produced.
#[test]
fn test_cat_file_batch_modes_answer_each_line_before_eof() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();
    let (head_hash, _) = commit_and_read_head(temp_path);
    let head_header = format!("{head_hash} commit ");

    let lookups = [
        ("HEAD\n", head_header.as_str()),
        ("not-a-real-ref\n", "not-a-real-ref missing"),
        ("HEAD\n", head_header.as_str()),
    ];
    assert_batch_answers_each_line(temp_path, &["cat-file", "--batch-check"], &lookups);
    assert_batch_answers_each_line(temp_path, &["cat-file", "--batch"], &lookups);
    assert_batch_answers_each_line(
        temp_path,
        &["cat-file", "--batch-command"],
        &[
            ("info HEAD\n", head_header.as_str()),
            ("contents not-a-real-ref\n", "not-a-real-ref missing"),
            ("contents HEAD\n", head_header.as_str()),
        ],
    );
    // Under --buffer, queued commands are answered once `flush` arrives.
    assert_batch_answers_each_line(
        temp_path,
        &["cat-file", "--batch-command", "--buffer"],
        &[
            (
                "info not-a-real-ref\ninfo HEAD\nflush\n",
                head_header.as_str(),
            ),
            ("info HEAD\nflush\n", head_header.as_str()),
        ],
    );
}

/// PM-14: `cat-file <type> <object>` peels tags/commits and prints raw bytes.
#[test]
fn cat_file_type_object_form() {
    use std::process::Command;

    let repo = tempfile::tempdir().expect("tempdir");
    let libra = env!("CARGO_BIN_EXE_libra");
    let run = |args: &[&str]| {
        Command::new(libra)
            .args(args)
            .current_dir(repo.path())
            .env("HOME", repo.path().join(".home"))
            .env("LIBRA_TEST", "1")
            .output()
            .expect("run libra")
    };
    assert!(run(&["init", "--vault", "false"]).status.success());
    assert!(run(&["config", "user.name", "t"]).status.success());
    assert!(run(&["config", "user.email", "t@t"]).status.success());
    std::fs::write(repo.path().join("a.txt"), "hello\n").unwrap();
    assert!(run(&["add", "a.txt"]).status.success());
    assert!(run(&["commit", "-m", "c1", "--no-verify"]).status.success());
    let hello_blob = String::from_utf8_lossy(&run(&["rev-parse", "HEAD:a.txt"]).stdout)
        .trim()
        .to_string();
    assert!(run(&["tag", "-a", "v1", "-m", "tagmsg"]).status.success());
    // A second commit so HEAD is not the tagged commit.
    std::fs::write(repo.path().join("a.txt"), "first\n").unwrap();
    assert!(run(&["add", "a.txt"]).status.success());
    assert!(run(&["commit", "-m", "c2", "--no-verify"]).status.success());

    // AC1: commit bytes equal `-p`.
    let raw = run(&["cat-file", "commit", "HEAD"]);
    assert!(raw.status.success(), "AC1");
    assert_eq!(raw.stdout, run(&["cat-file", "-p", "HEAD"]).stdout, "AC1");

    // AC2: the earlier blob prints its exact bytes.
    let blob = run(&["cat-file", "blob", &hello_blob]);
    assert!(blob.status.success(), "AC2");
    assert_eq!(blob.stdout, b"hello\n", "AC2");

    // AC3: a commit peels to its raw tree bytes.
    let tree = run(&["cat-file", "tree", "HEAD"]);
    assert!(tree.status.success(), "AC3");
    assert!(tree.stdout.starts_with(b"100644 a.txt"), "AC3: {tree:?}");

    // AC4/AC7: annotated tags print raw tag bytes and peel to their commit.
    let tag = run(&["cat-file", "tag", "v1"]);
    assert!(tag.status.success(), "AC4");
    assert_eq!(tag.stdout, run(&["cat-file", "-p", "v1"]).stdout, "AC4");
    let peeled = run(&["cat-file", "commit", "v1"]);
    assert!(peeled.status.success(), "AC7");
    assert_eq!(
        peeled.stdout,
        run(&["cat-file", "-p", "v1^{commit}"]).stdout,
        "AC7"
    );

    // AC5/AC6: impossible peels and unknown types.
    let not_blob = run(&["cat-file", "blob", "HEAD"]);
    assert!(!not_blob.status.success(), "AC5 must fail");
    assert!(
        String::from_utf8_lossy(&not_blob.stderr).contains("LBR-CLI-003"),
        "AC5 code"
    );
    let bogus = run(&["cat-file", "bogus", "HEAD"]);
    assert!(!bogus.status.success(), "AC6 must fail");
    assert!(
        String::from_utf8_lossy(&bogus.stderr).contains("LBR-CLI-002"),
        "AC6 code"
    );

    // AC8: mode flags conflict with the two-positional form.
    let mixed = run(&["cat-file", "--ai-list-types", "commit", "HEAD"]);
    assert!(!mixed.status.success(), "AC8 must fail");
    assert!(
        String::from_utf8_lossy(&mixed.stderr).contains("LBR-CLI-002"),
        "AC8 code"
    );
}

// ---------------------------------------------------------------------------
// Issue #537 CF-01 & CF-02: `<type> <object>`, positional counts, and batch
// argument rejection (GC-CF-04 F1 fixture + GC-CF-05 refusal gate macro)
// ---------------------------------------------------------------------------

/// GC-CF-04 fixture F1: isolated `tempdir()` repository plus the `TAGBLOB` OID
/// (an annotated tag pointing at the `HEAD:hello` blob).
struct CfF1Repo {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    tag_blob: String,
}

fn cf_f1_repo() -> CfF1Repo {
    let dir = fixture_cache::standard_fixture(
        "cat-file-f1",
        include_bytes!("cat_file_test.rs"),
        build_cf_f1_repo,
    );
    let path = dir.path().to_path_buf();
    let tag_blob = ObjectHash::from_type_and_data_for_kind(
        HashKind::Sha1,
        ObjectType::Tag,
        cf_f1_tag_payload().as_bytes(),
    )
    .expect("hash F1 blob tag")
    .to_string();
    CfF1Repo {
        _dir: dir,
        path,
        tag_blob,
    }
}

fn cf_f1_tag_payload() -> String {
    let hello_oid =
        ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, b"Hello World")
            .expect("hash F1 hello blob");
    format!("object {hello_oid}\ntype blob\ntag bt\ntagger T <t@e> 1700000000 +0000\n\nblob tag\n")
}

fn build_cf_f1_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create F1 tempdir");
    let path = dir.path().to_path_buf();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha1"], &path),
        "F1 init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], &path),
        "F1 user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], &path),
        "F1 user.email",
    );
    std::fs::write(path.join("hello"), b"Hello World").expect("write hello");
    std::fs::write(path.join("first.t"), b"first\n").expect("write first.t");
    std::fs::create_dir_all(path.join("sub")).expect("mkdir sub");
    std::fs::write(path.join("sub/x"), b"x\n").expect("write sub/x");
    std::fs::write(path.join("commit is"), b"is\n").expect("write commit is");
    assert_cli_success(
        &run_libra_command(&["add", "hello", "first.t", "sub/x", "commit is"], &path),
        "F1 add",
    );
    std::fs::write(path.join("path with spaces"), b"Hello World").expect("write path with spaces");
    assert_cli_success(
        &run_libra_command(
            &["update-index", "--add", "--chmod=+x", "path with spaces"],
            &path,
        ),
        "F1 update-index path with spaces",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Initial"], &path),
        "F1 commit Initial",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "Initial"], &path),
        "F1 tag Initial",
    );
    assert_cli_success(&run_libra_command(&["tag", "first"], &path), "F1 tag first");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "annotated msg", "ann"], &path),
        "F1 tag ann",
    );
    std::fs::write(path.join("first.t"), b"first\ntwo\n").expect("append first.t");
    assert_cli_success(
        &run_libra_command(&["add", "first.t"], &path),
        "F1 add first.t",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second"], &path),
        "F1 commit second",
    );
    let tag_payload = cf_f1_tag_payload();
    let tag_out = run_libra_with_stdin_bytes(
        &path,
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        tag_payload.as_bytes(),
    );
    assert_cli_success(&tag_out, "F1 hash-object TAGBLOB");
    dir
}

fn cf_run_with_open_stdin(argv: &[String], cwd: &std::path::Path) -> std::process::ExitStatus {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    let home = cwd.join(".libra-test-home");
    std::fs::create_dir_all(&home).expect("create isolated home");
    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(argv)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system-config.db"))
        .env("LIBRA_TEST", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra with open stdin");

    // Keep `_stdin_guard` open without writing a single byte so any command that
    // blocks reading stdin would time out instead of exiting promptly.
    let _stdin_guard = child.stdin.take();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().expect("poll child status") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "timed out waiting for {:?} to exit with open stdin (command blocked on stdin)",
                argv
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn cf_run_bytes(argv: &[String], cwd: &std::path::Path, stdin: &[u8]) -> std::process::Output {
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    run_libra_with_stdin_bytes(cwd, &refs, stdin)
}

fn cf_prepend_flag(flag: &str, argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len() + 1);
    out.push(flag.to_string());
    out.extend(argv.iter().cloned());
    out
}

/// Module-local refusal gate macro per GC-CF-05 (`issues/537.md`).
macro_rules! cat_file_refusal_gates {
    (
        base
        msg_fn = $msg_fn:ident,
        code_fn = $code_fn:ident,
        exit_fn = $exit_fn:ident,
        stdout_fn = $stdout_fn:ident,
        json_fn = $json_fn:ident,
        machine_lines_fn = $machine_lines_fn:ident,
        machine_json_fn = $machine_json_fn:ident;
        prefix = $prefix:expr,
        severity = $severity:expr,
        code = $code:expr,
        exit_code = $exit_code:expr,
        stdin = $stdin:expr,
        build = $build:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().next().unwrap_or(""),
                format!("{}: {}", $prefix, msg),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().nth(1).unwrap_or(""),
                format!("Error-Code: {}", $code),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            assert_eq!(
                out.status.code(),
                Some($exit_code),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let json_argv = cf_prepend_flag("--json", &argv);
            let out = cf_run_bytes(&json_argv, &f1.path, $stdin);
            let actual: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |err| {
                    panic!(
                        "expected valid JSON on stderr ({err}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": "cli",
                "exit_code": $exit_code,
                "severity": $severity,
                "message": msg,
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let machine_argv = cf_prepend_flag("--machine", &argv);
            let out = cf_run_bytes(&machine_argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected exactly one line on --machine stderr, got: {stderr:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let machine_argv = cf_prepend_flag("--machine", &argv);
            let out = cf_run_bytes(&machine_argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|err| {
                panic!("expected valid JSON on --machine stderr ({err}): {line:?}")
            });
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": "cli",
                "exit_code": $exit_code,
                "severity": $severity,
                "message": msg,
            });
            assert_eq!(actual, expected);
        }
    };

    (
        batch
        msg_fn = $msg_fn:ident,
        code_fn = $code_fn:ident,
        exit_fn = $exit_fn:ident,
        stdout_fn = $stdout_fn:ident,
        json_fn = $json_fn:ident,
        machine_lines_fn = $machine_lines_fn:ident,
        machine_json_fn = $machine_json_fn:ident,
        open_stdin_fn = $open_stdin_fn:ident,
        eof_stdin_fn = $eof_stdin_fn:ident;
        prefix = $prefix:expr,
        severity = $severity:expr,
        code = $code:expr,
        exit_code = $exit_code:expr,
        stdin = $stdin:expr,
        build = $build:expr
    ) => {
        cat_file_refusal_gates!(
            base
            msg_fn = $msg_fn,
            code_fn = $code_fn,
            exit_fn = $exit_fn,
            stdout_fn = $stdout_fn,
            json_fn = $json_fn,
            machine_lines_fn = $machine_lines_fn,
            machine_json_fn = $machine_json_fn;
            prefix = $prefix,
            severity = $severity,
            code = $code,
            exit_code = $exit_code,
            stdin = $stdin,
            build = $build
        );

        #[test]
        #[allow(non_snake_case)]
        fn $open_stdin_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let status = cf_run_with_open_stdin(&argv, &f1.path);
            assert_eq!(status.code(), Some($exit_code));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $eof_stdin_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, b"");
            assert_eq!(
                out.status.code(),
                Some($exit_code),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    };

    (
        x
        msg_fn = $msg_fn:ident,
        code_fn = $code_fn:ident,
        exit_fn = $exit_fn:ident,
        stdout_fn = $stdout_fn:ident,
        json_fn = $json_fn:ident,
        machine_lines_fn = $machine_lines_fn:ident,
        machine_json_fn = $machine_json_fn:ident,
        hint_fn = $hint_fn:ident;
        hint = $hint:expr,
        stdin = $stdin:expr,
        build = $build:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().next().unwrap_or(""),
                format!("error: {msg}"),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().nth(1).unwrap_or(""),
                "Error-Code: LBR-UNSUPPORTED-001",
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let json_argv = cf_prepend_flag("--json", &argv);
            let out = cf_run_bytes(&json_argv, &f1.path, $stdin);
            let actual: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |err| {
                    panic!(
                        "expected valid JSON on stderr ({err}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 128,
                "severity": "error",
                "message": msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let machine_argv = cf_prepend_flag("--machine", &argv);
            let out = cf_run_bytes(&machine_argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected exactly one line on --machine stderr, got: {stderr:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let f1 = cf_f1_repo();
            let (argv, msg): (Vec<String>, String) = ($build)(&f1);
            let machine_argv = cf_prepend_flag("--machine", &argv);
            let out = cf_run_bytes(&machine_argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|err| {
                panic!("expected valid JSON on --machine stderr ({err}): {line:?}")
            });
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 128,
                "severity": "error",
                "message": msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, $stdin);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_line = format!("Hint: {}", $hint);
            assert_eq!(
                stderr.lines().filter(|line| *line == expected_line).count(),
                1,
                "expected exactly one `{expected_line}` line in stderr:\n{stderr}"
            );
        }
    };

    (
        xb
        msg_fn = $msg_fn:ident,
        code_fn = $code_fn:ident,
        exit_fn = $exit_fn:ident,
        stdout_fn = $stdout_fn:ident,
        json_fn = $json_fn:ident,
        machine_lines_fn = $machine_lines_fn:ident,
        machine_json_fn = $machine_json_fn:ident,
        hint_fn = $hint_fn:ident,
        open_stdin_fn = $open_stdin_fn:ident,
        eof_stdin_fn = $eof_stdin_fn:ident;
        hint = $hint:expr,
        stdin = $stdin:expr,
        build = $build:expr
    ) => {
        cat_file_refusal_gates!(
            x
            msg_fn = $msg_fn,
            code_fn = $code_fn,
            exit_fn = $exit_fn,
            stdout_fn = $stdout_fn,
            json_fn = $json_fn,
            machine_lines_fn = $machine_lines_fn,
            machine_json_fn = $machine_json_fn,
            hint_fn = $hint_fn;
            hint = $hint,
            stdin = $stdin,
            build = $build
        );

        #[test]
        #[allow(non_snake_case)]
        fn $open_stdin_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let status = cf_run_with_open_stdin(&argv, &f1.path);
            assert_eq!(status.code(), Some(128));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $eof_stdin_fn() {
            let f1 = cf_f1_repo();
            let (argv, _msg): (Vec<String>, String) = ($build)(&f1);
            let out = cf_run_bytes(&argv, &f1.path, b"");
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    };
}

// ── CF-01: 10 refusal gate families (70 tests) ──────────────────────────────

cat_file_refusal_gates!(
    base
    msg_fn = cf01_bad_type__msg,
    code_fn = cf01_bad_type__code,
    exit_fn = cf01_bad_type__exit,
    stdout_fn = cf01_bad_type__stdout,
    json_fn = cf01_bad_type__json,
    machine_lines_fn = cf01_bad_type__machine_lines,
    machine_json_fn = cf01_bad_type__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "bogus".into(), "HEAD".into()],
        "invalid object type \"bogus\"".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_blob_of_commit__msg,
    code_fn = cf01_blob_of_commit__code,
    exit_fn = cf01_blob_of_commit__exit,
    stdout_fn = cf01_blob_of_commit__stdout,
    json_fn = cf01_blob_of_commit__json,
    machine_lines_fn = cf01_blob_of_commit__machine_lines,
    machine_json_fn = cf01_blob_of_commit__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "blob".into(), "HEAD".into()],
        "libra cat-file HEAD: bad file".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_tag_of_commit__msg,
    code_fn = cf01_tag_of_commit__code,
    exit_fn = cf01_tag_of_commit__exit,
    stdout_fn = cf01_tag_of_commit__stdout,
    json_fn = cf01_tag_of_commit__json,
    machine_lines_fn = cf01_tag_of_commit__machine_lines,
    machine_json_fn = cf01_tag_of_commit__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "tag".into(), "HEAD".into()],
        "libra cat-file HEAD: bad file".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_commit_of_blob__msg,
    code_fn = cf01_commit_of_blob__code,
    exit_fn = cf01_commit_of_blob__exit,
    stdout_fn = cf01_commit_of_blob__stdout,
    json_fn = cf01_commit_of_blob__json,
    machine_lines_fn = cf01_commit_of_blob__machine_lines,
    machine_json_fn = cf01_commit_of_blob__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "commit".into(), "HEAD:hello".into()],
        "libra cat-file HEAD:hello: bad file".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_tree_of_tagged_blob__msg,
    code_fn = cf01_tree_of_tagged_blob__code,
    exit_fn = cf01_tree_of_tagged_blob__exit,
    stdout_fn = cf01_tree_of_tagged_blob__stdout,
    json_fn = cf01_tree_of_tagged_blob__json,
    machine_lines_fn = cf01_tree_of_tagged_blob__machine_lines,
    machine_json_fn = cf01_tree_of_tagged_blob__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |f1: &CfF1Repo| (
        vec!["cat-file".into(), "tree".into(), f1.tag_blob.clone()],
        format!("libra cat-file {}: bad file", f1.tag_blob),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_name_before_type__msg,
    code_fn = cf01_name_before_type__code,
    exit_fn = cf01_name_before_type__exit,
    stdout_fn = cf01_name_before_type__stdout,
    json_fn = cf01_name_before_type__json,
    machine_lines_fn = cf01_name_before_type__machine_lines,
    machine_json_fn = cf01_name_before_type__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "bogus".into(), "nope".into()],
        "Not a valid object name nope".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_one_positional__msg,
    code_fn = cf01_one_positional__code,
    exit_fn = cf01_one_positional__exit,
    stdout_fn = cf01_one_positional__stdout,
    json_fn = cf01_one_positional__json,
    machine_lines_fn = cf01_one_positional__machine_lines,
    machine_json_fn = cf01_one_positional__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "HEAD".into()],
        "only two arguments allowed in <type> <object> mode, not 1".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_three_positionals__msg,
    code_fn = cf01_three_positionals__code,
    exit_fn = cf01_three_positionals__exit,
    stdout_fn = cf01_three_positionals__stdout,
    json_fn = cf01_three_positionals__json,
    machine_lines_fn = cf01_three_positionals__machine_lines,
    machine_json_fn = cf01_three_positionals__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "commit".into(), "HEAD".into(), "extra".into()],
        "only two arguments allowed in <type> <object> mode, not 3".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_option_too_many__msg,
    code_fn = cf01_option_too_many__code,
    exit_fn = cf01_option_too_many__exit,
    stdout_fn = cf01_option_too_many__stdout,
    json_fn = cf01_option_too_many__json,
    machine_lines_fn = cf01_option_too_many__machine_lines,
    machine_json_fn = cf01_option_too_many__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-t".into(), "HEAD".into(), "extra".into()],
        "too many arguments".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf01_no_arguments__msg,
    code_fn = cf01_no_arguments__code,
    exit_fn = cf01_no_arguments__exit,
    stdout_fn = cf01_no_arguments__stdout,
    json_fn = cf01_no_arguments__json,
    machine_lines_fn = cf01_no_arguments__machine_lines,
    machine_json_fn = cf01_no_arguments__machine_json;
    prefix = "error",
    severity = "error",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into()],
        "<object> is required for Git object modes".into(),
    )
);

// ── CF-01: 8 integration success gates ──────────────────────────────────────

#[test]
fn cf01_commit_head_raw() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "commit", "HEAD"], &f1.path);
    assert_cli_success(&raw, "cf01_commit_head_raw");
    let pretty = run_libra_command(&["cat-file", "-p", "HEAD"], &f1.path);
    assert_cli_success(&pretty, "cat-file -p HEAD");
    assert_eq!(raw.stdout, pretty.stdout);
}

#[test]
fn cf01_commit_lightweight_tag() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "commit", "Initial"], &f1.path);
    assert_cli_success(&raw, "cf01_commit_lightweight_tag");
    let pretty = run_libra_command(&["cat-file", "-p", "Initial"], &f1.path);
    assert_cli_success(&pretty, "cat-file -p Initial");
    assert_eq!(raw.stdout, pretty.stdout);
}

#[test]
fn cf01_tag_raw() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "tag", "ann"], &f1.path);
    assert_cli_success(&raw, "cf01_tag_raw");
    let batch = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch"], b"ann\n");
    assert_cli_success(&batch, "cat-file --batch ann");
    let newline_idx = batch
        .stdout
        .iter()
        .position(|&b| b == b'\n')
        .expect("batch header newline");
    let body = &batch.stdout[newline_idx + 1..];
    let body = body.strip_suffix(b"\n").expect("batch trailing newline");
    assert_eq!(raw.stdout, body);
}

#[test]
fn cf01_commit_peels_tag() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "commit", "ann"], &f1.path);
    assert_cli_success(&raw, "cf01_commit_peels_tag");
    let pretty = run_libra_command(&["cat-file", "-p", "ann^{commit}"], &f1.path);
    assert_cli_success(&pretty, "cat-file -p ann^{commit}");
    assert_eq!(raw.stdout, pretty.stdout);
}

#[test]
fn cf01_tree_raw() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "tree", "HEAD"], &f1.path);
    assert_cli_success(&raw, "cf01_tree_raw");
    let expected =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], &f1.path).stdout)
            .trim()
            .to_string();
    let computed = git_internal::hash::ObjectHash::from_type_and_data(
        git_internal::internal::object::types::ObjectType::Tree,
        &raw.stdout,
    )
    .to_string();
    assert_eq!(computed, expected);
}

#[test]
fn cf01_blob_path_with_space() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "blob", "HEAD:commit is"], &f1.path);
    assert_cli_success(&raw, "cf01_blob_path_with_space");
    assert_eq!(raw.stdout, b"is\n");
}

#[test]
fn cf01_blob_through_tag() {
    let f1 = cf_f1_repo();
    let raw = run_libra_command(&["cat-file", "blob", &f1.tag_blob], &f1.path);
    assert_cli_success(&raw, "cf01_blob_through_tag");
    assert_eq!(raw.stdout, b"Hello World");
}

#[test]
fn cf01_json_raw_envelope() {
    use base64::Engine as _;

    let f1 = cf_f1_repo();
    let out = run_libra_command(&["--json", "cat-file", "commit", "HEAD"], &f1.path);
    assert_cli_success(&out, "cf01_json_raw_envelope");
    let head_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let pretty = run_libra_command(&["cat-file", "-p", "HEAD"], &f1.path);
    assert_cli_success(&pretty, "cat-file -p HEAD");
    let json = parse_json_stdout(&out);
    let expected_data = serde_json::json!({
        "mode": "raw",
        "object": "HEAD",
        "object_type": "commit",
        "hash": head_oid,
        "size": pretty.stdout.len(),
        "content_base64": base64::engine::general_purpose::STANDARD.encode(&pretty.stdout),
    });
    assert_eq!(json["data"], expected_data);
}

// ── CF-02: 4 U-type + 4 Ub-type refusal gate families (64 tests) + 1 success ──

cat_file_refusal_gates!(
    base
    msg_fn = cf02_e_missing__msg,
    code_fn = cf02_e_missing__code,
    exit_fn = cf02_e_missing__exit,
    stdout_fn = cf02_e_missing__stdout,
    json_fn = cf02_e_missing__json,
    machine_lines_fn = cf02_e_missing__machine_lines,
    machine_json_fn = cf02_e_missing__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-e".into()],
        "<object> required with '-e'".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf02_p_missing__msg,
    code_fn = cf02_p_missing__code,
    exit_fn = cf02_p_missing__exit,
    stdout_fn = cf02_p_missing__stdout,
    json_fn = cf02_p_missing__json,
    machine_lines_fn = cf02_p_missing__machine_lines,
    machine_json_fn = cf02_p_missing__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-p".into()],
        "<object> required with '-p'".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf02_t_missing__msg,
    code_fn = cf02_t_missing__code,
    exit_fn = cf02_t_missing__exit,
    stdout_fn = cf02_t_missing__stdout,
    json_fn = cf02_t_missing__json,
    machine_lines_fn = cf02_t_missing__machine_lines,
    machine_json_fn = cf02_t_missing__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-t".into()],
        "<object> required with '-t'".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf02_s_missing__msg,
    code_fn = cf02_s_missing__code,
    exit_fn = cf02_s_missing__exit,
    stdout_fn = cf02_s_missing__stdout,
    json_fn = cf02_s_missing__json,
    machine_lines_fn = cf02_s_missing__machine_lines,
    machine_json_fn = cf02_s_missing__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-s".into()],
        "<object> required with '-s'".into(),
    )
);

cat_file_refusal_gates!(
    batch
    msg_fn = cf02_batch_check_arg__msg,
    code_fn = cf02_batch_check_arg__code,
    exit_fn = cf02_batch_check_arg__exit,
    stdout_fn = cf02_batch_check_arg__stdout,
    json_fn = cf02_batch_check_arg__json,
    machine_lines_fn = cf02_batch_check_arg__machine_lines,
    machine_json_fn = cf02_batch_check_arg__machine_json,
    open_stdin_fn = cf02_batch_check_arg__open_stdin,
    eof_stdin_fn = cf02_batch_check_arg__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-check".into(), "HEAD".into()],
        "batch modes take no arguments".into(),
    )
);

cat_file_refusal_gates!(
    batch
    msg_fn = cf02_batch_arg__msg,
    code_fn = cf02_batch_arg__code,
    exit_fn = cf02_batch_arg__exit,
    stdout_fn = cf02_batch_arg__stdout,
    json_fn = cf02_batch_arg__json,
    machine_lines_fn = cf02_batch_arg__machine_lines,
    machine_json_fn = cf02_batch_arg__machine_json,
    open_stdin_fn = cf02_batch_arg__open_stdin,
    eof_stdin_fn = cf02_batch_arg__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch".into(), "HEAD".into()],
        "batch modes take no arguments".into(),
    )
);

cat_file_refusal_gates!(
    batch
    msg_fn = cf02_batch_command_arg__msg,
    code_fn = cf02_batch_command_arg__code,
    exit_fn = cf02_batch_command_arg__exit,
    stdout_fn = cf02_batch_command_arg__stdout,
    json_fn = cf02_batch_command_arg__json,
    machine_lines_fn = cf02_batch_command_arg__machine_lines,
    machine_json_fn = cf02_batch_command_arg__machine_json,
    open_stdin_fn = cf02_batch_command_arg__open_stdin,
    eof_stdin_fn = cf02_batch_command_arg__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into(), "HEAD".into()],
        "batch modes take no arguments".into(),
    )
);

cat_file_refusal_gates!(
    batch
    msg_fn = cf02_all_objects_arg__msg,
    code_fn = cf02_all_objects_arg__code,
    exit_fn = cf02_all_objects_arg__exit,
    stdout_fn = cf02_all_objects_arg__stdout,
    json_fn = cf02_all_objects_arg__json,
    machine_lines_fn = cf02_all_objects_arg__machine_lines,
    machine_json_fn = cf02_all_objects_arg__machine_json,
    open_stdin_fn = cf02_all_objects_arg__open_stdin,
    eof_stdin_fn = cf02_all_objects_arg__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec![
            "cat-file".into(),
            "--batch-check".into(),
            "--batch-all-objects".into(),
            "HEAD".into(),
        ],
        "batch modes take no arguments".into(),
    )
);

#[test]
fn cf02_batch_without_arg() {
    let f1 = cf_f1_repo();
    let head_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let size =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b"HEAD\n");
    assert_cli_success(&out, "cf02_batch_without_arg");
    assert_eq!(
        out.stdout,
        format!("{head_oid} commit {size}\n").into_bytes()
    );
}

// ── CF-06: buffering options & batch modifier validation (36 integration gates) ──

cat_file_refusal_gates!(
    base
    msg_fn = cf06_buffer_without_batch__msg,
    code_fn = cf06_buffer_without_batch__code,
    exit_fn = cf06_buffer_without_batch__exit,
    stdout_fn = cf06_buffer_without_batch__stdout,
    json_fn = cf06_buffer_without_batch__json,
    machine_lines_fn = cf06_buffer_without_batch__machine_lines,
    machine_json_fn = cf06_buffer_without_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--buffer".into(), "-p".into(), "HEAD".into()],
        "'--buffer' requires a batch mode".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf06_no_buffer_without_batch__msg,
    code_fn = cf06_no_buffer_without_batch__code,
    exit_fn = cf06_no_buffer_without_batch__exit,
    stdout_fn = cf06_no_buffer_without_batch__stdout,
    json_fn = cf06_no_buffer_without_batch__json,
    machine_lines_fn = cf06_no_buffer_without_batch__machine_lines,
    machine_json_fn = cf06_no_buffer_without_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--no-buffer".into(), "-p".into(), "HEAD".into()],
        "'--buffer' requires a batch mode".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf06_all_objects_without_batch__msg,
    code_fn = cf06_all_objects_without_batch__code,
    exit_fn = cf06_all_objects_without_batch__exit,
    stdout_fn = cf06_all_objects_without_batch__stdout,
    json_fn = cf06_all_objects_without_batch__json,
    machine_lines_fn = cf06_all_objects_without_batch__machine_lines,
    machine_json_fn = cf06_all_objects_without_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-all-objects".into()],
        "'--batch-all-objects' requires a batch mode".into(),
    )
);

#[test]
fn plm02_batch_all_objects_with_batch_command() {
    let f1 = cf_f1_repo();
    let expected = run_libra_command(
        &["cat-file", "--batch-all-objects", "--batch-check"],
        &f1.path,
    );
    assert_cli_success(&expected, "baseline --batch-all-objects --batch-check");
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-all-objects", "--batch-command"],
        b"info HEAD\n",
    );
    assert_cli_success(&out, "plm02_batch_all_objects_with_batch_command");
    assert_eq!(out.stdout, expected.stdout);
}

#[test]
fn cf06_no_buffer_contents() {
    let f1 = cf_f1_repo();
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "--no-buffer"],
        b"contents HEAD:hello\n",
    );
    assert_cli_success(&out, "cf06_no_buffer_contents");
    assert_eq!(
        out.stdout,
        format!("{blob_oid} blob 11\nHello World\n").into_bytes()
    );
}

#[test]
fn cf06_no_buffer_info() {
    let f1 = cf_f1_repo();
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "--no-buffer"],
        b"info HEAD:hello\n",
    );
    assert_cli_success(&out, "cf06_no_buffer_info");
    assert_eq!(out.stdout, format!("{blob_oid} blob 11\n").into_bytes());
}

#[test]
fn cf06_no_buffer_last_wins() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "--buffer", "--no-buffer"],
        b"flush\n",
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: flush is only for --buffer mode",
        "stderr={stderr}"
    );
}

#[test]
fn cf06_buffer_last_wins() {
    let f1 = cf_f1_repo();
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "--no-buffer", "--buffer"],
        b"info HEAD:hello\nflush\n",
    );
    assert_cli_success(&out, "cf06_buffer_last_wins");
    assert_eq!(out.stdout, format!("{blob_oid} blob 11\n").into_bytes());
}

#[test]
fn cf06_no_buffer_batch_check() {
    let f1 = cf_f1_repo();
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "--no-buffer"],
        b"HEAD:hello\n",
    );
    assert_cli_success(&out, "cf06_no_buffer_batch_check");
    assert_eq!(out.stdout, format!("{blob_oid} blob 11\n").into_bytes());
}

// ── CF-07: -z / -Z NUL-terminated batch I/O (22 integration gates) ──────────

/// Fixture F3 (GC-CF-04): F1 plus a tree containing an entry whose path has an
/// embedded LF (`newline\nembedded`) pointing to the empty blob.
fn cf_f3_tree() -> (CfF1Repo, String, String) {
    let f1 = cf_f1_repo();
    let hash_out = run_libra_with_stdin_bytes(&f1.path, &["hash-object", "-w", "--stdin"], b"");
    assert_cli_success(&hash_out, "hash-object empty blob");
    let empty_blob = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
    let cacheinfo = format!("100644,{empty_blob},newline\nembedded");
    assert_cli_success(
        &run_libra_command(
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
            &f1.path,
        ),
        "update-index newline path",
    );
    let tree_out = run_libra_command(&["write-tree"], &f1.path);
    assert_cli_success(&tree_out, "write-tree F3");
    let nl_tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
    (f1, nl_tree, empty_blob)
}

cat_file_refusal_gates!(
    base
    msg_fn = cf07_z_without_batch__msg,
    code_fn = cf07_z_without_batch__code,
    exit_fn = cf07_z_without_batch__exit,
    stdout_fn = cf07_z_without_batch__stdout,
    json_fn = cf07_z_without_batch__json,
    machine_lines_fn = cf07_z_without_batch__machine_lines,
    machine_json_fn = cf07_z_without_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-z".into(), "-p".into(), "HEAD".into()],
        "'-z' requires a batch mode".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf07_Z_without_batch__msg,
    code_fn = cf07_Z_without_batch__code,
    exit_fn = cf07_Z_without_batch__exit,
    stdout_fn = cf07_Z_without_batch__stdout,
    json_fn = cf07_Z_without_batch__json,
    machine_lines_fn = cf07_Z_without_batch__machine_lines,
    machine_json_fn = cf07_Z_without_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-Z".into(), "commit".into(), "HEAD".into()],
        "'-Z' requires a batch mode".into(),
    )
);

#[test]
fn cf07_z_batch_check() {
    let f1 = cf_f1_repo();
    let h = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let s =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "-z"],
        b"HEAD\0HEAD:hello\0nope\0",
    );
    assert_cli_success(&out, "cf07_z_batch_check");
    assert_eq!(
        out.stdout,
        format!("{h} commit {s}\n{b} blob 11\nnope missing\n").into_bytes()
    );
}

#[test]
#[allow(non_snake_case)]
fn cf07_Z_batch_check() {
    let f1 = cf_f1_repo();
    let h = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let s =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "-Z"],
        b"HEAD\0HEAD:hello\0nope\0",
    );
    assert_cli_success(&out, "cf07_Z_batch_check");
    assert_eq!(
        out.stdout,
        format!("{h} commit {s}\0{b} blob 11\0nope missing\0").into_bytes()
    );
}

#[test]
#[allow(non_snake_case)]
fn cf07_Z_batch() {
    let f1 = cf_f1_repo();
    let h = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let s =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let c = run_libra_command(&["cat-file", "-p", "HEAD"], &f1.path).stdout;
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch", "-Z"],
        b"HEAD\0HEAD:hello\0",
    );
    assert_cli_success(&out, "cf07_Z_batch");
    let mut expected = format!("{h} commit {s}\0").into_bytes();
    expected.extend_from_slice(&c);
    expected.extend_from_slice(format!("\0{b} blob 11\0Hello World\0").as_bytes());
    assert_eq!(out.stdout, expected);
}

#[test]
fn cf07_z_batch_command() {
    let f1 = cf_f1_repo();
    let h = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let s =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "-z"],
        b"info HEAD\0contents HEAD:hello\0",
    );
    assert_cli_success(&out, "cf07_z_batch_command");
    assert_eq!(
        out.stdout,
        format!("{h} commit {s}\n{b} blob 11\nHello World\n").into_bytes()
    );
}

#[test]
#[allow(non_snake_case)]
fn cf07_Z_batch_command() {
    let f1 = cf_f1_repo();
    let h = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let s =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command", "-Z"],
        b"info HEAD\0contents HEAD:hello\0",
    );
    assert_cli_success(&out, "cf07_Z_batch_command");
    assert_eq!(
        out.stdout,
        format!("{h} commit {s}\0{b} blob 11\0Hello World\0").into_bytes()
    );
}

#[test]
#[allow(non_snake_case)]
fn cf07_Z_wins_over_z() {
    let f1 = cf_f1_repo();
    let b =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], &f1.path).stdout)
            .trim()
            .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "-z", "-Z"],
        b"HEAD:hello\0",
    );
    assert_cli_success(&out, "cf07_Z_wins_over_z");
    assert_eq!(out.stdout, format!("{b} blob 11\0").into_bytes());
}

#[test]
fn cf07_z_embedded_newline() {
    let (f1, nl_tree, empty_blob) = cf_f3_tree();
    let stdin = format!("{nl_tree}:newline\nembedded");
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "-z"],
        stdin.as_bytes(),
    );
    assert_cli_success(&out, "cf07_z_embedded_newline");
    assert_eq!(out.stdout, format!("{empty_blob} blob 0\n").into_bytes());
}

#[test]
#[allow(non_snake_case)]
fn cf07_Z_embedded_newline() {
    let (f1, nl_tree, empty_blob) = cf_f3_tree();
    let stdin = format!("{nl_tree}:newline\nembedded");
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check", "-Z"],
        stdin.as_bytes(),
    );
    assert_cli_success(&out, "cf07_Z_embedded_newline");
    assert_eq!(out.stdout, format!("{empty_blob} blob 0\0").into_bytes());
}

// ── CF-03: <rev>:./<path> relative tree path (22 command_test gates) ────────

cat_file_refusal_gates!(
    base
    msg_fn = cf03_escape_root__msg,
    code_fn = cf03_escape_root__code,
    exit_fn = cf03_escape_root__exit,
    stdout_fn = cf03_escape_root__stdout,
    json_fn = cf03_escape_root__json,
    machine_lines_fn = cf03_escape_root__machine_lines,
    machine_json_fn = cf03_escape_root__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-p".into(), "HEAD:../hello".into()],
        "Not a valid object name HEAD:../hello".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf03_inner_dot__msg,
    code_fn = cf03_inner_dot__code,
    exit_fn = cf03_inner_dot__exit,
    stdout_fn = cf03_inner_dot__stdout,
    json_fn = cf03_inner_dot__json,
    machine_lines_fn = cf03_inner_dot__machine_lines,
    machine_json_fn = cf03_inner_dot__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-003",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "-p".into(), "HEAD:sub/./x".into()],
        "Not a valid object name HEAD:sub/./x".into(),
    )
);

#[test]
fn cf03_dot_slash_root() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["cat-file", "-p", "HEAD:./first.t"], &f1.path);
    assert_cli_success(&out, "cf03_dot_slash_root");
    assert_eq!(out.stdout, b"first\ntwo\n");
}

#[test]
fn cf03_dot_slash_subdir() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["cat-file", "-p", "HEAD:./x"], &f1.path.join("sub"));
    assert_cli_success(&out, "cf03_dot_slash_subdir");
    assert_eq!(out.stdout, b"x\n");
}

#[test]
fn cf03_dotdot_subdir() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["cat-file", "-p", "HEAD:../hello"], &f1.path.join("sub"));
    assert_cli_success(&out, "cf03_dotdot_subdir");
    assert_eq!(out.stdout, b"Hello World");
}

#[test]
fn cf03_dot_slash_is_dir_tree() {
    let f1 = cf_f1_repo();
    let expected = run_libra_command(&["rev-parse", "HEAD:sub"], &f1.path);
    assert_cli_success(&expected, "rev-parse HEAD:sub");
    let actual = run_libra_command(&["rev-parse", "HEAD:./"], &f1.path.join("sub"));
    assert_cli_success(&actual, "rev-parse HEAD:./ in sub");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn cf03_type_mode_relative() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["cat-file", "blob", "first:./first.t"], &f1.path);
    assert_cli_success(&out, "cf03_type_mode_relative");
    assert_eq!(out.stdout, b"first\n");
}

#[test]
fn cf03_tree_path_with_spaces_exists() {
    let f1 = cf_f1_repo();
    let tree = run_libra_command(&["rev-parse", "HEAD^{tree}"], &f1.path);
    assert_cli_success(&tree, "rev-parse HEAD^{tree}");
    let spec = format!(
        "{}:path with spaces",
        String::from_utf8_lossy(&tree.stdout).trim()
    );
    let out = run_libra_command(&["cat-file", "-e", &spec], &f1.path);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn cf03_tree_path_with_spaces_content() {
    let f1 = cf_f1_repo();
    let tree = run_libra_command(&["rev-parse", "HEAD^{tree}"], &f1.path);
    assert_cli_success(&tree, "rev-parse HEAD^{tree}");
    let spec = format!(
        "{}:path with spaces",
        String::from_utf8_lossy(&tree.stdout).trim()
    );
    let out = run_libra_command(&["cat-file", "-p", &spec], &f1.path);
    assert_cli_success(&out, "cf03_tree_path_with_spaces_content");
    assert_eq!(out.stdout, b"Hello World");
}

#[test]
fn cf03_other_consumer_not_enabled() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["read-tree", "HEAD:./sub"], &f1.path);
    assert!(
        !out.status.success(),
        "read-tree must reject relative tree path when not opted in"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first_line = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first_line, "fatal: not a valid tree-ish 'HEAD:./sub': invalid tree path in 'HEAD:./sub'",
        "stderr:\n{stderr}"
    );
}

// ── CF-04: batch input framing (5 integration gates) ────────────────────────

#[test]
fn cf04_empty_line_batch_check() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b"\n");
    assert_cli_success(&out, "cf04_empty_line_batch_check");
    assert_eq!(out.stdout, b" missing\n");
}

#[test]
fn cf04_empty_line_batch() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch"], b"\n");
    assert_cli_success(&out, "cf04_empty_line_batch");
    assert_eq!(out.stdout, b" missing\n");
}

#[test]
fn cf04_trailing_space_kept() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b"HEAD \n");
    assert_cli_success(&out, "cf04_trailing_space_kept");
    assert_eq!(out.stdout, b"HEAD  missing\n");
}

#[test]
fn cf04_leading_space_kept() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b"  HEAD\n");
    assert_cli_success(&out, "cf04_leading_space_kept");
    assert_eq!(out.stdout, b"  HEAD missing\n");
}

#[test]
fn cf04_whole_line_is_name() {
    let f1 = cf_f1_repo();
    let payload = b"space content\n";
    std::fs::write(f1.path.join("white space"), payload).expect("write white space");
    assert_cli_success(
        &run_libra_command(&["add", "white space"], &f1.path),
        "add white space",
    );
    let rev = run_libra_command(&["rev-parse", ":white space"], &f1.path);
    assert_cli_success(&rev, "rev-parse :white space");
    let oid = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    let out =
        run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b":white space\n");
    assert_cli_success(&out, "cf04_whole_line_is_name");
    assert_eq!(
        out.stdout,
        format!("{oid} blob {}\n", payload.len()).into_bytes()
    );
}

// ── CF-05: --batch-command input validation & verbatim args (52 integration gates) ──

cat_file_refusal_gates!(
    base
    msg_fn = cf05_empty_command__msg,
    code_fn = cf05_empty_command__code,
    exit_fn = cf05_empty_command__exit,
    stdout_fn = cf05_empty_command__stdout,
    json_fn = cf05_empty_command__json,
    machine_lines_fn = cf05_empty_command__machine_lines,
    machine_json_fn = cf05_empty_command__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "empty command in input".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_whitespace_before__msg,
    code_fn = cf05_whitespace_before__code,
    exit_fn = cf05_whitespace_before__exit,
    stdout_fn = cf05_whitespace_before__stdout,
    json_fn = cf05_whitespace_before__json,
    machine_lines_fn = cf05_whitespace_before__machine_lines,
    machine_json_fn = cf05_whitespace_before__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b" info HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "whitespace before command: ' info HEAD'".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_unknown_command__msg,
    code_fn = cf05_unknown_command__code,
    exit_fn = cf05_unknown_command__exit,
    stdout_fn = cf05_unknown_command__stdout,
    json_fn = cf05_unknown_command__json,
    machine_lines_fn = cf05_unknown_command__machine_lines,
    machine_json_fn = cf05_unknown_command__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"unknown_command\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "unknown command: 'unknown_command'".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_info_requires_args__msg,
    code_fn = cf05_info_requires_args__code,
    exit_fn = cf05_info_requires_args__exit,
    stdout_fn = cf05_info_requires_args__stdout,
    json_fn = cf05_info_requires_args__json,
    machine_lines_fn = cf05_info_requires_args__machine_lines,
    machine_json_fn = cf05_info_requires_args__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"info\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "info requires arguments".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_contents_requires_args__msg,
    code_fn = cf05_contents_requires_args__code,
    exit_fn = cf05_contents_requires_args__exit,
    stdout_fn = cf05_contents_requires_args__stdout,
    json_fn = cf05_contents_requires_args__json,
    machine_lines_fn = cf05_contents_requires_args__machine_lines,
    machine_json_fn = cf05_contents_requires_args__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"contents\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "contents requires arguments".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_flush_takes_no_args__msg,
    code_fn = cf05_flush_takes_no_args__code,
    exit_fn = cf05_flush_takes_no_args__exit,
    stdout_fn = cf05_flush_takes_no_args__stdout,
    json_fn = cf05_flush_takes_no_args__json,
    machine_lines_fn = cf05_flush_takes_no_args__machine_lines,
    machine_json_fn = cf05_flush_takes_no_args__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"flush arg\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into(), "--buffer".into()],
        "flush takes no arguments".into(),
    )
);

cat_file_refusal_gates!(
    base
    msg_fn = cf05_flush_unbuffered__msg,
    code_fn = cf05_flush_unbuffered__code,
    exit_fn = cf05_flush_unbuffered__exit,
    stdout_fn = cf05_flush_unbuffered__stdout,
    json_fn = cf05_flush_unbuffered__json,
    machine_lines_fn = cf05_flush_unbuffered__machine_lines,
    machine_json_fn = cf05_flush_unbuffered__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"flush\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-command".into()],
        "flush is only for --buffer mode".into(),
    )
);

#[test]
fn cf05_arg_keeps_spaces() {
    let f1 = cf_f1_repo();
    let out =
        run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-command"], b"info  HEAD\n");
    assert_cli_success(&out, "cf05_arg_keeps_spaces");
    assert_eq!(out.stdout, b" HEAD missing\n");
}

#[test]
fn cf05_arg_is_remainder() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command"],
        b"info HEAD extra\n",
    );
    assert_cli_success(&out, "cf05_arg_is_remainder");
    assert_eq!(out.stdout, b"HEAD extra missing\n");
}

#[test]
fn cf05_prior_lines_flushed() {
    let f1 = cf_f1_repo();
    let head = run_libra_command(&["rev-parse", "HEAD"], &f1.path);
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let size_out = run_libra_command(&["cat-file", "-s", "HEAD"], &f1.path);
    assert_cli_success(&size_out, "cat-file -s HEAD");
    let size = String::from_utf8_lossy(&size_out.stdout).trim().to_string();

    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command"],
        b"info HEAD\nbogus\n",
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on bogus command, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout,
        format!("{head_oid} commit {size}\n").into_bytes()
    );
}

// ── CF-09: --follow-symlinks / --no-follow-symlinks (37 integration gates) ──

struct CfF2Repo {
    f1: CfF1Repo,
    link_tree: String,
    hello_oid: String,
    sub_oid: String,
    sub_size: String,
    x_oid: String,
    samelink_oid: String,
}

fn cf_hash_blob(repo: &std::path::Path, data: &[u8]) -> String {
    let out = run_libra_with_stdin_bytes(repo, &["hash-object", "-w", "--stdin"], data);
    assert_cli_success(&out, "hash-object -w --stdin");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn cf_stage_symlink_cacheinfo(repo: &std::path::Path, path: &str, target: &str) {
    let oid = cf_hash_blob(repo, target.as_bytes());
    let spec = format!("120000,{oid},{path}");
    let out = run_libra_command(&["update-index", "--add", "--cacheinfo", &spec], repo);
    assert_cli_success(&out, &format!("update-index --cacheinfo {spec}"));
}

/// Fixture F2 (GC-CF-04): F1 plus committed non-looping symlinks and an
/// index-only `LINKTREE` containing `loop1`/`loop2` and the 45-link chain
/// `c1 -> c2 -> ... -> c45 -> hello`.
fn cf_f2_repo() -> CfF2Repo {
    let f1 = cf_f1_repo();
    let repo = &f1.path;

    let committed_links = [
        ("samelink", "hello"),
        ("link2", "samelink"),
        ("dirlink", "sub"),
        ("broken", "missing"),
        ("outlink", "../outside"),
        ("abslink", "/etc/passwd"),
        ("sub/uplink", "../hello"),
        ("sub/escape", "../../escape"),
        ("sub/escdir", "../../"),
        ("updown", "sub/../../hello"),
    ];

    #[cfg(unix)]
    {
        for (name, target) in committed_links {
            std::os::unix::fs::symlink(target, repo.join(name))
                .unwrap_or_else(|e| panic!("symlink {name} -> {target}: {e}"));
            let out = run_libra_command(&["add", name], repo);
            assert_cli_success(&out, &format!("F2 add {name}"));
        }
    }
    #[cfg(not(unix))]
    {
        for (name, target) in committed_links {
            cf_stage_symlink_cacheinfo(repo, name, target);
        }
    }

    assert_cli_success(
        &run_libra_command(&["commit", "-m", "links"], repo),
        "F2 commit links",
    );

    let hello_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], repo).stdout)
            .trim()
            .to_string();
    let sub_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sub"], repo).stdout)
            .trim()
            .to_string();
    let sub_size =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD:sub"], repo).stdout)
            .trim()
            .to_string();
    let x_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sub/x"], repo).stdout)
            .trim()
            .to_string();
    let samelink_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:samelink"], repo).stdout)
            .trim()
            .to_string();

    // Index-only cyclic links and 45-hop chain (never materialized in worktree).
    cf_stage_symlink_cacheinfo(repo, "loop1", "loop2");
    cf_stage_symlink_cacheinfo(repo, "loop2", "loop1");
    for i in 1..45 {
        cf_stage_symlink_cacheinfo(repo, &format!("c{i}"), &format!("c{}", i + 1));
    }
    cf_stage_symlink_cacheinfo(repo, "c45", "hello");

    let tree_out = run_libra_command(&["write-tree"], repo);
    assert_cli_success(&tree_out, "F2 write-tree LINKTREE");
    let link_tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    CfF2Repo {
        f1,
        link_tree,
        hello_oid,
        sub_oid,
        sub_size,
        x_oid,
        samelink_oid,
    }
}

cat_file_refusal_gates!(
    base
    msg_fn = cf09_requires_batch__msg,
    code_fn = cf09_requires_batch__code,
    exit_fn = cf09_requires_batch__exit,
    stdout_fn = cf09_requires_batch__stdout,
    json_fn = cf09_requires_batch__json,
    machine_lines_fn = cf09_requires_batch__machine_lines,
    machine_json_fn = cf09_requires_batch__machine_json;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"",
    build = |_f1: &CfF1Repo| (
        vec![
            "cat-file".into(),
            "--follow-symlinks".into(),
            "-p".into(),
            "HEAD".into(),
        ],
        "'--follow-symlinks' requires a batch mode".into(),
    )
);

#[test]
fn cf09_same_dir_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:samelink\n",
    );
    assert_cli_success(&out, "cf09_same_dir_link");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\n", f2.hello_oid).into_bytes()
    );
}

#[test]
fn cf09_link_chain() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:link2\n",
    );
    assert_cli_success(&out, "cf09_link_chain");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\n", f2.hello_oid).into_bytes()
    );
}

#[test]
fn cf09_dir_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:dirlink\n",
    );
    assert_cli_success(&out, "cf09_dir_link");
    assert_eq!(
        out.stdout,
        format!("{} tree {}\n", f2.sub_oid, f2.sub_size).into_bytes()
    );
}

#[test]
fn cf09_through_dir_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:dirlink/x\n",
    );
    assert_cli_success(&out, "cf09_through_dir_link");
    assert_eq!(out.stdout, format!("{} blob 2\n", f2.x_oid).into_bytes());
}

#[test]
fn cf09_parent_dir_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:sub/uplink\n",
    );
    assert_cli_success(&out, "cf09_parent_dir_link");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\n", f2.hello_oid).into_bytes()
    );
}

#[test]
fn cf09_dangling() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:broken\n",
    );
    assert_cli_success(&out, "cf09_dangling");
    assert_eq!(out.stdout, b"dangling 11\nHEAD:broken\n");
}

#[test]
fn cf09_loop() {
    let f2 = cf_f2_repo();
    let query = format!("{}:loop1", f2.link_tree);
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        format!("{query}\n").as_bytes(),
    );
    assert_cli_success(&out, "cf09_loop");
    assert_eq!(
        out.stdout,
        format!("loop {}\n{query}\n", query.len()).into_bytes()
    );
}

#[test]
fn cf09_outside_relative() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:outlink\n",
    );
    assert_cli_success(&out, "cf09_outside_relative");
    assert_eq!(out.stdout, b"symlink 10\n../outside\n");
}

#[test]
fn cf09_outside_absolute() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:abslink\n",
    );
    assert_cli_success(&out, "cf09_outside_absolute");
    assert_eq!(out.stdout, b"symlink 11\n/etc/passwd\n");
}

#[test]
fn cf09_outside_nested() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:sub/escape\n",
    );
    assert_cli_success(&out, "cf09_outside_nested");
    assert_eq!(out.stdout, b"symlink 9\n../escape\n");
}

#[test]
fn cf09_outside_trailing_slash() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:sub/escdir\n",
    );
    assert_cli_success(&out, "cf09_outside_trailing_slash");
    assert_eq!(out.stdout, b"symlink 3\n../\n");
}

#[test]
fn cf09_outside_internal_dotdot() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:updown\n",
    );
    assert_cli_success(&out, "cf09_outside_internal_dotdot");
    assert_eq!(out.stdout, b"symlink 8\n../hello\n");
}

#[test]
fn cf09_outside_with_suffix() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:outlink/child\n",
    );
    assert_cli_success(&out, "cf09_outside_with_suffix");
    assert_eq!(out.stdout, b"symlink 16\n../outside/child\n");
}

#[test]
fn cf09_outside_query_trailing_slash() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:outlink/\n",
    );
    assert_cli_success(&out, "cf09_outside_query_trailing_slash");
    assert_eq!(out.stdout, b"symlink 11\n../outside/\n");
}

#[test]
fn cf09_absolute_drops_suffix() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:abslink/x\n",
    );
    assert_cli_success(&out, "cf09_absolute_drops_suffix");
    assert_eq!(out.stdout, b"symlink 11\n/etc/passwd\n");
}

#[test]
fn cf09_trailing_slash_with_suffix() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:sub/escdir/child\n",
    );
    assert_cli_success(&out, "cf09_trailing_slash_with_suffix");
    assert_eq!(out.stdout, b"symlink 9\n..//child\n");
}

#[test]
fn cf09_double_slash_suffix() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:outlink//child\n",
    );
    assert_cli_success(&out, "cf09_double_slash_suffix");
    assert_eq!(out.stdout, b"symlink 17\n../outside//child\n");
}

#[test]
fn cf09_blob_with_trailing_slash() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:samelink/\n",
    );
    assert_cli_success(&out, "cf09_blob_with_trailing_slash");
    assert_eq!(out.stdout, b"notdir 14\nHEAD:samelink/\n");
}

#[test]
fn cf09_dot_after_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:dirlink/./x\n",
    );
    assert_cli_success(&out, "cf09_dot_after_link");
    assert_eq!(out.stdout, b"dangling 16\nHEAD:dirlink/./x\n");
}

#[test]
fn cf09_dot_without_link() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:sub/./x\n",
    );
    assert_cli_success(&out, "cf09_dot_without_link");
    assert_eq!(out.stdout, b"HEAD:sub/./x missing\n");
}

#[test]
fn cf09_forty_links() {
    let f2 = cf_f2_repo();
    let query = format!("{}:c6\n", f2.link_tree);
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        query.as_bytes(),
    );
    assert_cli_success(&out, "cf09_forty_links");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\n", f2.hello_oid).into_bytes()
    );
}

#[test]
fn cf09_forty_one_links_loop() {
    let f2 = cf_f2_repo();
    let query = format!("{}:c5", f2.link_tree);
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        format!("{query}\n").as_bytes(),
    );
    assert_cli_success(&out, "cf09_forty_one_links_loop");
    assert_eq!(
        out.stdout,
        format!("loop {}\n{query}\n", query.len()).into_bytes()
    );
}

#[test]
fn cf09_continues_after_loop() {
    let f2 = cf_f2_repo();
    let loop_q = format!("{}:c5", f2.link_tree);
    let ok_q = format!("{}:hello", f2.link_tree);
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        format!("{loop_q}\n{ok_q}\n").as_bytes(),
    );
    assert_cli_success(&out, "cf09_continues_after_loop");
    assert_eq!(
        out.stdout,
        format!(
            "loop {}\n{loop_q}\n{} blob 11\n",
            loop_q.len(),
            f2.hello_oid
        )
        .into_bytes()
    );
}

#[test]
fn cf09_notdir() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b"HEAD:hello/x\n",
    );
    assert_cli_success(&out, "cf09_notdir");
    assert_eq!(out.stdout, b"notdir 12\nHEAD:hello/x\n");
}

#[test]
fn cf09_index_not_followed() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks"],
        b":samelink\n",
    );
    assert_cli_success(&out, "cf09_index_not_followed");
    assert_eq!(
        out.stdout,
        format!("{} blob 5\n", f2.samelink_oid).into_bytes()
    );
}

#[test]
fn cf09_batch_contents() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch", "--follow-symlinks"],
        b"HEAD:samelink\n",
    );
    assert_cli_success(&out, "cf09_batch_contents");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\nHello World\n", f2.hello_oid).into_bytes()
    );
}

#[test]
fn cf09_batch_command_info() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-command", "--follow-symlinks"],
        b"info HEAD:samelink\n",
    );
    assert_cli_success(&out, "cf09_batch_command_info");
    assert_eq!(
        out.stdout,
        format!("{} blob 11\n", f2.hello_oid).into_bytes()
    );
}

#[test]
#[allow(non_snake_case)]
fn cf09_Z_dangling() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--batch-check", "--follow-symlinks", "-Z"],
        b"HEAD:broken\0HEAD:outlink\0",
    );
    assert_cli_success(&out, "cf09_Z_dangling");
    assert_eq!(
        out.stdout,
        b"dangling 11\0HEAD:broken\0symlink 10\0../outside\0"
    );
}

#[test]
fn cf09_no_follow_last_wins() {
    let f2 = cf_f2_repo();
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &[
            "cat-file",
            "--batch-check",
            "--follow-symlinks",
            "--no-follow-symlinks",
        ],
        b"HEAD:samelink\n",
    );
    assert_cli_success(&out, "cf09_no_follow_last_wins");
    assert_eq!(
        out.stdout,
        format!("{} blob 5\n", f2.samelink_oid).into_bytes()
    );
}

#[test]
fn cf09_no_follow_without_batch() {
    let f2 = cf_f2_repo();
    let expected = run_libra_command(&["cat-file", "-p", "HEAD"], &f2.f1.path);
    assert_cli_success(&expected, "baseline cat-file -p HEAD");
    let out = run_libra_with_stdin_bytes(
        &f2.f1.path,
        &["cat-file", "--no-follow-symlinks", "-p", "HEAD"],
        b"",
    );
    assert_cli_success(&out, "cf09_no_follow_without_batch");
    assert_eq!(out.stdout, expected.stdout);
}

// ============================================================================
// PLM-02 (Issue #537): deferred cat-file options & batch commands
// ============================================================================

cat_file_refusal_gates!(
    batch
    msg_fn = plm02_path_without_filter_or_textconv__msg,
    code_fn = plm02_path_without_filter_or_textconv__code,
    exit_fn = plm02_path_without_filter_or_textconv__exit,
    stdout_fn = plm02_path_without_filter_or_textconv__stdout,
    json_fn = plm02_path_without_filter_or_textconv__json,
    machine_lines_fn = plm02_path_without_filter_or_textconv__machine_lines,
    machine_json_fn = plm02_path_without_filter_or_textconv__machine_json,
    open_stdin_fn = plm02_path_without_filter_or_textconv__open_stdin,
    eof_stdin_fn = plm02_path_without_filter_or_textconv__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 129,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec![
            "cat-file".into(),
            "--path=hello".into(),
            "--batch-check".into(),
        ],
        "'--path=<path|tree-ish>' needs '--filters' or '--textconv'".into(),
    )
);

#[test]
fn plm02_textconv_standalone_path_and_batch_tc3192() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    std::fs::write(p.join(".gitattributes"), "*.conv diff=upcase\n").unwrap();
    std::fs::write(p.join("sample.conv"), "hello world\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "sample.conv"], p),
        "add sample.conv",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add textconv fixture", "--no-verify"], p),
        "commit sample.conv",
    );
    assert_cli_success(
        &run_libra_command(&["config", "diff.upcase.textconv", "tr a-z A-Z <"], p),
        "config diff.upcase.textconv",
    );

    let oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sample.conv"], p).stdout)
            .trim()
            .to_string();

    // Standalone `--textconv <rev>:<path>`.
    let single = run_libra_command(&["cat-file", "--textconv", "HEAD:sample.conv"], p);
    assert_cli_success(&single, "cat-file --textconv HEAD:sample.conv");
    assert_eq!(single.stdout, b"HELLO WORLD\n");

    // Standalone `--textconv --path=<path> <oid>`.
    let with_path = run_libra_command(&["cat-file", "--textconv", "--path=sample.conv", &oid], p);
    assert_cli_success(&with_path, "cat-file --textconv --path");
    assert_eq!(with_path.stdout, b"HELLO WORLD\n");

    // Standalone `--textconv <oid>` without path fails with Git diagnostic.
    let no_path = run_libra_command(&["cat-file", "--textconv", &oid], p);
    assert_eq!(no_path.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&no_path.stderr).contains("<object>:<path> required"),
        "stderr={}",
        String::from_utf8_lossy(&no_path.stderr)
    );

    // TC-3192 (`t8010-cat-file-filters.sh#9`): `--textconv --batch` with `<spec> <path>`.
    let batch_input = format!("{oid} sample.conv\nHEAD:hello hello\n");
    let batch = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--textconv", "--batch"],
        batch_input.as_bytes(),
    );
    assert_cli_success(&batch, "cat-file --textconv --batch");
    let hello_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], p).stdout)
            .trim()
            .to_string();
    assert_eq!(
        batch.stdout,
        format!("{oid} blob 12\nHELLO WORLD\n\n{hello_oid} blob 11\nHello World\n").into_bytes()
    );

    // `--textconv --batch` without path on a blob fails with `missing path`.
    let missing_path = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--textconv", "--batch"],
        format!("{oid}\n").as_bytes(),
    );
    assert_eq!(missing_path.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&missing_path.stderr)
            .contains(&format!("missing path for '{oid}'")),
        "stderr={}",
        String::from_utf8_lossy(&missing_path.stderr)
    );
}

#[test]
fn plm02_filters_smudge_eol_and_batch() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    std::fs::write(
        p.join(".gitattributes"),
        "*.smudge filter=myfilt\n*.crlf text eol=crlf\n",
    )
    .unwrap();
    std::fs::write(p.join("item.smudge"), "alpha\nbeta\n").unwrap();
    std::fs::write(p.join("win.crlf"), "line1\nline2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "item.smudge", "win.crlf"], p),
        "add filter fixtures",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add filter fixtures", "--no-verify"], p),
        "commit filter fixtures",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "filter.myfilt.smudge", "sed s/alpha/SMUDGED/"],
            p,
        ),
        "config filter.myfilt.smudge",
    );

    let smudge_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:item.smudge"], p).stdout)
            .trim()
            .to_string();
    let crlf_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:win.crlf"], p).stdout)
            .trim()
            .to_string();

    // Standalone `--filters` with smudge filter.
    let single = run_libra_command(&["cat-file", "--filters", "HEAD:item.smudge"], p);
    assert_cli_success(&single, "cat-file --filters HEAD:item.smudge");
    assert_eq!(single.stdout, b"SMUDGED\nbeta\n");

    // Standalone `--filters --path=<path> <oid>`.
    let with_path = run_libra_command(
        &["cat-file", "--filters", "--path=item.smudge", &smudge_oid],
        p,
    );
    assert_cli_success(&with_path, "cat-file --filters --path");
    assert_eq!(with_path.stdout, b"SMUDGED\nbeta\n");

    // Standalone `--filters` with `eol=crlf`.
    let eol_out = run_libra_command(&["cat-file", "--filters", "HEAD:win.crlf"], p);
    assert_cli_success(&eol_out, "cat-file --filters HEAD:win.crlf");
    assert_eq!(eol_out.stdout, b"line1\r\nline2\r\n");

    // `--filters --batch` with `<oid> <path>`.
    let batch_in = format!("{smudge_oid} item.smudge\n{crlf_oid} win.crlf\n");
    let batch = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--filters", "--batch"],
        batch_in.as_bytes(),
    );
    assert_cli_success(&batch, "cat-file --filters --batch");
    assert_eq!(
        batch.stdout,
        format!("{smudge_oid} blob 11\nSMUDGED\nbeta\n\n{crlf_oid} blob 12\nline1\r\nline2\r\n\n")
            .into_bytes()
    );
}

#[test]
fn plm02_use_mailmap_and_batch_command_mailmap() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    // Inspect the actual author email from HEAD so we rewrite it reliably.
    let raw_commit = String::from_utf8(run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
        .expect("utf8 commit");
    let author_line = raw_commit
        .lines()
        .find(|line| line.starts_with("author "))
        .expect("author header");
    let open = author_line.find('<').expect("email open");
    let close = author_line[open..].find('>').expect("email close") + open;
    let orig_email = &author_line[open + 1..close];

    std::fs::write(
        p.join(".mailmap"),
        format!("Canonical Author Name <canonical.author@example.org> <{orig_email}>\n"),
    )
    .unwrap();

    // `-p --use-mailmap` rewrites author & committer headers.
    let mapped_p = run_libra_command(&["cat-file", "--use-mailmap", "-p", "HEAD"], p);
    assert_cli_success(&mapped_p, "cat-file --use-mailmap -p HEAD");
    let mapped_text = String::from_utf8(mapped_p.stdout.clone()).unwrap();
    assert!(
        mapped_text.contains("author Canonical Author Name <canonical.author@example.org> "),
        "mapped={mapped_text}"
    );
    assert!(
        mapped_text.contains("committer Canonical Author Name <canonical.author@example.org> "),
        "mapped={mapped_text}"
    );

    // `-s --mailmap` reports the rewritten byte length.
    let mapped_s = run_libra_command(&["cat-file", "--mailmap", "-s", "HEAD"], p);
    assert_cli_success(&mapped_s, "cat-file --mailmap -s HEAD");
    assert_eq!(
        String::from_utf8_lossy(&mapped_s.stdout).trim(),
        mapped_p.stdout.len().to_string()
    );

    // Raw `<type> <object> --use-mailmap` rewrites commit & tag headers.
    let mapped_raw = run_libra_command(&["cat-file", "--use-mailmap", "commit", "HEAD"], p);
    assert_cli_success(&mapped_raw, "cat-file --use-mailmap commit HEAD");
    assert_eq!(mapped_raw.stdout, mapped_p.stdout);

    let mapped_tag = run_libra_command(&["cat-file", "--use-mailmap", "-p", "ann"], p);
    assert_cli_success(&mapped_tag, "cat-file --use-mailmap -p ann");
    assert!(
        String::from_utf8_lossy(&mapped_tag.stdout)
            .contains("tagger Canonical Author Name <canonical.author@example.org> "),
        "tag={}",
        String::from_utf8_lossy(&mapped_tag.stdout)
    );

    // `--batch-command` `mailmap on` / `mailmap off` toggles rewriting dynamically.
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let raw_size = raw_commit.len();
    let mapped_size = mapped_p.stdout.len();
    let bc = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--batch-command"],
        b"info HEAD\nmailmap on\ninfo HEAD\nmailmap off\ninfo HEAD\n",
    );
    assert_cli_success(&bc, "batch-command mailmap toggle");
    assert_eq!(
        String::from_utf8_lossy(&bc.stdout),
        format!(
            "{head_oid} commit {raw_size}\n{head_oid} commit {mapped_size}\n{head_oid} commit {raw_size}\n"
        )
    );

    // Invalid `mailmap` boolean fails with exit 128.
    let bad_mm =
        run_libra_with_stdin_bytes(p, &["cat-file", "--batch-command"], b"mailmap notabool\n");
    assert_eq!(bad_mm.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bad_mm.stderr).contains("mailmap: invalid boolean 'notabool'"),
        "stderr={}",
        String::from_utf8_lossy(&bad_mm.stderr)
    );
}

#[test]
fn plm02_filter_and_unordered_and_empty_format() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    // `--filter=blob:none` marks blobs `excluded` on stdin batch.
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let head_size =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], p).stdout)
            .trim()
            .to_string();
    let filtered = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--batch-check", "--filter=blob:none"],
        b"HEAD\nHEAD:hello\n",
    );
    assert_cli_success(&filtered, "--batch-check --filter=blob:none");
    assert_eq!(
        String::from_utf8_lossy(&filtered.stdout),
        format!("{head_oid} commit {head_size}\nHEAD:hello excluded\n")
    );

    // `--filter=blob:none` with `--batch-all-objects` omits blobs completely.
    let all_no_blobs = run_libra_command(
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check",
            "--filter=blob:none",
        ],
        p,
    );
    assert_cli_success(&all_no_blobs, "--batch-all-objects --filter=blob:none");
    let all_no_blobs_str = String::from_utf8_lossy(&all_no_blobs.stdout);
    assert!(!all_no_blobs_str.is_empty());
    assert!(
        !all_no_blobs_str.contains(" blob "),
        "expected zero blobs, got:\n{all_no_blobs_str}"
    );

    // `--filter` without batch mode fails.
    let filter_no_batch = run_libra_command(&["cat-file", "--filter=blob:none", "-p", "HEAD"], p);
    assert_eq!(filter_no_batch.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&filter_no_batch.stderr)
            .contains("objects filter only supported in batch mode"),
        "stderr={}",
        String::from_utf8_lossy(&filter_no_batch.stderr)
    );

    // `--unordered --batch-all-objects --batch-check` emits the exact same deduplicated set.
    let sorted = run_libra_command(&["cat-file", "--batch-all-objects", "--batch-check"], p);
    assert_cli_success(&sorted, "sorted --batch-all-objects");
    let unordered = run_libra_command(
        &[
            "cat-file",
            "--unordered",
            "--batch-all-objects",
            "--batch-check",
        ],
        p,
    );
    assert_cli_success(&unordered, "--unordered --batch-all-objects");
    let mut sorted_lines: Vec<String> = String::from_utf8_lossy(&sorted.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let mut unordered_lines: Vec<String> = String::from_utf8_lossy(&unordered.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    sorted_lines.sort();
    unordered_lines.sort();
    assert_eq!(unordered_lines, sorted_lines);

    // DEFER-CF-04: explicit empty `--batch-check=` emits empty lines instead of default format.
    let empty_fmt =
        run_libra_with_stdin_bytes(p, &["cat-file", "--batch-check="], b"HEAD\nHEAD:hello\n");
    assert_cli_success(&empty_fmt, "explicit empty --batch-check=");
    assert_eq!(empty_fmt.stdout, b"\n\n");
}

#[test]
fn plm02_bogus_loose_object_allow_unknown_type_and_batch_tc3185() {
    use std::io::Write as _;

    use flate2::{Compression, write::ZlibEncoder};
    use sha1::{Digest, Sha1};

    let f1 = cf_f1_repo();
    let p = &f1.path;

    let raw_obj = b"bogus 5\0hello";
    let oid = hex::encode(Sha1::digest(raw_obj));
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw_obj).unwrap();
    let compressed = encoder.finish().unwrap();

    let obj_dir = p.join(".libra/objects").join(&oid[..2]);
    std::fs::create_dir_all(&obj_dir).unwrap();
    std::fs::write(obj_dir.join(&oid[2..]), compressed).unwrap();

    // `-e` succeeds on existing bogus-type loose object.
    let exists = run_libra_command(&["cat-file", "-e", &oid], p);
    assert_cli_success(&exists, "cat-file -e on bogus loose object");

    // `-t` and `-s` without `--allow-unknown-type` fail with `fatal: invalid object type` (128).
    let t_fail = run_libra_command(&["cat-file", "-t", &oid], p);
    assert_eq!(t_fail.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&t_fail.stderr).contains("fatal: invalid object type"),
        "stderr={}",
        String::from_utf8_lossy(&t_fail.stderr)
    );

    // `-t` and `-s` WITH `--allow-unknown-type` print `bogus` and `5`.
    let t_ok = run_libra_command(&["cat-file", "--allow-unknown-type", "-t", &oid], p);
    assert_cli_success(&t_ok, "cat-file --allow-unknown-type -t");
    assert_eq!(String::from_utf8_lossy(&t_ok.stdout).trim(), "bogus");

    let s_ok = run_libra_command(&["cat-file", "--allow-unknown-type", "-s", &oid], p);
    assert_cli_success(&s_ok, "cat-file --allow-unknown-type -s");
    assert_eq!(String::from_utf8_lossy(&s_ok.stdout).trim(), "5");

    // TC-3185 (`t1006-cat-file.sh#221`): `--batch` fails non-zero with `fatal: invalid object type`.
    let batch_fail =
        run_libra_with_stdin_bytes(p, &["cat-file", "--batch"], format!("{oid}\n").as_bytes());
    assert_eq!(batch_fail.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&batch_fail.stderr).contains("fatal: invalid object type"),
        "stderr={}",
        String::from_utf8_lossy(&batch_fail.stderr)
    );
}

#[test]
fn plm02_no_flush_on_exit_env_tc3237() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    // Without explicit `flush`, `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT=1` suppresses EOF flush.
    let no_flush = run_libra_command_with_stdin_and_env(
        &["cat-file", "--batch-command", "--buffer"],
        p,
        "info HEAD\n",
        &[("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT", "1")],
    );
    assert_cli_success(&no_flush, "no-flush-on-exit without flush");
    assert!(
        no_flush.stdout.is_empty(),
        "expected empty stdout without explicit flush, got: {:?}",
        String::from_utf8_lossy(&no_flush.stdout)
    );

    // With explicit `flush`, output is written before exit.
    let with_flush = run_libra_command_with_stdin_and_env(
        &["cat-file", "--batch-command", "--buffer"],
        p,
        "info HEAD\nflush\n",
        &[("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT", "1")],
    );
    assert_cli_success(&with_flush, "no-flush-on-exit with explicit flush");
    assert!(
        String::from_utf8_lossy(&with_flush.stdout).contains(" commit "),
        "expected flushed output, got: {:?}",
        String::from_utf8_lossy(&with_flush.stdout)
    );
}

#[test]
fn plm02_batch_command_remote_object_info() {
    let upstream = cf_f1_repo();
    let up_path = &upstream.path;
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], up_path).stdout)
            .trim()
            .to_string();
    let head_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], up_path).stdout)
            .trim()
            .to_string();
    let head_size =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", "HEAD"], up_path).stdout)
            .trim()
            .to_string();

    let client = create_committed_repo_via_cli();
    let cp = client.path();
    assert_cli_success(
        &run_libra_command(&["remote", "add", "up", &up_path.to_string_lossy()], cp),
        "remote add up",
    );

    // When `transfer.advertiseObjectInfo` is unset on remote, fails with Git diagnostic.
    let disabled = run_libra_with_stdin_bytes(
        cp,
        &["cat-file", "--batch-command"],
        format!("remote-object-info up {blob_oid}\n").as_bytes(),
    );
    assert_eq!(disabled.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&disabled.stderr)
            .contains("object-info capability is not enabled on the server"),
        "stderr={}",
        String::from_utf8_lossy(&disabled.stderr)
    );

    // Enable `transfer.advertiseObjectInfo=true` on remote and query present + absent OIDs.
    assert_cli_success(
        &run_libra_command(&["config", "transfer.advertiseObjectInfo", "true"], up_path),
        "enable transfer.advertiseObjectInfo on upstream",
    );
    let missing_oid = "0000000000000000000000000000000000000001";
    let queried = run_libra_with_stdin_bytes(
        cp,
        &["cat-file", "--batch-command"],
        format!("remote-object-info up {blob_oid} {head_oid} {missing_oid}\n").as_bytes(),
    );
    assert_cli_success(&queried, "remote-object-info enabled");
    assert_eq!(
        String::from_utf8_lossy(&queried.stdout),
        format!("{blob_oid} blob 11\n{head_oid} commit {head_size}\n{missing_oid} missing\n")
    );

    // Custom format only expands objectname/objecttype/objectsize; other atoms are empty.
    let custom = run_libra_with_stdin_bytes(
        cp,
        &[
            "cat-file",
            "--batch-command=%(objectname)|%(objecttype)|%(objectsize)|%(deltabase)",
        ],
        format!("remote-object-info up {blob_oid}\n").as_bytes(),
    );
    assert_cli_success(&custom, "remote-object-info custom format");
    assert_eq!(
        String::from_utf8_lossy(&custom.stdout),
        format!("{blob_oid}|blob|11|\n")
    );
}

#[test]
fn cf10_no_use_mailmap_noop() {
    let f1 = cf_f1_repo();
    let expected = run_libra_command(&["cat-file", "-p", "HEAD"], &f1.path);
    assert_cli_success(&expected, "baseline cat-file -p HEAD");
    let out = run_libra_command(&["cat-file", "--no-use-mailmap", "-p", "HEAD"], &f1.path);
    assert_cli_success(&out, "cf10_no_use_mailmap_noop");
    assert_eq!(out.stdout, expected.stdout);
}

#[test]
fn cf10_no_mailmap_noop() {
    let f1 = cf_f1_repo();
    let expected = run_libra_command(&["cat-file", "-p", "HEAD"], &f1.path);
    assert_cli_success(&expected, "baseline cat-file -p HEAD");
    let out = run_libra_command(&["cat-file", "--no-mailmap", "-p", "HEAD"], &f1.path);
    assert_cli_success(&out, "cf10_no_mailmap_noop");
    assert_eq!(out.stdout, expected.stdout);
}

#[test]
fn cf10_no_unordered_noop() {
    let f1 = cf_f1_repo();
    let expected = run_libra_command(
        &["cat-file", "--batch-check", "--batch-all-objects"],
        &f1.path,
    );
    assert_cli_success(
        &expected,
        "baseline cat-file --batch-check --batch-all-objects",
    );
    let out = run_libra_command(
        &[
            "cat-file",
            "--no-unordered",
            "--batch-check",
            "--batch-all-objects",
        ],
        &f1.path,
    );
    assert_cli_success(&out, "cf10_no_unordered_noop");
    assert_eq!(out.stdout, expected.stdout);
}

#[test]
fn cf10_no_filter_noop() {
    let f1 = cf_f1_repo();
    let expected = run_libra_with_stdin_bytes(&f1.path, &["cat-file", "--batch-check"], b"HEAD\n");
    assert_cli_success(&expected, "baseline cat-file --batch-check");
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--no-filter", "--batch-check"],
        b"HEAD\n",
    );
    assert_cli_success(&out, "cf10_no_filter_noop");
    assert_eq!(out.stdout, expected.stdout);
}

#[test]
fn cf10_no_path_noop() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(&["cat-file", "--no-path", "-t", "HEAD"], &f1.path);
    assert_cli_success(&out, "cf10_no_path_noop");
    assert_eq!(out.stdout, b"commit\n");
}

#[test]
fn cf10_no_allow_unknown_type_noop() {
    let f1 = cf_f1_repo();
    let out = run_libra_command(
        &["cat-file", "--no-allow-unknown-type", "-t", "HEAD"],
        &f1.path,
    );
    assert_cli_success(&out, "cf10_no_allow_unknown_type_noop");
    assert_eq!(out.stdout, b"commit\n");
}

// ── CF-08: batch format atoms ───────────────────────────────────────────────

/// Extend `cf_f1_repo()` with a committed symlink `samelink -> hello` for
/// `cf08_mode_symlink` (CF-08 spec).
fn cf08_f1_with_symlink() -> CfF1Repo {
    let f1 = cf_f1_repo();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("hello", f1.path.join("samelink")).expect("create samelink");
        assert_cli_success(
            &run_libra_command(&["add", "samelink"], &f1.path),
            "add samelink",
        );
    }
    #[cfg(not(unix))]
    cf_stage_symlink_cacheinfo(&f1.path, "samelink", "hello");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add samelink", "--no-verify"], &f1.path),
        "commit samelink",
    );
    f1
}

cat_file_refusal_gates!(
    batch
    msg_fn = cf08_unknown_atom__msg,
    code_fn = cf08_unknown_atom__code,
    exit_fn = cf08_unknown_atom__exit,
    stdout_fn = cf08_unknown_atom__stdout,
    json_fn = cf08_unknown_atom__json,
    machine_lines_fn = cf08_unknown_atom__machine_lines,
    machine_json_fn = cf08_unknown_atom__machine_json,
    open_stdin_fn = cf08_unknown_atom__open_stdin,
    eof_stdin_fn = cf08_unknown_atom__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-check=%(foo)".into()],
        "bad cat-file format: %(foo)".into(),
    )
);

cat_file_refusal_gates!(
    batch
    msg_fn = cf08_unterminated__msg,
    code_fn = cf08_unterminated__code,
    exit_fn = cf08_unterminated__exit,
    stdout_fn = cf08_unterminated__stdout,
    json_fn = cf08_unterminated__json,
    machine_lines_fn = cf08_unterminated__machine_lines,
    machine_json_fn = cf08_unterminated__machine_json,
    open_stdin_fn = cf08_unterminated__open_stdin,
    eof_stdin_fn = cf08_unterminated__eof_stdin;
    prefix = "fatal",
    severity = "fatal",
    code = "LBR-CLI-002",
    exit_code = 128,
    stdin = b"HEAD\n",
    build = |_f1: &CfF1Repo| (
        vec!["cat-file".into(), "--batch-check=%(objectname".into()],
        "bad cat-file format: element '(objectname' does not end in ')'".into(),
    )
);

#[test]
fn plm02_deltabase_and_objectsize_disk_loose_and_packed_tc3229_tc3230_tc3279() {
    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let f1 = cf_f1_repo();
    let p = &f1.path;

    // 1. Loose object: `%(deltabase)` is all-zero OID; `%(objectsize:disk)` equals loose file len.
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let loose_path = p
        .join(".libra/objects")
        .join(&head_oid[..2])
        .join(&head_oid[2..]);
    let loose_len = std::fs::metadata(&loose_path).unwrap().len();
    let loose_out = run_libra_with_stdin_bytes(
        p,
        &[
            "cat-file",
            "--batch-check=%(objectname) %(objectsize:disk) %(deltabase)",
        ],
        b"HEAD\n",
    );
    assert_cli_success(&loose_out, "loose deltabase and objectsize:disk");
    assert_eq!(
        String::from_utf8_lossy(&loose_out.stdout),
        format!("{head_oid} {loose_len} 0000000000000000000000000000000000000000\n")
    );

    // 2. Build a real delta-packed repo using host `/usr/bin/git` packfile + idx
    //    (exercising real OFS_DELTA + non-delta pack entries) and inspect via Libra!
    let base_text = "repeated line for delta compression\n".repeat(40);
    let mod_text = format!("{base_text}tail-change\n");
    std::fs::write(p.join("delta.txt"), &base_text).unwrap();
    assert_cli_success(&run_libra_command(&["add", "delta.txt"], p), "add delta v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delta v1", "--no-verify"], p),
        "commit delta v1",
    );
    let base_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:delta.txt"], p).stdout)
            .trim()
            .to_string();

    std::fs::write(p.join("delta.txt"), &mod_text).unwrap();
    assert_cli_success(&run_libra_command(&["add", "delta.txt"], p), "add delta v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delta v2", "--no-verify"], p),
        "commit delta v2",
    );
    let mod_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:delta.txt"], p).stdout)
            .trim()
            .to_string();

    // Repack via `libra repack -a -d` so objects are packed and loose copies removed.
    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], p),
        "repack -a -d",
    );

    // Verify `--batch-all-objects --batch-check='%(objectname) %(objectsize:disk)'` (TC-3279).
    let all_disk = run_libra_command(
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objectsize:disk)",
        ],
        p,
    );
    assert_cli_success(&all_disk, "TC-3279 packed objectsize:disk");
    let all_disk_str = String::from_utf8_lossy(&all_disk.stdout);
    let mut seen_count = 0usize;
    for line in all_disk_str.lines() {
        let mut parts = line.split_whitespace();
        let oid = parts.next().expect("oid");
        let disk_sz: u64 = parts
            .next()
            .expect("disk size")
            .parse()
            .expect("u64 disk size");
        assert_eq!(oid.len(), 40);
        assert!(disk_sz > 0, "expected positive disk size for {oid}");
        seen_count += 1;
    }
    assert!(seen_count >= 4, "expected at least 4 packed objects");

    // Verify `%(deltabase)` on an actual Git-generated OFS_DELTA pack imported into `.libra/objects/pack`:
    // Create a minimal 2-object OFS_DELTA pack using `/usr/bin/git pack-objects --delta-base-offset`.
    let git_tmp = tempfile::tempdir().unwrap();
    let git_dir = git_tmp.path();
    let run_git = |args: &[&str]| {
        std::process::Command::new(GIT_BIN)
            .args(args)
            .current_dir(git_dir)
            .env("GIT_CONFIG_GLOBAL", DEV_NULL)
            .env("GIT_CONFIG_SYSTEM", DEV_NULL)
            .output()
            .expect("run /usr/bin/git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    assert!(run_git(&["config", "user.name", "T"]).status.success());
    assert!(run_git(&["config", "user.email", "t@e"]).status.success());
    std::fs::write(git_dir.join("delta.txt"), &base_text).unwrap();
    assert!(run_git(&["add", "delta.txt"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v1"]).status.success());
    std::fs::write(git_dir.join("delta.txt"), &mod_text).unwrap();
    assert!(run_git(&["add", "delta.txt"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "v2"]).status.success());
    assert!(run_git(&["repack", "-a", "-d", "-q"]).status.success());

    // Ask host git which of base_oid/mod_oid is the delta and what its deltabase + disk size are!
    let git_check = std::process::Command::new(GIT_BIN)
        .args([
            "cat-file",
            "--batch-check=%(objectname) %(objectsize:disk) %(deltabase)",
        ])
        .current_dir(git_dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn git cat-file");
    {
        use std::io::Write as _;
        let mut stdin = git_check.stdin.as_ref().unwrap();
        stdin
            .write_all(format!("{base_oid}\n{mod_oid}\n").as_bytes())
            .unwrap();
    }
    let git_out = git_check.wait_with_output().unwrap();
    assert!(git_out.status.success());
    let git_expected = String::from_utf8(git_out.stdout).unwrap();
    assert!(
        git_expected.contains(&base_oid) && git_expected.contains(&mod_oid),
        "git_expected={git_expected}"
    );
    // Copy the Git pack+idx into a fresh Libra repo's `.libra/objects/pack` and compare byte-for-byte!
    let fresh = create_committed_repo_via_cli();
    let fp = fresh.path();
    let dst_pack_dir = fp.join(".libra/objects/pack");
    std::fs::create_dir_all(&dst_pack_dir).unwrap();
    for entry in std::fs::read_dir(git_dir.join(".git/objects/pack")).unwrap() {
        let entry = entry.unwrap();
        let src = entry.path();
        if matches!(
            src.extension().and_then(|e| e.to_str()),
            Some("pack" | "idx")
        ) {
            std::fs::copy(&src, dst_pack_dir.join(entry.file_name())).unwrap();
        }
    }
    let libra_out = run_libra_with_stdin_bytes(
        fp,
        &[
            "cat-file",
            "--batch-check=%(objectname) %(objectsize:disk) %(deltabase)",
        ],
        format!("{base_oid}\n{mod_oid}\n").as_bytes(),
    );
    assert_cli_success(&libra_out, "libra OFS_DELTA deltabase + objectsize:disk");
    assert_eq!(
        String::from_utf8_lossy(&libra_out.stdout),
        git_expected,
        "Libra %(objectsize:disk) and %(deltabase) must match Git 2.56.0 byte-for-byte!"
    );
}

#[test]
fn cf08_mode_tree_path() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        b"HEAD:hello\n",
    );
    assert_cli_success(&out, "cf08_mode_tree_path");
    assert_eq!(out.stdout, b"100644\n");
}

#[test]
fn cf08_mode_executable() {
    let f1 = cf_f1_repo();
    let tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], &f1.path).stdout)
            .trim()
            .to_string();
    let input = format!("{tree}:path with spaces\n");
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        input.as_bytes(),
    );
    assert_cli_success(&out, "cf08_mode_executable");
    assert_eq!(out.stdout, b"100755\n");
}

#[test]
fn cf08_mode_directory() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        b"HEAD:sub\n",
    );
    assert_cli_success(&out, "cf08_mode_directory");
    assert_eq!(out.stdout, b"040000\n");
}

#[test]
fn cf08_mode_symlink() {
    let f1 = cf08_f1_with_symlink();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        b"HEAD:samelink\n",
    );
    assert_cli_success(&out, "cf08_mode_symlink");
    assert_eq!(out.stdout, b"120000\n");
}

#[test]
fn cf08_mode_index_path() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        b":hello\n",
    );
    assert_cli_success(&out, "cf08_mode_index_path");
    assert_eq!(out.stdout, b"100644\n");
}

#[test]
fn cf08_mode_plain_name() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(objectmode)"],
        b"HEAD\n",
    );
    assert_cli_success(&out, "cf08_mode_plain_name");
    assert_eq!(out.stdout, b"\n");
}

#[test]
fn cf08_percent_escape() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%%(objectname)"],
        b"HEAD\n",
    );
    assert_cli_success(&out, "cf08_percent_escape");
    assert_eq!(out.stdout, b"%(objectname)\n");
}

#[test]
fn cf08_unknown_letter_literal() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%x %(objecttype)"],
        b"HEAD\n",
    );
    assert_cli_success(&out, "cf08_unknown_letter_literal");
    assert_eq!(out.stdout, b"%x commit\n");
}

#[test]
fn cf08_rest_split() {
    let f1 = cf_f1_repo();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=[%(objectname)/%(rest)]"],
        b"HEAD   extra stuff\n",
    );
    assert_cli_success(&out, "cf08_rest_split");
    assert_eq!(out.stdout, format!("[{head}/extra stuff]\n").into_bytes());
}

#[test]
fn cf08_rest_trailing_space() {
    let f1 = cf_f1_repo();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=[%(objectname)/%(rest)]"],
        b"HEAD \n",
    );
    assert_cli_success(&out, "cf08_rest_trailing_space");
    assert_eq!(out.stdout, format!("[{head}/]\n").into_bytes());
}

#[test]
fn cf08_rest_leading_space() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=[%(objectname)/%(rest)]"],
        b"  HEAD\n",
    );
    assert_cli_success(&out, "cf08_rest_leading_space");
    assert_eq!(out.stdout, b" missing\n");
}

#[test]
fn cf08_rest_mixed_space_tab() {
    let f1 = cf_f1_repo();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=[%(objectname)/%(rest)]"],
        b"HEAD \t\t extra\n",
    );
    assert_cli_success(&out, "cf08_rest_mixed_space_tab");
    assert_eq!(out.stdout, format!("[{head}/extra]\n").into_bytes());
}

#[test]
fn cf08_rest_keeps_vertical_tab() {
    let f1 = cf_f1_repo();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=[%(objectname)/%(rest)]"],
        b"HEAD \x0brest\n",
    );
    assert_cli_success(&out, "cf08_rest_keeps_vertical_tab");
    assert_eq!(out.stdout, format!("[{head}/\x0brest]\n").into_bytes());
}

#[test]
fn cf08_rest_non_utf8_bytes() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(rest)"],
        b"HEAD \xff\n",
    );
    assert_cli_success(&out, "cf08_rest_non_utf8_bytes");
    assert_eq!(out.stdout, b"\xff\n");
}

#[test]
fn cf08_rest_non_utf8_nul() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%(rest)", "-Z"],
        b"HEAD \xff\0",
    );
    assert_cli_success(&out, "cf08_rest_non_utf8_nul");
    assert_eq!(out.stdout, b"\xff\0");
}

#[test]
fn cf08_rest_non_utf8_batch_content() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch=%(objecttype) %(rest)"],
        b"HEAD:hello \xff\n",
    );
    assert_cli_success(&out, "cf08_rest_non_utf8_batch_content");
    assert_eq!(out.stdout, b"blob \xff\nHello World\n");
}

#[test]
fn cf08_rest_escaped_no_split() {
    let f1 = cf_f1_repo();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-check=%%(rest)"],
        b"HEAD extra\n",
    );
    assert_cli_success(&out, "cf08_rest_escaped_no_split");
    assert_eq!(out.stdout, b"HEAD extra missing\n");
}

#[test]
fn cf08_rest_empty_in_batch_command() {
    let f1 = cf_f1_repo();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &f1.path).stdout)
        .trim()
        .to_string();
    let out = run_libra_with_stdin_bytes(
        &f1.path,
        &["cat-file", "--batch-command=[%(objectname)/%(rest)]"],
        b"info HEAD\n",
    );
    assert_cli_success(&out, "cf08_rest_empty_in_batch_command");
    assert_eq!(out.stdout, format!("[{head}/]\n").into_bytes());
}

/// CS-21a Verification (`V1`, covering AC1–AC5 and V-6 FAIL-ATOMIC):
/// - AC1: `echo | libra cat-file --batch-check` -> ` missing\n`
/// - AC2: `echo | libra cat-file --batch` -> ` missing\n`
/// - AC3: `<B>\n\n<C>\n` on `--batch-check` -> `<B> blob <bs>\n missing\n<C> commit <cs>\n`
/// - AC4: `echo "" | libra cat-file --batch-command` fails with `empty command in input`
///   and leaves repository state strictly unchanged (V-6 SNAP-EQ)
/// - AC5: `printf 'info <oid>\nflush\n' | libra cat-file --batch-command --buffer`
///   size field equals `libra cat-file -s <oid>`
#[tokio::test]
async fn cat_file_batch_empty_line_missing() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("sample.txt"), b"hello blob\n").expect("write sample.txt");
    assert_cli_success(&run_libra_command(&["add", "sample.txt"], p), "add sample");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sample", "--no-verify"], p),
        "commit sample",
    );

    let blob_rev = run_libra_command(&["rev-parse", "HEAD:sample.txt"], p);
    assert_cli_success(&blob_rev, "rev-parse HEAD:sample.txt");
    let blob_oid = String::from_utf8_lossy(&blob_rev.stdout).trim().to_string();

    let blob_size_out = run_libra_command(&["cat-file", "-s", &blob_oid], p);
    assert_cli_success(&blob_size_out, "cat-file -s <B>");
    let blob_size = String::from_utf8_lossy(&blob_size_out.stdout)
        .trim()
        .to_string();
    assert_eq!(blob_size, "11", "sample.txt blob size");

    let commit_rev = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&commit_rev, "rev-parse HEAD");
    let commit_oid = String::from_utf8_lossy(&commit_rev.stdout)
        .trim()
        .to_string();

    let commit_size_out = run_libra_command(&["cat-file", "-s", &commit_oid], p);
    assert_cli_success(&commit_size_out, "cat-file -s <C>");
    let commit_size = String::from_utf8_lossy(&commit_size_out.stdout)
        .trim()
        .to_string();

    // AC1: `echo | libra cat-file --batch-check` stdout is byte-exact ` missing\n`.
    let ac1 = run_libra_with_stdin_bytes(p, &["cat-file", "--batch-check"], b"\n");
    assert_cli_success(&ac1, "AC1 --batch-check empty line");
    assert_eq!(ac1.stdout, b" missing\n");

    // AC2: `echo | libra cat-file --batch` stdout is byte-exact ` missing\n`.
    let ac2 = run_libra_with_stdin_bytes(p, &["cat-file", "--batch"], b"\n");
    assert_cli_success(&ac2, "AC2 --batch empty line");
    assert_eq!(ac2.stdout, b" missing\n");

    // AC3: `<B>\n\n<C>\n` -> `<B> blob <bs>\n missing\n<C> commit <cs>\n`.
    let ac3_input = format!("{blob_oid}\n\n{commit_oid}\n");
    let ac3 = run_libra_with_stdin_bytes(p, &["cat-file", "--batch-check"], ac3_input.as_bytes());
    assert_cli_success(&ac3, "AC3 --batch-check blob + empty + commit");
    assert_eq!(
        ac3.stdout,
        format!("{blob_oid} blob {blob_size}\n missing\n{commit_oid} commit {commit_size}\n")
            .into_bytes()
    );

    // AC4: `echo "" | libra cat-file --batch-command` fails with Git's `empty command in input`
    // and leaves repository state strictly unchanged (V-6 FAIL-ATOMIC).
    #[cfg(feature = "storage-sqlite")]
    let snap_before = if p.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(p)
                .await
                .expect("capture snapshot before AC4"),
        )
    } else {
        None
    };

    let ac4 = run_libra_with_stdin_bytes(p, &["cat-file", "--batch-command"], b"\n");
    assert!(
        !ac4.status.success(),
        "AC4 empty line in --batch-command must fail; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&ac4.stdout),
        String::from_utf8_lossy(&ac4.stderr)
    );
    let ac4_stderr = String::from_utf8_lossy(&ac4.stderr);
    assert!(
        ac4_stderr.contains("empty command in input"),
        "AC4 stderr must contain 'empty command in input', got: {ac4_stderr:?}"
    );
    assert!(
        ac4.stdout.is_empty(),
        "AC4 stdout must be empty on failure, got: {:?}",
        ac4.stdout
    );

    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(p)
            .await
            .expect("capture snapshot after AC4");
        super::snapshot::assert_snap_eq(
            &before,
            &after,
            &super::snapshot::SnapCompareOptions::strict(),
        );
    }

    // AC5: `printf 'info <oid>\nflush\n' | libra cat-file --batch-command --buffer`
    // reports the exact same size field as `libra cat-file -s <oid>`.
    for (oid, expected_type, expected_size) in [
        (&blob_oid, "blob", &blob_size),
        (&commit_oid, "commit", &commit_size),
    ] {
        let ac5_input = format!("info {oid}\nflush\n");
        let ac5 = run_libra_with_stdin_bytes(
            p,
            &["cat-file", "--batch-command", "--buffer"],
            ac5_input.as_bytes(),
        );
        assert_cli_success(&ac5, "AC5 --batch-command --buffer info+flush");
        let ac5_line = String::from_utf8(ac5.stdout.clone()).expect("UTF-8 batch-command output");
        assert_eq!(
            ac5_line,
            format!("{oid} {expected_type} {expected_size}\n"),
            "AC5 buffered info+flush output must match cat-file -s size"
        );
        let reported_size = ac5_line
            .trim_end_matches('\n')
            .split_whitespace()
            .nth(2)
            .expect("size field in batch-command info output");
        assert_eq!(reported_size, expected_size.as_str());
    }
}

#[test]
fn csn03_cat_file_resolves_replace_refs_and_honors_git_no_replace_objects() {
    let f1 = cf_f1_repo();
    let p = &f1.path;

    // Add a second commit so we have two distinct commits and a blob.
    std::fs::write(p.join("hello"), "Replaced Content").unwrap();
    assert_cli_success(&run_libra_command(&["add", "hello"], p), "add hello 2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second commit"], p),
        "commit 2",
    );

    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], p).stdout)
        .trim()
        .to_string();
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let blob2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:hello"], p).stdout)
        .trim()
        .to_string();

    let c2_size = String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", &c2], p).stdout)
        .trim()
        .to_string();
    let c2_raw = run_libra_command(&["cat-file", "commit", &c2], p).stdout;
    let c1_raw_orig = run_libra_command(&["cat-file", "commit", &c1], p).stdout;
    let c1_size_orig =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", &c1], p).stdout)
            .trim()
            .to_string();

    // Replace c1 with c2.
    assert_cli_success(
        &run_libra_command(&["replace", &c1, &c2], p),
        "replace c1->c2",
    );

    // Single-object modes: -t, -s, -e, -p, `<type> <object>`.
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-t", &c1], p).stdout).trim(),
        "commit"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", &c1], p).stdout).trim(),
        c2_size
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &c1], p),
        "cat-file -e c1",
    );
    assert_eq!(
        run_libra_command(&["cat-file", "-p", &c1], p).stdout,
        c2_raw
    );
    assert_eq!(
        run_libra_command(&["cat-file", "commit", &c1], p).stdout,
        c2_raw
    );

    // t6050#21: `--batch` and `--batch-check` keep queried OID `c1` in header,
    // while returning replacement `c2`'s type, size, and body!
    let batch =
        run_libra_with_stdin_bytes(p, &["cat-file", "--batch"], format!("{c1}\n").as_bytes());
    assert_cli_success(&batch, "cat-file --batch replaced");
    let mut expected_batch = format!("{c1} commit {c2_size}\n").into_bytes();
    expected_batch.extend_from_slice(&c2_raw);
    expected_batch.push(b'\n');
    assert_eq!(batch.stdout, expected_batch);

    let batch_check = run_libra_with_stdin_bytes(
        p,
        &["cat-file", "--batch-check"],
        format!("{c1}\n").as_bytes(),
    );
    assert_cli_success(&batch_check, "cat-file --batch-check replaced");
    assert_eq!(
        String::from_utf8_lossy(&batch_check.stdout),
        format!("{c1} commit {c2_size}\n")
    );

    // Cross-type replace (`-f`): c1 replaced by blob2.
    assert_cli_success(
        &run_libra_command(&["replace", "-f", &c1, &blob2], p),
        "cross-type replace c1->blob2",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-t", &c1], p).stdout).trim(),
        "blob"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-s", &c1], p).stdout).trim(),
        "16"
    );
    assert_eq!(
        run_libra_command(&["cat-file", "-p", &c1], p).stdout,
        b"Replaced Content"
    );
    // `--batch-all-objects` inspects raw ODB entries (no replace), matching Git!
    let all_check = run_libra_command(&["cat-file", "--batch-all-objects", "--batch-check"], p);
    assert_cli_success(&all_check, "--batch-all-objects --batch-check");
    let all_text = String::from_utf8_lossy(&all_check.stdout);
    assert!(
        all_text.contains(&format!("{c1} commit {c1_size_orig}\n")),
        "--batch-all-objects must report raw ODB entry for {c1}, got:\n{all_text}"
    );

    // `GIT_NO_REPLACE_OBJECTS=1` restores original c1 across -t/-s/-p/--batch.
    let raw_p = run_libra_command_with_env(
        &["cat-file", "-p", &c1],
        p,
        &[("GIT_NO_REPLACE_OBJECTS", "1")],
    );
    assert_cli_success(&raw_p, "cat-file -p with GIT_NO_REPLACE_OBJECTS=1");
    assert_eq!(raw_p.stdout, c1_raw_orig);
}

#[test]
fn plm02_batch_all_objects_fails_closed_on_corrupt_pack_index() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], p),
        "repack -a -d",
    );

    let pack_dir = p.join(".libra/objects/pack");
    let idx_path = std::fs::read_dir(&pack_dir)
        .expect("read pack dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("idx"))
        .expect("expected generated pack .idx file");
    std::fs::write(&idx_path, b"not-a-valid-pack-index").expect("corrupt pack index");

    for args in [
        ["cat-file", "--batch-all-objects", "--batch-check"].as_slice(),
        [
            "cat-file",
            "--batch-all-objects",
            "--unordered",
            "--batch-check",
        ]
        .as_slice(),
    ] {
        let out = run_libra_command_with_env(args, p, &[("LIBRA_ERROR_JSON", "1")]);
        assert!(
            !out.status.success(),
            "{args:?} must fail closed on corrupt .idx, stdout={:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            out.stdout.is_empty(),
            "{args:?} must not emit truncated output on corrupt .idx, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002", "stderr={stderr}");
        assert!(
            stderr.contains("corrupt pack index"),
            "expected corrupt pack index diagnostic for {args:?}, got:\n{stderr}"
        );
    }
}

#[test]
fn plm02_batch_all_objects_unordered_includes_alternate_packed_objects() {
    let alt = init_temp_repo();
    let alt_path = alt.path();
    configure_user_identity(alt_path);
    create_commit(
        alt_path,
        "alt_only.txt",
        "alternate-only-packed-payload\n",
        "alternate commit",
    );
    let alt_commit_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], alt_path).stdout)
            .trim()
            .to_string();
    let alt_blob_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:alt_only.txt"], alt_path).stdout,
    )
    .trim()
    .to_string();

    // Pack all objects in the alternate and prune loose copies so they ONLY live in packs.
    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], alt_path),
        "repack alternate -a -d",
    );
    assert!(
        !loose_object_path(alt_path, &alt_blob_oid).exists(),
        "alternate blob should be packed only"
    );

    let primary = create_committed_repo_via_cli();
    let primary_path = primary.path();
    let info_dir = primary_path.join(".libra/objects/info");
    std::fs::create_dir_all(&info_dir).expect("mkdir objects/info");
    let alt_objects = std::fs::canonicalize(alt_path.join(".libra/objects"))
        .expect("canonicalize alternate objects dir");
    std::fs::write(
        info_dir.join("alternates"),
        format!("{}\n", alt_objects.display()),
    )
    .expect("write alternates");

    let ordered = run_libra_command(
        &["cat-file", "--batch-all-objects", "--batch-check"],
        primary_path,
    );
    assert_cli_success(&ordered, "ordered --batch-all-objects with alternate");
    let unordered = run_libra_command(
        &[
            "cat-file",
            "--batch-all-objects",
            "--unordered",
            "--batch-check",
        ],
        primary_path,
    );
    assert_cli_success(&unordered, "unordered --batch-all-objects with alternate");

    let unordered_stdout = String::from_utf8_lossy(&unordered.stdout);
    assert!(
        unordered_stdout.contains(&format!("{alt_commit_oid} commit ")),
        "--unordered must include alternate packed commit {alt_commit_oid}, got:\n{unordered_stdout}"
    );
    assert!(
        unordered_stdout.contains(&format!("{alt_blob_oid} blob 30")),
        "--unordered must include alternate packed blob {alt_blob_oid}, got:\n{unordered_stdout}"
    );

    let mut ordered_lines: Vec<String> = String::from_utf8_lossy(&ordered.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let mut unordered_lines: Vec<String> = unordered_stdout.lines().map(str::to_string).collect();
    ordered_lines.sort();
    unordered_lines.sort();
    assert_eq!(
        unordered_lines, ordered_lines,
        "--unordered and ordered --batch-all-objects must emit the exact same deduplicated object set across primary and alternates"
    );
}
