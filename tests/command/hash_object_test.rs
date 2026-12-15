//! Tests for `hash-object`, covering Git-compatible blob hashing, stdin input,
//! object writes, and structured output.

use std::fs;
#[cfg(feature = "storage-sqlite")]
use std::path::Path;

#[cfg(feature = "storage-sqlite")]
use sea_orm::{ConnectionTrait, Database, Statement};

#[cfg(feature = "storage-sqlite")]
use super::run_libra_command_with_stdin_and_env;
use super::{
    assert_cli_success, init_repo_via_cli, parse_cli_error_stderr, parse_json_stdout,
    run_libra_command, run_libra_command_with_stdin,
};

#[cfg(feature = "storage-sqlite")]
const OBJECT_INDEX_REJECTION_TRIGGER: &str = "test_reject_object_index_write";

#[cfg(feature = "storage-sqlite")]
async fn set_object_index_write_rejection(repo: &Path, enabled: bool) {
    let db_path = repo.join(".libra/libra.db");
    let conn = Database::connect(format!("sqlite://{}", db_path.display()))
        .await
        .expect("open repository database for object-index fixture");
    let sql = if enabled {
        format!(
            "CREATE TRIGGER {OBJECT_INDEX_REJECTION_TRIGGER} \
             BEFORE INSERT ON object_index BEGIN \
             SELECT RAISE(ABORT, 'test object-index write rejection'); END"
        )
    } else {
        format!("DROP TRIGGER IF EXISTS {OBJECT_INDEX_REJECTION_TRIGGER}")
    };
    conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
        .expect("install object-index rejection fixture");
    conn.close()
        .await
        .expect("close object-index fixture connection");
}

#[tokio::test]
async fn hash_object_file_matches_git_blob_hash() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("hello.txt"), b"hello world\n").expect("write fixture");

    let output = run_libra_command(&["hash-object", "hello.txt"], repo.path());
    assert_cli_success(&output, "hash-object file should succeed");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "3b18e512dba79e4c8300dd08aeb37f8e728b8dad"
    );
    assert!(
        output.stderr.is_empty(),
        "stderr should stay clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn hash_object_stdin_matches_git_blob_hash() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let output = run_libra_command_with_stdin(&["hash-object", "--stdin"], repo.path(), "hello");
    assert_cli_success(&output, "hash-object --stdin should succeed");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
}

#[tokio::test]
async fn hash_object_read_only_uses_sha256_repository_format() {
    let repo = tempfile::tempdir().expect("create temp repo");
    let init = run_libra_command(&["init", "--object-format", "sha256"], repo.path());
    assert_cli_success(&init, "failed to initialize sha256 repository");
    fs::write(repo.path().join("hello.txt"), b"hello world\n").expect("write fixture");

    let output = run_libra_command(&["hash-object", "hello.txt"], repo.path());
    assert_cli_success(
        &output,
        "read-only hash-object should use repository object format",
    );

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "0bd69098bd9b9cc5934a610ab65da429b525361147faa7b5b922919e9a23143d"
    );
}

#[tokio::test]
async fn hash_object_file_works_outside_repository() {
    let dir = tempfile::tempdir().expect("create temp dir");
    fs::write(dir.path().join("hello.txt"), b"hello world\n").expect("write fixture");

    let output = run_libra_command(&["hash-object", "hello.txt"], dir.path());
    assert_cli_success(&output, "read-only hash-object should not require repo");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "3b18e512dba79e4c8300dd08aeb37f8e728b8dad"
    );
}

#[tokio::test]
async fn hash_object_stdin_works_outside_repository() {
    let dir = tempfile::tempdir().expect("create temp dir");

    let output = run_libra_command_with_stdin(&["hash-object", "--stdin"], dir.path(), "hello");
    assert_cli_success(
        &output,
        "read-only hash-object --stdin should not require repo",
    );

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
}

#[tokio::test]
async fn hash_object_no_filters_matches_default_hash() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("hello.txt"), b"hello").expect("write fixture");

    let output = run_libra_command(&["hash-object", "--no-filters", "hello.txt"], repo.path());
    assert_cli_success(&output, "hash-object --no-filters should succeed");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
}

#[tokio::test]
async fn hash_object_stdin_path_matches_raw_hash_and_reports_source_label() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let output = run_libra_command_with_stdin(
        &[
            "hash-object",
            "--stdin",
            "--path=virtual/input.txt",
            "--json",
        ],
        repo.path(),
        "hello",
    );
    assert_cli_success(&output, "hash-object --stdin --path should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["objects"][0]["source"], "virtual/input.txt");
    assert_eq!(
        json["data"]["objects"][0]["oid"],
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
}

#[tokio::test]
async fn hash_object_path_conflicts_with_no_filters() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let output = run_libra_command_with_stdin(
        &[
            "hash-object",
            "--stdin",
            "--path=virtual/input.txt",
            "--no-filters",
        ],
        repo.path(),
        "hello",
    );

    assert_eq!(output.status.code(), Some(129));
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        human.contains("cannot be used with"),
        "expected clap conflict message, got: {human}"
    );
}

#[tokio::test]
async fn hash_object_write_still_requires_repository() {
    let dir = tempfile::tempdir().expect("create temp dir");
    fs::write(dir.path().join("persist.txt"), b"persist me").expect("write fixture");

    let output = run_libra_command(&["hash-object", "-w", "persist.txt"], dir.path());
    assert!(
        !output.status.success(),
        "hash-object -w outside repo should fail"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert!(
        human.contains("not a libra repository"),
        "error should explain repo requirement: {human}"
    );
}

#[tokio::test]
async fn hash_object_write_persists_blob_for_cat_file() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("persist.txt"), b"persist me").expect("write fixture");

    let output = run_libra_command(&["hash-object", "-w", "persist.txt"], repo.path());
    assert_cli_success(&output, "hash-object -w should succeed");
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();

    let type_output = run_libra_command(&["cat-file", "-t", &oid], repo.path());
    assert_cli_success(&type_output, "cat-file should find written blob");
    assert_eq!(String::from_utf8_lossy(&type_output.stdout).trim(), "blob");

    let pretty_output = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    assert_cli_success(&pretty_output, "cat-file -p should print written blob");
    assert_eq!(String::from_utf8_lossy(&pretty_output.stdout), "persist me");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn hash_object_write_retains_terminal_index_failure_for_next_command_repair() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    set_object_index_write_rejection(repo.path(), true).await;

    let output = run_libra_command_with_stdin_and_env(
        &["hash-object", "--stdin", "-w", "--json"],
        repo.path(),
        "persist despite index failure",
        &[("LIBRA_D1_ACCOUNT_ID", "test-account")],
    );
    assert_cli_success(
        &output,
        "local write should succeed with durable cloud-index repair pending",
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["ok"], true);
    let oid = json["data"]["objects"][0]["oid"]
        .as_str()
        .expect("hash-object JSON should contain an oid")
        .to_string();
    assert_eq!(oid.len(), 40);
    let warning = String::from_utf8_lossy(&output.stderr);
    assert!(
        warning.contains("durable repair queue"),
        "warning should describe automatic repair: {warning}"
    );
    let marker = repo
        .path()
        .join(".libra/object-index-repair")
        .join(format!("{oid}.blob.json"));
    assert!(
        marker.is_file(),
        "terminal failure must retain its identity"
    );

    let blocked_sync = run_libra_command(&["cloud", "sync"], repo.path());
    assert_eq!(blocked_sync.status.code(), Some(128));
    let (human, report) = parse_cli_error_stderr(&blocked_sync.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        human.contains(
            "cannot run this operation while durable local object-index repair is pending"
        ),
        "cloud sync must fail before credentials or uploads: {human}"
    );
    assert!(marker.is_file(), "failed repair must retain its marker");

    set_object_index_write_rejection(repo.path(), false).await;

    let persisted = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    assert_cli_success(&persisted, "object payload should remain readable");
    assert_eq!(
        String::from_utf8_lossy(&persisted.stdout),
        "persist despite index failure"
    );
    assert!(
        !marker.exists(),
        "the next schema-aware repository command should repair and retire the marker"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn hash_object_pending_index_honors_exit_code_on_warning_and_keeps_success_payload() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    set_object_index_write_rejection(repo.path(), true).await;

    let output = run_libra_command_with_stdin_and_env(
        &[
            "--json",
            "--exit-code-on-warning",
            "hash-object",
            "--stdin",
            "-w",
        ],
        repo.path(),
        "warning exit payload",
        &[("LIBRA_D1_ACCOUNT_ID", "test-account")],
    );
    assert_eq!(output.status.code(), Some(9));
    assert_eq!(parse_json_stdout(&output)["ok"], true);
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-WARN-001");
    assert!(human.contains("durable repair queue"));

    set_object_index_write_rejection(repo.path(), false).await;

    assert_cli_success(
        &run_libra_command(&["status", "--short"], repo.path()),
        "a later command should repair the warning-exit write",
    );
}

#[tokio::test]
async fn hash_object_batch_prints_successes_before_later_failure() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("first.txt"), b"first").expect("write fixture");

    let output = run_libra_command(&["hash-object", "first.txt", "missing.txt"], repo.path());

    assert!(
        !output.status.success(),
        "missing trailing input should fail the command"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "fe4f02ad058b43f6ed467fdf65b935107529564b"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("failed to read 'missing.txt'"),
        "human stderr should explain unreadable input: {human}"
    );
    assert_eq!(report.error_code, "LBR-IO-001");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn hash_object_partial_write_failure_still_reports_pending_index_repair() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("first.txt"), b"first").expect("write fixture");
    set_object_index_write_rejection(repo.path(), true).await;

    let output = run_libra_command_with_stdin_and_env(
        &["hash-object", "-w", "first.txt", "missing.txt"],
        repo.path(),
        "",
        &[("LIBRA_D1_ACCOUNT_ID", "test-account")],
    );

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "fe4f02ad058b43f6ed467fdf65b935107529564b"
    );
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(human.contains("failed to read 'missing.txt'"));
    assert!(
        !human.contains("durable repair queue"),
        "failed command must keep its primary CLI error envelope free of post-envelope drain warnings: {human}"
    );

    let marker = repo
        .path()
        .join(".libra/object-index-repair")
        .join("fe4f02ad058b43f6ed467fdf65b935107529564b.blob.json");
    assert!(marker.is_file(), "failed indexing must remain repairable");
    let blocked_sync = run_libra_command(&["cloud", "sync"], repo.path());
    assert_eq!(blocked_sync.status.code(), Some(128));
    let (sync_human, sync_report) = parse_cli_error_stderr(&blocked_sync.stderr);
    assert_eq!(sync_report.error_code, "LBR-IO-002");
    assert!(
        sync_human.contains(
            "cannot run this operation while durable local object-index repair is pending"
        ),
        "cloud sync must fail closed while partial-write repair is pending: {sync_human}"
    );
    set_object_index_write_rejection(repo.path(), false).await;
    assert_cli_success(
        &run_libra_command(&["status", "--short"], repo.path()),
        "a later command should repair the partial write",
    );
    assert!(!marker.exists(), "repair should retire the durable marker");
}

#[tokio::test]
async fn hash_object_json_reports_source_size_and_write_mode() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    let output =
        run_libra_command_with_stdin(&["hash-object", "--stdin", "--json"], repo.path(), "hello");
    assert_cli_success(&output, "hash-object --json should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "hash-object");
    assert_eq!(json["data"]["object_type"], "blob");
    assert_eq!(json["data"]["write"], false);
    assert_eq!(json["data"]["objects"][0]["source"], "-");
    assert_eq!(json["data"]["objects"][0]["size"], 5);
    assert_eq!(
        json["data"]["objects"][0]["oid"],
        "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0"
    );
    assert_eq!(json["data"]["objects"][0]["written"], false);
}

#[tokio::test]
async fn hash_object_rejects_non_git_object_type() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("hello.txt"), b"hello").expect("write fixture");

    // A type outside the four Git object types is rejected outright.
    let output = run_libra_command(&["hash-object", "-t", "widget", "hello.txt"], repo.path());
    assert!(
        !output.status.success(),
        "a non-Git object type should fail"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("unsupported object type 'widget'"),
        "human stderr should explain the unsupported type: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("blob, commit, tree, and tag")),
        "hint should list the supported types: {:?}",
        report.hints
    );
}

#[tokio::test]
async fn hash_object_validates_typed_content_and_honors_literally() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("junk.txt"), b"not a commit\n").expect("write fixture");

    // `-t commit` on non-commit content fails validation (cleanly, never panicking).
    let invalid = run_libra_command(&["hash-object", "-t", "commit", "junk.txt"], repo.path());
    assert!(
        !invalid.status.success(),
        "invalid commit content should fail"
    );
    let (human, report) = parse_cli_error_stderr(&invalid.stderr);
    assert!(
        human.contains("invalid commit object"),
        "human stderr should report invalid object: {human}"
    );
    assert!(
        !human.contains("panic") && !human.contains("unwrap"),
        "validation must not surface a panic: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");

    // `--literally` skips validation and still produces a deterministic id.
    let literal = run_libra_command(
        &["hash-object", "-t", "commit", "--literally", "junk.txt"],
        repo.path(),
    );
    assert_cli_success(&literal, "--literally should hash without validation");
    let oid = String::from_utf8_lossy(&literal.stdout).trim().to_string();
    assert_eq!(oid.len(), 40, "expected a 40-hex SHA-1 oid, got: {oid}");
    assert!(oid.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn hash_object_commit_header_byte_handling_matches_git() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    const T: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    // A non-UTF-8 byte in the author name is accepted (Git does too).
    let mut non_utf8 = format!("tree {T}\nauthor A").into_bytes();
    non_utf8.push(0xff);
    non_utf8.extend_from_slice(b" <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nm\n");
    fs::write(repo.path().join("non_utf8"), &non_utf8).expect("write non-utf8 fixture");
    assert_cli_success(
        &run_libra_command(&["hash-object", "-t", "commit", "non_utf8"], repo.path()),
        "non-UTF-8 author byte should be accepted",
    );

    // A NUL byte in the header block is rejected (Git's nulInHeader).
    let mut with_nul = format!("tree {T}\nauthor A").into_bytes();
    with_nul.push(0);
    with_nul.extend_from_slice(b"B <a@b> 0 +0000\ncommitter A <a@b> 0 +0000\n\nm\n");
    fs::write(repo.path().join("with_nul"), &with_nul).expect("write NUL fixture");
    let nul = run_libra_command(&["hash-object", "-t", "commit", "with_nul"], repo.path());
    assert!(
        !nul.status.success(),
        "a NUL byte in the commit header must be rejected"
    );
}

#[tokio::test]
async fn hash_object_typed_oids_match_git_and_write_persists() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());

    // Empty tree → Git's well-known empty-tree SHA-1.
    let empty_tree =
        run_libra_command_with_stdin(&["hash-object", "-t", "tree", "--stdin"], repo.path(), "");
    assert_cli_success(&empty_tree, "empty tree hash");
    assert_eq!(
        String::from_utf8_lossy(&empty_tree.stdout).trim(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );

    // A fixed, valid commit payload → the same id as `git hash-object -t commit`.
    let commit_payload = "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
         author A U Thor <author@example.com> 0 +0000\n\
         committer A U Thor <author@example.com> 0 +0000\n\nmsg\n";
    fs::write(repo.path().join("commit_payload"), commit_payload).expect("write commit payload");
    let commit = run_libra_command(
        &["hash-object", "-t", "commit", "commit_payload"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit hash");
    assert_eq!(
        String::from_utf8_lossy(&commit.stdout).trim(),
        "28ce33cd971c75ff0050d386244c35d7dfaa80ab"
    );

    // A fixed, valid tag payload → the same id as `git hash-object -t tag`.
    let tag_payload = "object 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n\
         type tree\ntag v1\ntagger A U Thor <author@example.com> 0 +0000\n\nmsg\n";
    fs::write(repo.path().join("tag_payload"), tag_payload).expect("write tag payload");
    let tag = run_libra_command(&["hash-object", "-t", "tag", "tag_payload"], repo.path());
    assert_cli_success(&tag, "tag hash");
    assert_eq!(
        String::from_utf8_lossy(&tag.stdout).trim(),
        "df80052480428e6e44da5fa8ae6dc6be7dbb7cab"
    );

    // `-w -t commit` persists a loose commit object that cat-file reads back as a commit.
    let written = run_libra_command(
        &["hash-object", "-w", "-t", "commit", "commit_payload"],
        repo.path(),
    );
    assert_cli_success(&written, "write typed commit object");
    let oid = String::from_utf8_lossy(&written.stdout).trim().to_string();
    assert_eq!(oid, "28ce33cd971c75ff0050d386244c35d7dfaa80ab");
    let type_output = run_libra_command(&["cat-file", "-t", &oid], repo.path());
    assert_cli_success(&type_output, "cat-file -t on written commit");
    assert_eq!(
        String::from_utf8_lossy(&type_output.stdout).trim(),
        "commit"
    );
}

#[tokio::test]
async fn hash_object_stdin_paths_hashes_each_path_in_order() {
    let repo = tempfile::tempdir().expect("create temp repo");
    init_repo_via_cli(repo.path());
    let p = repo.path();
    fs::write(p.join("f1.txt"), b"A\n").expect("write f1");
    fs::write(p.join("f2.txt"), b"BB\n").expect("write f2");

    // Reference hashes computed one path at a time.
    let oid1 = String::from_utf8_lossy(&run_libra_command(&["hash-object", "f1.txt"], p).stdout)
        .trim()
        .to_string();
    let oid2 = String::from_utf8_lossy(&run_libra_command(&["hash-object", "f2.txt"], p).stdout)
        .trim()
        .to_string();

    // --stdin-paths hashes each newline-separated path, one hash per line in order.
    let out =
        run_libra_command_with_stdin(&["hash-object", "--stdin-paths"], p, "f1.txt\nf2.txt\n");
    assert_cli_success(&out, "hash-object --stdin-paths should succeed");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![oid1, oid2],
        "one hash per stdin path, in input order"
    );

    // Records are taken verbatim (no whitespace trimming): a trailing space
    // names a different (missing) file, so hashing must fail rather than
    // silently hashing "f1.txt".
    let bad = run_libra_command_with_stdin(&["hash-object", "--stdin-paths"], p, "f1.txt \n");
    assert!(
        !bad.status.success(),
        "trailing-space path must not be trimmed to an existing file: {}",
        String::from_utf8_lossy(&bad.stdout)
    );
}

#[tokio::test]
async fn hash_object_blake3_roundtrip() {
    let repo = tempfile::tempdir().expect("create temp repo");
    let init = run_libra_command(
        &["init", "--vault", "false", "--object-format", "blake3"],
        repo.path(),
    );
    assert_cli_success(&init, "failed to initialize blake3 repository");
    fs::write(repo.path().join("hello.txt"), b"hello world\n").expect("write fixture");

    let output = run_libra_command(&["hash-object", "-w", "hello.txt"], repo.path());
    assert_cli_success(&output, "hash-object -w blake3");
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(oid.len(), 64, "blake3 blob OID must be 64 hex: {oid}");
    assert!(
        oid.chars().all(|c| c.is_ascii_hexdigit()),
        "blake3 OID must be hex: {oid}"
    );

    let typed = run_libra_command(&["cat-file", "-t", &oid], repo.path());
    assert_cli_success(&typed, "cat-file -t");
    assert_eq!(String::from_utf8_lossy(&typed.stdout).trim(), "blob");

    let printed = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    assert_cli_success(&printed, "cat-file -p");
    assert_eq!(printed.stdout, b"hello world\n");

    let hashed = run_libra_command(&["hash-object", "hello.txt"], repo.path());
    assert_cli_success(&hashed, "hash-object read-only");
    assert_eq!(String::from_utf8_lossy(&hashed.stdout).trim(), oid);
}

#[test]
fn issue1051_stdin_first() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"foo\n").expect("write file1");

    let stdin_only =
        run_libra_command_with_stdin(&["hash-object", "--stdin"], repo.path(), "bar\n");
    assert_cli_success(&stdin_only, "standalone --stdin");
    let expected_stdin = String::from_utf8_lossy(&stdin_only.stdout)
        .trim()
        .to_string();

    let combined =
        run_libra_command_with_stdin(&["hash-object", "--stdin", "file1"], repo.path(), "bar\n");
    assert_cli_success(&combined, "--stdin file1");
    let lines: Vec<String> = String::from_utf8_lossy(&combined.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines[0], expected_stdin);
}

#[test]
fn issue1051_file_second() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"foo\n").expect("write file1");

    let file_only = run_libra_command(&["hash-object", "file1"], repo.path());
    assert_cli_success(&file_only, "standalone file1");
    let expected_file = String::from_utf8_lossy(&file_only.stdout)
        .trim()
        .to_string();

    let combined =
        run_libra_command_with_stdin(&["hash-object", "--stdin", "file1"], repo.path(), "bar\n");
    assert_cli_success(&combined, "--stdin file1");
    let lines: Vec<String> = String::from_utf8_lossy(&combined.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines[1], expected_file);
}

#[test]
fn issue1051_multi_file1() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"first\n").expect("write file1");
    fs::write(repo.path().join("file2"), b"second\n").expect("write file2");

    let expected_file1 =
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "file1"], repo.path()).stdout)
            .trim()
            .to_string();

    let combined = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "file1", "file2"],
        repo.path(),
        "stdin-body\n",
    );
    assert_cli_success(&combined, "--stdin file1 file2");
    let lines: Vec<String> = String::from_utf8_lossy(&combined.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines[1], expected_file1);
}

#[test]
fn issue1051_multi_file2() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"first\n").expect("write file1");
    fs::write(repo.path().join("file2"), b"second\n").expect("write file2");

    let expected_file2 =
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "file2"], repo.path()).stdout)
            .trim()
            .to_string();

    let combined = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "file1", "file2"],
        repo.path(),
        "stdin-body\n",
    );
    assert_cli_success(&combined, "--stdin file1 file2");
    let lines: Vec<String> = String::from_utf8_lossy(&combined.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines[2], expected_file2);
}

#[test]
fn issue1051_stdin_paths_stdin() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    let out = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "--stdin-paths"],
        repo.path(),
        "",
    );
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn issue1051_stdin_paths_file() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"foo\n").expect("write file1");
    let out = run_libra_command_with_stdin(
        &["hash-object", "--stdin-paths", "file1"],
        repo.path(),
        "file1\n",
    );
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn issue1051_stdin_paths_context() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    let out = run_libra_command_with_stdin(
        &["hash-object", "--stdin-paths", "--path=virtual.txt"],
        repo.path(),
        "",
    );
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn issue1051_json_length() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"foo\n").expect("write file1");

    let out = run_libra_command_with_stdin(
        &["--json", "hash-object", "--stdin", "file1"],
        repo.path(),
        "bar\n",
    );
    assert_cli_success(&out, "--json hash-object --stdin file1");
    let json = parse_json_stdout(&out);
    let objects = json["data"]["objects"]
        .as_array()
        .expect("data.objects array");
    assert_eq!(objects.len(), 2);
}

#[test]
fn issue1051_json_order() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"foo\n").expect("write file1");

    let text =
        run_libra_command_with_stdin(&["hash-object", "--stdin", "file1"], repo.path(), "bar\n");
    assert_cli_success(&text, "text hash-object --stdin file1");
    let text_oids: Vec<String> = String::from_utf8_lossy(&text.stdout)
        .lines()
        .map(str::to_string)
        .collect();

    let json_out = run_libra_command_with_stdin(
        &["--json", "hash-object", "--stdin", "file1"],
        repo.path(),
        "bar\n",
    );
    assert_cli_success(&json_out, "json hash-object --stdin file1");
    let json = parse_json_stdout(&json_out);
    let json_oids: Vec<String> = json["data"]["objects"]
        .as_array()
        .expect("data.objects array")
        .iter()
        .map(|entry| entry["oid"].as_str().expect("oid").to_string())
        .collect();
    assert_eq!(json_oids, text_oids);
}

#[test]
fn issue1051_write_stdin() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"file payload\n").expect("write file1");

    let out = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin", "file1"],
        repo.path(),
        "stdin payload\n",
    );
    assert_cli_success(&out, "-w --stdin file1");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let check = run_libra_command(&["cat-file", "-e", &lines[0]], repo.path());
    assert_cli_success(&check, "cat-file -e on stdin object");
}

#[test]
fn issue1051_write_file() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"file payload\n").expect("write file1");

    let out = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin", "file1"],
        repo.path(),
        "stdin payload\n",
    );
    assert_cli_success(&out, "-w --stdin file1");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let check = run_libra_command(&["cat-file", "-e", &lines[1]], repo.path());
    assert_cli_success(&check, "cat-file -e on positional file object");
}

#[test]
fn issue1051_unreadable_exit() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());

    let standalone = run_libra_command(&["hash-object", "does-not-exist.txt"], repo.path());
    let combined = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "does-not-exist.txt"],
        repo.path(),
        "stdin data\n",
    );

    // AC12: exit code equals standalone missing-path invocation.
    assert_eq!(combined.status.code(), standalone.status.code());

    let (standalone_human, standalone_report) = parse_cli_error_stderr(&standalone.stderr);
    let (combined_human, combined_report) = parse_cli_error_stderr(&combined.stderr);

    // AC27: error_code equals standalone missing-path invocation.
    assert_eq!(combined_report.error_code, standalone_report.error_code);

    // AC28: stderr first line equals standalone missing-path invocation.
    assert_eq!(
        combined_human.lines().next(),
        standalone_human.lines().next()
    );
}

#[test]
fn issue1051_unreadable_output() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());

    let stdin_only =
        run_libra_command_with_stdin(&["hash-object", "--stdin"], repo.path(), "stdin data\n");
    assert_cli_success(&stdin_only, "standalone --stdin");

    let combined = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "does-not-exist.txt"],
        repo.path(),
        "stdin data\n",
    );
    assert!(!combined.status.success());
    assert_eq!(combined.stdout, stdin_only.stdout);
}

#[test]
fn issue1051_json_error_no_partial() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());

    let standalone = run_libra_command(
        &["--json", "hash-object", "does-not-exist.txt"],
        repo.path(),
    );
    let combined = run_libra_command_with_stdin(
        &["--json", "hash-object", "--stdin", "does-not-exist.txt"],
        repo.path(),
        "stdin data\n",
    );

    // AC14: stdout bytes equal standalone JSON failure (empty).
    assert_eq!(combined.stdout, standalone.stdout);

    // AC29: exit code equals standalone JSON failure.
    assert_eq!(combined.status.code(), standalone.status.code());

    let standalone_err: serde_json::Value =
        serde_json::from_slice(&standalone.stderr).expect("standalone JSON stderr");
    let combined_err: serde_json::Value =
        serde_json::from_slice(&combined.stderr).expect("combined JSON stderr");

    // AC30: error_code equals standalone JSON failure.
    assert_eq!(combined_err["error_code"], standalone_err["error_code"]);

    // AC31: message equals standalone JSON failure.
    assert_eq!(combined_err["message"], standalone_err["message"]);
}

#[test]
fn issue1051_path_label() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"raw content\n").expect("write file1");

    let out = run_libra_command_with_stdin(
        &[
            "--json",
            "hash-object",
            "--stdin",
            "--path=virtual/in.txt",
            "file1",
        ],
        repo.path(),
        "stdin content\n",
    );
    assert_cli_success(&out, "--json hash-object --stdin --path file1");
    let json = parse_json_stdout(&out);
    // AC32: stdin entry source equals --path value.
    assert_eq!(json["data"]["objects"][0]["source"], "virtual/in.txt");
    // AC15: positional file entry keeps its own path as source.
    assert_eq!(json["data"]["objects"][1]["source"], "file1");
}

#[test]
fn issue1051_path_content() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), b"raw content\n").expect("write file1");

    let standalone = run_libra_command(&["hash-object", "file1"], repo.path());
    assert_cli_success(&standalone, "standalone file1");
    let expected_oid = String::from_utf8_lossy(&standalone.stdout)
        .trim()
        .to_string();

    let out = run_libra_command_with_stdin(
        &[
            "--json",
            "hash-object",
            "--stdin",
            "--path=virtual/in.txt",
            "file1",
        ],
        repo.path(),
        "stdin content\n",
    );
    assert_cli_success(&out, "--json hash-object --stdin --path file1");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["objects"][1]["oid"], expected_oid);
}

#[test]
fn issue1051_no_output_after_failed_path() {
    let repo = tempfile::tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    fs::write(repo.path().join("existing.txt"), b"present\n").expect("write existing.txt");

    let stdin_only =
        run_libra_command_with_stdin(&["hash-object", "--stdin"], repo.path(), "stdin data\n");
    assert_cli_success(&stdin_only, "standalone --stdin");

    let combined = run_libra_command_with_stdin(
        &["hash-object", "--stdin", "missing.txt", "existing.txt"],
        repo.path(),
        "stdin data\n",
    );
    assert!(!combined.status.success());
    assert_eq!(combined.stdout, stdin_only.stdout);
}
