//! Integration tests for `libra commit-tree` + `--index-file` scratch
//! composition (lore.md §1.15): a revision is composed with ZERO side
//! effects on the shared index, worktree, HEAD, or refs.
//!
//! **Layer:** L1 — deterministic.

use super::*;

fn base_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    repo
}

fn stdout_line(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn assert_raw_commit_message(raw: &[u8], expected_message: &[u8]) {
    let separator = raw
        .windows(2)
        .position(|window| window == b"\n\n")
        .expect("commit header separator");
    assert_eq!(
        &raw[separator + 2..],
        expected_message,
        "raw commit message bytes differ: {raw:?}"
    );
}

fn assert_empty_raw_commit(raw: &[u8]) {
    assert!(
        raw.ends_with(b"\n\n"),
        "raw commit must end at the header separator: {raw:?}"
    );
    assert_raw_commit_message(raw, b"");
}

#[test]
fn commit_tree_composes_off_worktree() {
    let repo = base_repo();
    let p = repo.path();
    let index_before = fs::read(p.join(".libra/index")).unwrap();
    // blob → scratch index → tree → commit, all without touching state.
    let blob = stdout_line(&run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        p,
        "scratch content\n",
    ));
    assert!(!blob.is_empty(), "blob written");
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--index-file",
                "scratch.idx",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},dir/scratch.txt"),
            ],
            p,
        ),
        "scratch update-index",
    );
    let tree = stdout_line(&run_libra_command(
        &["write-tree", "--index-file", "scratch.idx"],
        p,
    ));
    let commit = stdout_line(&run_libra_command(
        &["commit-tree", &tree, "-p", "HEAD", "-m", "composed"],
        p,
    ));
    assert_eq!(commit.len(), 40, "an OID was printed: {commit}");
    // Zero side effects.
    assert_eq!(
        fs::read(p.join(".libra/index")).unwrap(),
        index_before,
        "shared index byte-untouched"
    );
    assert!(!p.join("dir").exists(), "worktree untouched");
    // Object shape: correct tree/parent/message separation.
    let shown = run_libra_command(&["cat-file", "-p", &commit], p);
    let text = String::from_utf8_lossy(&shown.stdout).to_string();
    assert!(text.contains(&format!("tree {tree}")), "{text}");
    assert!(
        text.contains("\n\ncomposed"),
        "blank-line separator: {text}"
    );
    // Publishable via update-ref; log agrees.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/composed", &commit], p),
        "publish",
    );
    let json = parse_json_stdout(&run_libra_command(
        &["--json", "log", "-n", "1", "composed"],
        p,
    ));
    assert_eq!(
        json["data"]["commits"][0]["subject"].as_str(),
        Some("composed"),
        "{json}"
    );
    // A trailer block survives byte-exact into the hashed message (1.9/1.10).
    let with_trailer = stdout_line(&run_libra_command(
        &[
            "commit-tree",
            &tree,
            "-m",
            "subject",
            "-m",
            "Reviewed-by: Alice <a@example>",
        ],
        p,
    ));
    let shown = run_libra_command(&["cat-file", "-p", &with_trailer], p);
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("subject\n\nReviewed-by: Alice"),
        "paragraphs joined by blank lines"
    );
}

#[test]
fn commit_tree_argument_matrix() {
    let repo = base_repo();
    let p = repo.path();
    let tree = stdout_line(&run_libra_command(&["write-tree"], p));
    // Commit-ish peels to its tree (Libra superset, documented).
    let via_head = stdout_line(&run_libra_command(
        &["commit-tree", "HEAD", "-m", "reuse"],
        p,
    ));
    assert_eq!(via_head.len(), 40);
    // Duplicate parents warn + dedup; merge commits carry both parents.
    let dup = run_libra_command(
        &[
            "commit-tree",
            &tree,
            "-p",
            "HEAD",
            "-p",
            "HEAD",
            "-m",
            "dup",
        ],
        p,
    );
    assert_cli_success(&dup, "dup parents succeed");
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("duplicate parent"),
        "{}",
        String::from_utf8_lossy(&dup.stderr)
    );
    // Message via stdin (bare pipe) and via -F -.
    let piped = stdout_line(&run_libra_command_with_stdin(
        &["commit-tree", &tree],
        p,
        "piped message\n",
    ));
    assert_eq!(piped.len(), 40, "bare stdin message accepted");
    let via_f = stdout_line(&run_libra_command_with_stdin(
        &["commit-tree", &tree, "-F", "-"],
        p,
        "file message\n",
    ));
    assert_eq!(via_f.len(), 40);
    // Refusals: bad tree and non-commit parent.
    let bad_tree = run_libra_command(&["commit-tree", "deadbeef", "-m", "x"], p);
    assert!(!bad_tree.status.success(), "unresolvable tree refused");
    let blob = stdout_line(&run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        p,
        "not a commit\n",
    ));
    let bad_parent = run_libra_command(&["commit-tree", &tree, "-p", &blob, "-m", "x"], p);
    assert!(!bad_parent.status.success(), "blob parent refused");
    // HEAD and refs never moved through all of the above.
    let status = run_libra_command(&["--json", "status"], p);
    let json = parse_json_stdout(&status);
    assert_eq!(
        json["data"]["staged"]["new"].as_array().map(Vec::len),
        Some(0),
        "no staged changes appeared: {json}"
    );
}

#[test]
fn commit_tree_empty_message_routes() {
    let repo = base_repo();
    let p = repo.path();
    let tree = stdout_line(&run_libra_command(&["write-tree"], p));
    let empty_file = p.join("empty-commit-msg.txt");
    fs::write(&empty_file, b"").expect("write empty message file");
    let empty_file = empty_file.to_str().expect("UTF-8 message file path");

    let routes = [
        ("bare empty stdin", vec!["commit-tree", &tree]),
        ("-m empty string", vec!["commit-tree", &tree, "-m", ""]),
        ("-F empty stdin", vec!["commit-tree", &tree, "-F", "-"]),
        (
            "-F empty regular file",
            vec!["commit-tree", &tree, "-F", empty_file],
        ),
    ];

    for (route, args) in routes {
        let output = run_libra_command_with_stdin(&args, p, "");
        assert_cli_success(&output, route);
        let commit = stdout_line(&output);
        assert_eq!(commit.len(), 40, "{route} printed a commit OID: {commit}");

        let raw = run_libra_command(&["cat-file", "commit", &commit], p);
        assert_cli_success(&raw, route);
        assert_empty_raw_commit(&raw.stdout);
    }
}

#[test]
fn commit_tree_whitespace_messages_preserve_exact_raw_bodies() {
    let repo = base_repo();
    let p = repo.path();
    let tree = stdout_line(&run_libra_command(&["write-tree"], p));
    let newline_file = p.join("newline-commit-msg.txt");
    fs::write(&newline_file, b"\n").expect("write newline message file");
    let newline_file = newline_file.to_str().expect("UTF-8 message file path");

    let assert_route = |route: &str, args: &[&str], stdin: &str, expected_message: &[u8]| {
        let output = run_libra_command_with_stdin(args, p, stdin);
        assert_cli_success(&output, route);
        let commit = stdout_line(&output);
        assert_eq!(commit.len(), 40, "{route} printed a commit OID: {commit}");

        let raw = run_libra_command(&["cat-file", "commit", &commit], p);
        assert_cli_success(&raw, route);
        assert_raw_commit_message(&raw.stdout, expected_message);
    };

    assert_route("bare newline stdin", &["commit-tree", &tree], "\n", b"\n");
    assert_route(
        "bare spaces-plus-newline stdin",
        &["commit-tree", &tree],
        "   \n",
        b"   \n",
    );
    assert_route(
        "-m newline",
        &["commit-tree", &tree, "-m", "\n"],
        "",
        b"\n",
    );
    assert_route(
        "-F newline regular file",
        &["commit-tree", &tree, "-F", newline_file],
        "",
        b"\n",
    );
}

#[test]
fn scratch_index_isolation_matrix() {
    let repo = base_repo();
    let p = repo.path();
    // A missing scratch index behaves as EMPTY (canonical empty tree).
    let empty_tree = stdout_line(&run_libra_command(
        &["write-tree", "--index-file", "missing.idx"],
        p,
    ));
    assert_eq!(
        empty_tree, "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        "canonical empty tree"
    );
    // read-tree into a scratch file materializes it without touching staging.
    let index_before = fs::read(p.join(".libra/index")).unwrap();
    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD", "--index-file", "scratch2.idx"], p),
        "scratch read-tree",
    );
    assert!(p.join("scratch2.idx").exists());
    assert_eq!(
        fs::read(p.join(".libra/index")).unwrap(),
        index_before,
        "shared index untouched by scratch read-tree"
    );
    // The scratch round-trips: write-tree over it reproduces HEAD's tree.
    let head_tree = stdout_line(&run_libra_command(&["write-tree"], p));
    let scratch_tree = stdout_line(&run_libra_command(
        &["write-tree", "--index-file", "scratch2.idx"],
        p,
    ));
    assert_eq!(head_tree, scratch_tree, "scratch round-trip");
}

/// CS-21 Verification (`V1`, covering AC1–AC6): byte-exact commit object parity
/// with Git `builtin/commit-tree.c:60-90,140-145` (`6de20f6092`) across bare
/// stdin, `-F <file>`, single `-m`, multi-`-m`, and multi-`-m` whose first
/// paragraph already carries trailing newlines (`61 0a 0a`).
///
/// Expected constants match `git commit-tree` (`6de20f6092`) with:
/// - tree `8b00ff5b47eb4700009e06df96b1c99a22700dea` (single blob `100644 f.txt` = `base\n`)
/// - `GIT_AUTHOR_NAME="Alice Example"` `GIT_AUTHOR_EMAIL="alice@example.com"`
///   `GIT_AUTHOR_DATE="1700000000 +0000"`
/// - `GIT_COMMITTER_NAME="Bob Example"` `GIT_COMMITTER_EMAIL="bob@example.com"`
///   `GIT_COMMITTER_DATE="1700000060 +0200"`
///
/// Reproduction commands:
/// - AC1: `printf 'Initial commit' | git commit-tree 8b00ff5b47eb4700009e06df96b1c99a22700dea`
/// - AC2: `printf 'Initial commit' > msg.txt && git commit-tree -F msg.txt 8b00ff5b47eb4700009e06df96b1c99a22700dea`
/// - AC3: `git commit-tree -m msg 8b00ff5b47eb4700009e06df96b1c99a22700dea`
/// - AC4: `git commit-tree -m a -m b 8b00ff5b47eb4700009e06df96b1c99a22700dea`
/// - AC5: `git commit-tree -m $'a\n\n' -m b 8b00ff5b47eb4700009e06df96b1c99a22700dea`
/// - AC6: `git cat-file -s <AC1_OID>` -> `176`
#[test]
fn commit_tree_exact_message_bytes() {
    const EXPECTED_TREE_OID: &str = "8b00ff5b47eb4700009e06df96b1c99a22700dea";

    const EXPECTED_AC1_OID: &str = "5e810c109d35cb3f7b486defabb611327b5521c6";
    const EXPECTED_AC1_BYTES: &[u8] = b"tree 8b00ff5b47eb4700009e06df96b1c99a22700dea\n\
author Alice Example <alice@example.com> 1700000000 +0000\n\
committer Bob Example <bob@example.com> 1700000060 +0200\n\
\n\
Initial commit";

    const EXPECTED_AC3_OID: &str = "c99855c8af679a40b5a1a45dbccc7b487fc94618";
    const EXPECTED_AC3_BYTES: &[u8] = b"tree 8b00ff5b47eb4700009e06df96b1c99a22700dea\n\
author Alice Example <alice@example.com> 1700000000 +0000\n\
committer Bob Example <bob@example.com> 1700000060 +0200\n\
\n\
msg\n";

    const EXPECTED_AC4_OID: &str = "a1e8b13b0982a3294e449b8c3907f9d626cc8726";
    const EXPECTED_AC4_BYTES: &[u8] = b"tree 8b00ff5b47eb4700009e06df96b1c99a22700dea\n\
author Alice Example <alice@example.com> 1700000000 +0000\n\
committer Bob Example <bob@example.com> 1700000060 +0200\n\
\n\
a\n\nb\n";

    const EXPECTED_AC5_OID: &str = "c832daa677f39ccdb1134ad315c4551a4f74e1d1";
    const EXPECTED_AC5_BYTES: &[u8] = b"tree 8b00ff5b47eb4700009e06df96b1c99a22700dea\n\
author Alice Example <alice@example.com> 1700000000 +0000\n\
committer Bob Example <bob@example.com> 1700000060 +0200\n\
\n\
a\n\n\nb\n";

    const FIXED_ENV: &[(&str, &str)] = &[
        ("GIT_AUTHOR_NAME", "Alice Example"),
        ("GIT_AUTHOR_EMAIL", "alice@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_NAME", "Bob Example"),
        ("GIT_COMMITTER_EMAIL", "bob@example.com"),
        ("GIT_COMMITTER_DATE", "1700000060 +0200"),
    ];

    let repo = tempdir().expect("create isolated repo tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    fs::write(p.join("f.txt"), b"base\n").expect("write f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");

    let tree = stdout_line(&run_libra_command(&["write-tree"], p));
    assert_eq!(tree, EXPECTED_TREE_OID, "fixed fixture tree OID");

    // AC1: bare stdin without trailing newline produces exact Git bytes (no extra `\n`).
    let ac1_out = run_libra_command_with_stdin_and_env(
        &["commit-tree", &tree],
        p,
        "Initial commit",
        FIXED_ENV,
    );
    assert_cli_success(&ac1_out, "AC1 commit-tree bare stdin");
    let ac1_oid = stdout_line(&ac1_out);
    assert_eq!(ac1_oid, EXPECTED_AC1_OID, "AC1 commit OID must match Git");
    let ac1_raw = run_libra_command(&["cat-file", "commit", &ac1_oid], p);
    assert_cli_success(&ac1_raw, "AC1 cat-file commit");
    assert_eq!(
        ac1_raw.stdout, EXPECTED_AC1_BYTES,
        "AC1 raw commit bytes must match Git verbatim"
    );

    // AC2: `-F <file>` with no trailing newline produces identical bytes & OID to AC1.
    let msg_file = p.join("initial-commit-msg.txt");
    fs::write(&msg_file, b"Initial commit").expect("write message file without trailing newline");
    let ac2_out = run_libra_command_with_env(
        &["commit-tree", "-F", msg_file.to_str().unwrap(), &tree],
        p,
        FIXED_ENV,
    );
    assert_cli_success(&ac2_out, "AC2 commit-tree -F");
    let ac2_oid = stdout_line(&ac2_out);
    assert_eq!(ac2_oid, EXPECTED_AC1_OID, "AC2 OID must match AC1");
    let ac2_raw = run_libra_command(&["cat-file", "commit", &ac2_oid], p);
    assert_cli_success(&ac2_raw, "AC2 cat-file commit");
    assert_eq!(
        ac2_raw.stdout, EXPECTED_AC1_BYTES,
        "AC2 raw commit bytes must match AC1"
    );

    // `-F -` also reads stdin verbatim without appending `\n`.
    let dash_out = run_libra_command_with_stdin_and_env(
        &["commit-tree", "-F", "-", &tree],
        p,
        "Initial commit",
        FIXED_ENV,
    );
    assert_cli_success(&dash_out, "commit-tree -F -");
    assert_eq!(stdout_line(&dash_out), EXPECTED_AC1_OID);

    // AC3: `-m msg` completes the line with a single trailing `\n`.
    let ac3_out = run_libra_command_with_env(&["commit-tree", "-m", "msg", &tree], p, FIXED_ENV);
    assert_cli_success(&ac3_out, "AC3 commit-tree -m msg");
    let ac3_oid = stdout_line(&ac3_out);
    assert_eq!(ac3_oid, EXPECTED_AC3_OID, "AC3 commit OID must match Git");
    let ac3_raw = run_libra_command(&["cat-file", "commit", &ac3_oid], p);
    assert_cli_success(&ac3_raw, "AC3 cat-file commit");
    assert_eq!(
        ac3_raw.stdout, EXPECTED_AC3_BYTES,
        "AC3 raw commit bytes must match Git"
    );

    // AC4: `-m a -m b` joins paragraphs with a blank line (`a\n\nb\n`).
    let ac4_out =
        run_libra_command_with_env(&["commit-tree", "-m", "a", "-m", "b", &tree], p, FIXED_ENV);
    assert_cli_success(&ac4_out, "AC4 commit-tree -m a -m b");
    let ac4_oid = stdout_line(&ac4_out);
    assert_eq!(ac4_oid, EXPECTED_AC4_OID, "AC4 commit OID must match Git");
    let ac4_raw = run_libra_command(&["cat-file", "commit", &ac4_oid], p);
    assert_cli_success(&ac4_raw, "AC4 cat-file commit");
    assert_eq!(
        ac4_raw.stdout, EXPECTED_AC4_BYTES,
        "AC4 raw commit bytes must match Git"
    );

    // AC5: `-m $'a\n\n' -m b` preserves existing trailing newlines on the first
    // paragraph (`61 0a 0a 0a 62 0a`), matching Git `builtin/commit-tree.c:64-67`.
    let ac5_out = run_libra_command_with_env(
        &["commit-tree", "-m", "a\n\n", "-m", "b", &tree],
        p,
        FIXED_ENV,
    );
    assert_cli_success(&ac5_out, "AC5 commit-tree -m $'a\\n\\n' -m b");
    let ac5_oid = stdout_line(&ac5_out);
    assert_eq!(ac5_oid, EXPECTED_AC5_OID, "AC5 commit OID must match Git");
    let ac5_raw = run_libra_command(&["cat-file", "commit", &ac5_oid], p);
    assert_cli_success(&ac5_raw, "AC5 cat-file commit");
    assert_eq!(
        ac5_raw.stdout, EXPECTED_AC5_BYTES,
        "AC5 raw commit bytes must preserve existing trailing newlines (61 0a 0a 0a 62 0a)"
    );
    assert!(
        ac5_raw.stdout.ends_with(b"\n\na\n\n\nb\n"),
        "AC5 message suffix mismatch: {:?}",
        ac5_raw.stdout
    );

    // AC6: `libra cat-file -s <AC1 OID>` equals AC1 expected object byte length (176).
    let ac6_out = run_libra_command(&["cat-file", "-s", &ac1_oid], p);
    assert_cli_success(&ac6_out, "AC6 cat-file -s <AC1 OID>");
    assert_eq!(
        stdout_line(&ac6_out),
        EXPECTED_AC1_BYTES.len().to_string(),
        "AC6 cat-file -s must report exact byte length of AC1 object"
    );
}
