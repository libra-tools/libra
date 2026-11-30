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
