//! Integration tests for `libra mktag` (`#1052` `TC-2931` & `TC-3025` / `t6050-replace.sh#20`).

use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

use super::{
    assert_cli_success, create_committed_repo_via_cli, create_committed_repo_with_format,
    libra_stdout, parse_json_stdout, run_libra_command,
};

fn run_libra_with_stdin_bytes(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    let mut child = super::base_libra_command(args, cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write stdin");
    }
    child.wait_with_output().expect("wait libra")
}

fn run_git_with_stdin_bytes(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
    const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let mut child = Command::new(GIT_BIN)
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", DEV_NULL)
        .env("GIT_CONFIG_SYSTEM", DEV_NULL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write git stdin");
    }
    child.wait_with_output().expect("wait git")
}

#[test]
fn mktag_valid_tags_match_git_hash_and_support_all_object_types() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let commit_oid = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();
    let tree_oid = libra_stdout(&["rev-parse", "HEAD^{tree}"], root)
        .trim()
        .to_string();
    let blob_oid = libra_stdout(&["rev-parse", "HEAD:tracked.txt"], root)
        .trim()
        .to_string();

    // Oracle git repo just for `git hash-object -t tag --stdin` verification.
    let git_dir = tempdir().expect("git tempdir");
    assert!(
        run_git_with_stdin_bytes(&["init", "-q"], git_dir.path(), b"")
            .status
            .success()
    );

    // 1. Tag pointing to commit with body and trailing newlines preserved verbatim.
    let commit_tag = format!(
        "object {commit_oid}\ntype commit\ntag v1.0\ntagger Alice <alice@example.com> 1700000000 +0000\n\nrelease notes\n\n"
    );
    let out = run_libra_with_stdin_bytes(&["mktag"], root, commit_tag.as_bytes());
    assert_cli_success(&out, "mktag commit");
    let tag_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let git_hash = run_git_with_stdin_bytes(
        &["hash-object", "-t", "tag", "--stdin"],
        git_dir.path(),
        commit_tag.as_bytes(),
    );
    assert!(git_hash.status.success());
    assert_eq!(
        tag_oid,
        String::from_utf8_lossy(&git_hash.stdout).trim(),
        "mktag OID must match Git byte-for-byte"
    );

    let cat_type = libra_stdout(&["cat-file", "-t", &tag_oid], root);
    assert_eq!(cat_type.trim(), "tag");
    let cat_raw = run_libra_command(&["cat-file", "tag", &tag_oid], root);
    assert_cli_success(&cat_raw, "cat-file tag");
    assert_eq!(cat_raw.stdout, commit_tag.as_bytes());

    // 2. Tag without body (header-only ending in LF).
    let no_body = format!(
        "object {tree_oid}\ntype tree\ntag tree-tag\ntagger Bob <bob@example.com> 1700000001 -0530\n"
    );
    let tree_out = run_libra_with_stdin_bytes(&["mktag"], root, no_body.as_bytes());
    assert_cli_success(&tree_out, "mktag tree");

    // 3. Tag pointing to blob and nested tag pointing to tag, including binary/non-UTF-8 body.
    let mut blob_tag = format!(
        "object {blob_oid}\ntype blob\ntag blob-tag\ntagger Carol <carol@example.com> 0 +0000\n\n"
    )
    .into_bytes();
    blob_tag.extend_from_slice(b"raw\x00\xffbody\n");
    let blob_tag_out = run_libra_with_stdin_bytes(&["mktag"], root, &blob_tag);
    assert_cli_success(&blob_tag_out, "mktag blob with binary body");
    let inner_tag_oid = String::from_utf8_lossy(&blob_tag_out.stdout)
        .trim()
        .to_string();

    let nested_tag = format!(
        "object {inner_tag_oid}\ntype tag\ntag outer-tag\ntagger Dave <dave@example.com> 1700000002 +0200\n\nchained\n"
    );
    let nested_out = run_libra_with_stdin_bytes(&["mktag"], root, nested_tag.as_bytes());
    assert_cli_success(&nested_out, "mktag tag->tag");
}

#[test]
fn mktag_strict_rejects_malformed_headers_and_target_mismatches() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let commit_oid = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();
    let missing_oid = "0000000000000000000000000000000000000000";

    let invalid_cases = [
        // Empty / unterminated
        "".to_string(),
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger A <a@b> 1 +0000"),
        // Missing tagger (strict default)
        format!("object {commit_oid}\ntype commit\ntag v1\n\nhi\n"),
        // Malformed taggers
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger bad\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger A<a@b> 1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger A <a@b> 01 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger A <a@b> -1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag v1\ntagger A <a@b> 1 0000\n\nhi\n"),
        // Bad tag names
        format!("object {commit_oid}\ntype commit\ntag bad name\ntagger A <a@b> 1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag /lead\ntagger A <a@b> 1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag a..b\ntagger A <a@b> 1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype commit\ntag a.lock\ntagger A <a@b> 1 +0000\n\nhi\n"),
        // Header order / extra header / NUL in header
        format!("type commit\nobject {commit_oid}\ntag v1\ntagger A <a@b> 1 +0000\n\nhi\n"),
        format!(
            "object {commit_oid}\ntype commit\ntag v1\ntagger A <a@b> 1 +0000\nextra header\n\nhi\n"
        ),
        format!("object {commit_oid}\ntype commit\ntag v\x001\ntagger A <a@b> 1 +0000\n\nhi\n"),
        // Missing target & type mismatch
        format!("object {missing_oid}\ntype commit\ntag v1\ntagger A <a@b> 1 +0000\n\nhi\n"),
        format!("object {commit_oid}\ntype tree\ntag v1\ntagger A <a@b> 1 +0000\n\nhi\n"),
    ];

    for (idx, case) in invalid_cases.iter().enumerate() {
        let out = run_libra_with_stdin_bytes(&["mktag"], root, case.as_bytes());
        assert_eq!(
            out.status.code(),
            Some(128),
            "case #{idx} must fail strict mktag with exit 128; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Explicit --no-strict --strict (last-one-wins) also enforces strict check.
    let no_tagger = format!("object {commit_oid}\ntype commit\ntag v1\n\nhi\n");
    let last_strict = run_libra_with_stdin_bytes(
        &["mktag", "--no-strict", "--strict"],
        root,
        no_tagger.as_bytes(),
    );
    assert_eq!(last_strict.status.code(), Some(128));
}

#[test]
fn mktag_no_strict_supports_t6050_replace_and_lenient_tags() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let commit_oid = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    // Create an annotated tag, rewrite it via `--no-strict` (e.g. without tagger
    // and with custom/malformed tagger), then replace original tag (`t6050#20`).
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "orig tag", "mytag"], root),
        "create annotated tag",
    );
    let orig_tag_oid = libra_stdout(&["rev-parse", "mytag"], root)
        .trim()
        .to_string();

    let modified_no_tagger =
        format!("object {commit_oid}\ntype commit\ntag mytag\n\nreplaced tag msg\n");
    let out = run_libra_with_stdin_bytes(
        &["mktag", "--strict", "--no-strict"],
        root,
        modified_no_tagger.as_bytes(),
    );
    assert_cli_success(&out, "mktag --no-strict without tagger");
    let repl_tag_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command(&["replace", &orig_tag_oid, &repl_tag_oid], root),
        "replace tag object",
    );
    let shown = libra_stdout(&["cat-file", "tag", &orig_tag_oid], root);
    assert!(
        shown.contains("replaced tag msg"),
        "cat-file on replaced tag must return --no-strict tag: {shown}"
    );

    // Also verify `--no-strict` permits malformed tagger, missing object, and type mismatch.
    let missing_oid = "1111111111111111111111111111111111111111";
    let weird = format!(
        "object {missing_oid}\ntype tree\ntag weird name\ntagger broken ident\nextra: header\n\nbody\n"
    );
    let weird_out = run_libra_with_stdin_bytes(&["mktag", "--no-strict"], root, weird.as_bytes());
    assert_cli_success(&weird_out, "mktag --no-strict weird tag");
}

#[test]
fn mktag_supports_sha256_bare_repo_and_json_output() {
    // 1. SHA-256
    let repo256 = create_committed_repo_with_format("sha256");
    let root256 = repo256.path();
    let commit256 = libra_stdout(&["rev-parse", "HEAD"], root256)
        .trim()
        .to_string();
    assert_eq!(commit256.len(), 64);

    let payload256 = format!(
        "object {commit256}\ntype commit\ntag v256\ntagger Alice <a@b.c> 1700000000 +0000\n\nhi\n"
    );
    let out256 = run_libra_with_stdin_bytes(&["mktag"], root256, payload256.as_bytes());
    assert_cli_success(&out256, "mktag sha256");
    let oid256 = String::from_utf8_lossy(&out256.stdout).trim().to_string();
    assert_eq!(oid256.len(), 64);

    // Reject 40-hex SHA-1 OID in SHA-256 repo.
    let bad_len = "object 1111111111111111111111111111111111111111\ntype commit\ntag v1\n\nhi\n";
    let bad_out =
        run_libra_with_stdin_bytes(&["mktag", "--no-strict"], root256, bad_len.as_bytes());
    assert_eq!(bad_out.status.code(), Some(128));

    // 2. JSON envelope
    let json_out = run_libra_with_stdin_bytes(&["--json", "mktag"], root256, payload256.as_bytes());
    assert_cli_success(&json_out, "mktag --json");
    let parsed = parse_json_stdout(&json_out);
    assert_eq!(parsed["data"]["tag"], oid256);

    // 3. Bare repo
    let bare = tempdir().expect("bare tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], bare.path()),
        "init bare",
    );
    let bare_payload =
        "object 2222222222222222222222222222222222222222\ntype commit\ntag bare-tag\n\nhi\n";
    let bare_out = run_libra_with_stdin_bytes(
        &["mktag", "--no-strict"],
        bare.path(),
        bare_payload.as_bytes(),
    );
    assert_cli_success(&bare_out, "mktag in bare repo");
}

#[test]
fn mktag_outside_repo_fails() {
    let dir = tempdir().expect("non-repo");
    let out = run_libra_with_stdin_bytes(
        &["mktag", "--no-strict"],
        dir.path(),
        b"object 0000000000000000000000000000000000000000\ntype commit\ntag v1\n\nhi\n",
    );
    assert_eq!(out.status.code(), Some(128));
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn mktag_sqlite_backend_parity() {
    let repo = super::create_committed_sqlite_repo_via_cli();
    let root = repo.path();
    let commit_oid = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    let valid = format!(
        "object {commit_oid}\ntype commit\ntag v-sqlite\ntagger Tester <t@e.org> 1700000000 +0000\n\nsqlite\n"
    );
    let out = run_libra_with_stdin_bytes(&["mktag"], root, valid.as_bytes());
    assert_cli_success(&out, "mktag sqlite");
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(libra_stdout(&["cat-file", "-t", &oid], root).trim(), "tag");

    let no_tagger = format!("object {commit_oid}\ntype commit\ntag v-sqlite-lenient\n\nlenient\n");
    assert_eq!(
        run_libra_with_stdin_bytes(&["mktag"], root, no_tagger.as_bytes())
            .status
            .code(),
        Some(128)
    );
    let ok_lenient =
        run_libra_with_stdin_bytes(&["mktag", "--no-strict"], root, no_tagger.as_bytes());
    assert_cli_success(&ok_lenient, "mktag --no-strict sqlite");
}
