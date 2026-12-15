//! Integration tests for `libra check-mailmap`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, process::Output};

use tempfile::{TempDir, tempdir};

use super::{parse_json_stdout, run_libra_command, run_libra_command_with_stdin};

fn init_repo_with_mailmap(mailmap: &str) -> TempDir {
    let repo = tempdir().unwrap();
    assert!(run_libra_command(&["init"], repo.path()).status.success());
    fs::write(repo.path().join(".mailmap"), mailmap).unwrap();
    repo
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn check_mailmap_resolves_commit_email() {
    let repo = init_repo_with_mailmap("Proper Name <proper@x.com> <commit@x.com>\n");
    let result = run_libra_command(&["check-mailmap", "Whoever <commit@x.com>"], repo.path());
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(out(&result), "Proper Name <proper@x.com>");
}

#[test]
fn check_mailmap_unmatched_passes_through() {
    let repo = init_repo_with_mailmap("Proper <p@x> <c@x>\n");
    let result = run_libra_command(&["check-mailmap", "Nobody <nobody@x>"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(out(&result), "Nobody <nobody@x>");
}

#[test]
fn check_mailmap_reads_stdin() {
    let repo = init_repo_with_mailmap("Proper Name <proper@x.com> <commit@x.com>\n");
    let result = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin"],
        repo.path(),
        "Whoever <commit@x.com>\n",
    );
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(out(&result), "Proper Name <proper@x.com>");
}

#[test]
fn check_mailmap_json_lists_contacts() {
    let repo = init_repo_with_mailmap("Proper <p@x> <c@x>\n");
    let result = run_libra_command(&["--json", "check-mailmap", "Whoever <c@x>"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    let json = parse_json_stdout(&result);
    assert_eq!(json["data"]["contacts"][0].as_str(), Some("Proper <p@x>"));
}

#[test]
fn check_mailmap_no_contacts_is_a_usage_error() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap"], repo.path());
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn check_mailmap_invalid_contact_is_an_error() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap", "no-email-here"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "<no-email-here>\n");
}

#[test]
fn check_mailmap_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["check-mailmap", "X <x@x>"], dir.path());
    assert_eq!(result.status.code(), Some(128));
}

// ---------------------------------------------------------------------------
// Issue #1042: I1042-01 (--stdin keeps positional contacts first)
// ---------------------------------------------------------------------------

#[test]
fn check_mailmap_issue1042_positional_first_line() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin", "Internal Guy <bugs@company.xy>"],
        repo.path(),
        "Other Person <other@example.com>\n",
    );
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("Internal Guy <bugs@company.xy>")
    );
}

#[test]
fn check_mailmap_issue1042_stdin_follows() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin", "Internal Guy <bugs@company.xy>"],
        repo.path(),
        "First Stdin <first@example.com>\nSecond Stdin <second@example.com>\n",
    );
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "Internal Guy <bugs@company.xy>",
            "First Stdin <first@example.com>",
            "Second Stdin <second@example.com>",
        ]
    );
}

#[test]
fn check_mailmap_issue1042_mapped_positional_first() {
    let repo = init_repo_with_mailmap("Proper Guy <proper@company.xy> <bugs@company.xy>\n");
    let result = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin", "Internal Guy <bugs@company.xy>"],
        repo.path(),
        "Other <other@example.com>\n",
    );
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "Proper Guy <proper@company.xy>",
            "Other <other@example.com>",
        ]
    );
}

#[test]
fn check_mailmap_issue1042_empty_stdin_one_line() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin", "Internal Guy <bugs@company.xy>"],
        repo.path(),
        "",
    );
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        "Internal Guy <bugs@company.xy>\n"
    );
}

#[test]
fn check_mailmap_issue1042_stdin_only_empty_exit_0() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command_with_stdin(&["check-mailmap", "--stdin"], repo.path(), "");
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
}

#[test]
fn check_mailmap_issue1042_json_positional_first() {
    let repo = init_repo_with_mailmap("Proper Guy <proper@company.xy> <bugs@company.xy>\n");
    let result = run_libra_command_with_stdin(
        &[
            "--json",
            "check-mailmap",
            "--stdin",
            "Internal Guy <bugs@company.xy>",
        ],
        repo.path(),
        "Other <other@example.com>\n",
    );
    assert_eq!(result.status.code(), Some(0));
    let json = parse_json_stdout(&result);
    assert_eq!(
        json["data"]["contacts"][0].as_str(),
        Some("Proper Guy <proper@company.xy>")
    );
    assert_eq!(
        json["data"]["contacts"][1].as_str(),
        Some("Other <other@example.com>")
    );
}

// ---------------------------------------------------------------------------
// Issue #1042: I1042-02 (bare email & Git-compatible contact parsing)
// ---------------------------------------------------------------------------

#[test]
fn check_mailmap_issue1042_bare_line() {
    // Positional bare email without .mailmap -> <author@example.com>.
    let empty_repo = init_repo_with_mailmap("");
    let pos = run_libra_command(&["check-mailmap", "author@example.com"], empty_repo.path());
    assert_eq!(pos.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&pos.stdout),
        "<author@example.com>\n"
    );

    // TC-3589 form: unmapped bare email via --stdin -> <bugs@company.xx>.
    let unmapped_stdin = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin"],
        empty_repo.path(),
        "bugs@company.xx\n",
    );
    assert_eq!(unmapped_stdin.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&unmapped_stdin.stdout),
        "<bugs@company.xx>\n"
    );

    // TC-3588 form: mapped bare email via --stdin -> New Name <author@example.com>.
    let mapped_repo = init_repo_with_mailmap("New Name <author@example.com>\n");
    let mapped_stdin = run_libra_command_with_stdin(
        &["check-mailmap", "--stdin"],
        mapped_repo.path(),
        "author@example.com\n",
    );
    assert_eq!(mapped_stdin.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&mapped_stdin.stdout),
        "New Name <author@example.com>\n"
    );
}

#[test]
fn check_mailmap_issue1042_empty_angles() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap", "<>"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "<>\n");
}

#[test]
fn check_mailmap_issue1042_bare_text() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap", "no email here"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "<no email here>\n");
}

#[test]
fn check_mailmap_issue1042_missing_gt() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap", "Foo <bar"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&result.stdout), "<Foo <bar>\n");
}

#[test]
fn check_mailmap_issue1042_stdin_blank_line_echo() {
    let repo = init_repo_with_mailmap("");
    let result =
        run_libra_command_with_stdin(&["check-mailmap", "--stdin"], repo.path(), "a@x\n\nb@x\n");
    assert_eq!(result.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&result.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["<a@x>", "<>", "<b@x>"]);
}

#[test]
fn check_mailmap_issue1042_untrimmed_email() {
    let repo = init_repo_with_mailmap("");
    let result = run_libra_command(&["check-mailmap", "  bugs@company.xx  "], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&result.stdout),
        "<  bugs@company.xx  >\n"
    );
}

// ---------------------------------------------------------------------------
// mailmap.blob support, precedence, and fail-closed error propagation
// ---------------------------------------------------------------------------

#[test]
fn check_mailmap_honors_mailmap_blob_and_source_precedence() {
    let repo = init_repo_with_mailmap("Worktree Name <wt@x.com> <shared@x.com>\n");
    let p = repo.path();

    assert!(
        run_libra_command(&["config", "user.name", "Author"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "author@x.com"], p)
            .status
            .success()
    );

    // Commit a blob to serve as `mailmap.blob` (overrides `.mailmap` for <shared@x.com>
    // and adds <blobonly@x.com>).
    fs::write(
        p.join("team.mailmap"),
        "Blob Name <blob@x.com> <shared@x.com>\nBlob Only <bo@x.com> <blobonly@x.com>\n",
    )
    .unwrap();
    assert!(
        run_libra_command(&["add", "team.mailmap"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "add team mailmap", "--no-verify"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "mailmap.blob", "HEAD:team.mailmap"], p)
            .status
            .success()
    );

    // `mailmap.blob` overrides worktree `.mailmap` and resolves blob-only mappings.
    let res_shared = run_libra_command(&["check-mailmap", "Old <shared@x.com>"], p);
    assert_eq!(
        res_shared.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&res_shared.stderr)
    );
    assert_eq!(out(&res_shared), "Blob Name <blob@x.com>");

    let res_blob_only = run_libra_command(&["check-mailmap", "Old <blobonly@x.com>"], p);
    assert_eq!(res_blob_only.status.code(), Some(0));
    assert_eq!(out(&res_blob_only), "Blob Only <bo@x.com>");

    // `mailmap.file` overrides both `.mailmap` and `mailmap.blob`.
    fs::write(
        p.join("override.mailmap"),
        "File Name <file@x.com> <shared@x.com>\n",
    )
    .unwrap();
    assert!(
        run_libra_command(&["config", "mailmap.file", "override.mailmap"], p)
            .status
            .success()
    );
    let res_file_override = run_libra_command(&["check-mailmap", "Old <shared@x.com>"], p);
    assert_eq!(res_file_override.status.code(), Some(0));
    assert_eq!(out(&res_file_override), "File Name <file@x.com>");
    // Entries only in `mailmap.blob` remain active.
    let res_still_blob = run_libra_command(&["check-mailmap", "Old <blobonly@x.com>"], p);
    assert_eq!(res_still_blob.status.code(), Some(0));
    assert_eq!(out(&res_still_blob), "Blob Only <bo@x.com>");
}

#[test]
fn check_mailmap_and_cat_file_fail_closed_on_invalid_configured_mailmap_blob() {
    let repo = init_repo_with_mailmap("");
    let p = repo.path();

    assert!(
        run_libra_command(&["config", "user.name", "Original"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "orig@x.com"], p)
            .status
            .success()
    );
    fs::write(p.join("a.txt"), "hello\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], p).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "init", "--no-verify"], p)
            .status
            .success()
    );

    // 1. Missing/unresolvable explicit `mailmap.blob` must fail closed (exit 128).
    assert!(
        run_libra_command(&["config", "mailmap.blob", "HEAD:does-not-exist"], p)
            .status
            .success()
    );
    let cm_missing = run_libra_command(&["check-mailmap", "Original <orig@x.com>"], p);
    assert_eq!(
        cm_missing.status.code(),
        Some(128),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&cm_missing.stdout),
        String::from_utf8_lossy(&cm_missing.stderr)
    );
    assert!(cm_missing.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&cm_missing.stderr).contains("mailmap.blob"),
        "stderr={}",
        String::from_utf8_lossy(&cm_missing.stderr)
    );

    let cf_missing = run_libra_command(&["cat-file", "--use-mailmap", "-p", "HEAD"], p);
    assert_eq!(
        cf_missing.status.code(),
        Some(128),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&cf_missing.stdout),
        String::from_utf8_lossy(&cf_missing.stderr)
    );
    assert!(cf_missing.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&cf_missing.stderr).contains("mailmap.blob"),
        "stderr={}",
        String::from_utf8_lossy(&cf_missing.stderr)
    );

    // 2. Non-blob explicit `mailmap.blob` (pointing to a commit `HEAD`) must fail closed (exit 128).
    assert!(
        run_libra_command(&["config", "mailmap.blob", "HEAD"], p)
            .status
            .success()
    );
    let cm_commit = run_libra_command(&["check-mailmap", "Original <orig@x.com>"], p);
    assert_eq!(cm_commit.status.code(), Some(128));
    assert!(cm_commit.stdout.is_empty());
    let cm_commit_err = String::from_utf8_lossy(&cm_commit.stderr);
    assert!(
        cm_commit_err.contains("expected a blob"),
        "expected non-blob error, got: {cm_commit_err}"
    );

    let cf_commit = run_libra_command(&["cat-file", "--use-mailmap", "-p", "HEAD"], p);
    assert_eq!(cf_commit.status.code(), Some(128));
    assert!(cf_commit.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&cf_commit.stderr).contains("expected a blob"),
        "stderr={}",
        String::from_utf8_lossy(&cf_commit.stderr)
    );

    // 3. Unresolvable full OID explicit `mailmap.blob` must fail closed (exit 128).
    assert!(
        run_libra_command(
            &[
                "config",
                "mailmap.blob",
                "0000000000000000000000000000000000000001"
            ],
            p
        )
        .status
        .success()
    );
    let cm_oid = run_libra_command(&["check-mailmap", "Original <orig@x.com>"], p);
    assert_eq!(cm_oid.status.code(), Some(128));
    assert!(cm_oid.stdout.is_empty());
}

#[test]
fn check_mailmap_bare_repo_implicit_head_mailmap_absent_is_silent() {
    let bare = tempdir().unwrap();
    assert!(
        run_libra_command(&["init", "--bare", "--vault", "false"], bare.path())
            .status
            .success()
    );
    let res = run_libra_command(&["check-mailmap", "Alice <alice@example.com>"], bare.path());
    assert_eq!(
        res.status.code(),
        Some(0),
        "bare repo without mailmap.blob or HEAD:.mailmap should pass through silently, stderr={}",
        String::from_utf8_lossy(&res.stderr)
    );
    assert_eq!(out(&res), "Alice <alice@example.com>");
}
