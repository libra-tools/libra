//! Tests log command output ordering and formatting of commit history.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{cmp::min, fs, io::Write, str::FromStr};

use clap::Parser;
use git_internal::{
    Diff,
    hash::ObjectHash,
    internal::object::{blob::Blob, commit::Commit, tree::Tree},
};
#[cfg(feature = "storage-sqlite")]
use libra::internal::{db::get_db_conn_instance, model::reference};
use libra::utils::{object_ext::TreeExt, output::OutputConfig, pager::LIBRA_PAGER_ENV, util};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serial_test::serial;

use super::*;

#[test]
fn test_log_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();

    let output = run_libra_command(&["log", "--oneline"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_log_cli_empty_repository_returns_fatal_128() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["log", "--oneline"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert_eq!(
        report.message,
        "your current branch 'main' does not have any commits yet"
    );
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint == "create a commit first before running 'libra log'."),
        "missing log hint: {:?}",
        report.hints
    );
    assert_eq!(
        stderr,
        "fatal: your current branch 'main' does not have any commits yet\nError-Code: LBR-REPO-003\n\nHint: create a commit first before running 'libra log'."
    );
}

fn lo_f1_repo() -> tempfile::TempDir {
    lo_f1_repo_with_dates("2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z")
}

fn lo_f1_repo_with_dates(author_timestamp: &str, committer_timestamp: &str) -> tempfile::TempDir {
    lo_f1_repo_with_dates_and_committers(author_timestamp, committer_timestamp, None)
}

fn lo_f1_repo_with_distinct_committers() -> tempfile::TempDir {
    let repo = lo_f1_repo_with_dates_and_committers(
        "2026-01-02T03:04:05Z",
        "2026-01-02T03:04:05Z",
        Some(["Xx Committer", "A U Thor", "A U Thor", "A U Thor"]),
    );

    fs::OpenOptions::new()
        .append(true)
        .open(repo.path().join("file"))
        .expect("open file")
        .write_all(b"a\n")
        .expect("append file");
    assert_cli_success(
        &run_libra_command(&["add", "file"], repo.path()),
        "add unmatched committer commit",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "unmatched", "--no-verify"],
            repo.path(),
            &[
                ("GIT_AUTHOR_DATE", "2026-01-02T03:04:05Z"),
                ("GIT_COMMITTER_DATE", "2026-01-02T03:04:05Z"),
                ("GIT_COMMITTER_NAME", "Other Committer"),
                ("GIT_COMMITTER_EMAIL", "other@example.com"),
            ],
        ),
        "commit with unmatched committer",
    );

    repo
}

fn lo_f1_repo_with_dates_and_committers(
    author_timestamp: &str,
    committer_timestamp: &str,
    committer_names: Option<[&str; 4]>,
) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());

    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], repo.path()),
        "configure user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "author@example.com"], repo.path()),
        "configure user.email",
    );

    let commits = [
        ("initial", None),
        ("second", Some("With * Asterisk <xyzzy@frotz.com>")),
        ("third", None),
        ("fourth", Some("Night Fall <nitfol@frobozz.com>")),
    ];

    for (index, (message, author)) in commits.into_iter().enumerate() {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(repo.path().join("file"))
            .expect("open file")
            .write_all(b"a\n")
            .expect("append file");
        assert_cli_success(
            &run_libra_command(&["add", "file"], repo.path()),
            "add file",
        );

        let mut args = vec!["commit", "-m", message, "--no-verify"];
        if let Some(author) = author {
            args.extend(["--author", author]);
        }
        let mut commit_env = vec![
            ("GIT_AUTHOR_DATE", author_timestamp),
            ("GIT_COMMITTER_DATE", committer_timestamp),
        ];
        if let Some(committer_name) = committer_names.map(|names| names[index]) {
            commit_env.push(("GIT_COMMITTER_NAME", committer_name));
            commit_env.push(("GIT_COMMITTER_EMAIL", "committer@example.com"));
        }
        assert_cli_success(
            &run_libra_command_with_env(&args, repo.path(), &commit_env),
            "commit with fixed date",
        );
    }

    repo
}

fn lo_f2_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());

    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], repo.path()),
        "configure user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "author@example.com"], repo.path()),
        "configure user.email",
    );

    for (contents, subject) in [("1", "one"), ("2", "two")] {
        fs::write(repo.path().join("f"), contents).expect("write fixture file");
        assert_cli_success(
            &run_libra_command(&["add", "f"], repo.path()),
            "stage fixture file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", subject, "--no-verify"], repo.path()),
            "commit fixture file",
        );
    }

    for branch in ["aa", "zz"] {
        assert_cli_success(
            &run_libra_command(&["branch", branch], repo.path()),
            "create fixture branch",
        );
    }
    assert_cli_success(
        &run_libra_command(&["tag", "t2"], repo.path()),
        "create lightweight fixture tag",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "ann", "t1"], repo.path()),
        "create annotated fixture tag",
    );

    fs::write(repo.path().join("f"), "3").expect("write fixture file");
    assert_cli_success(
        &run_libra_command(&["add", "f"], repo.path()),
        "stage fixture file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "three", "--no-verify"], repo.path()),
        "commit fixture file",
    );

    for branch in ["octopus-a", "octopus-b"] {
        assert_cli_success(
            &run_libra_command(&["branch", branch], repo.path()),
            "create fixture branch",
        );
    }
    assert_cli_success(
        &run_libra_command(&["tag", "reach"], repo.path()),
        "create fixture tag",
    );

    repo
}

const LO01_REFUSAL_MESSAGE: &str =
    "options '--name-only', '--name-status', '--check', and '-s' cannot be used together";

#[derive(Clone, Copy)]
enum Lo01RefusalPredicate {
    Message,
    Code,
    Exit,
    Stdout,
    Json,
    MachineLines,
    MachineJson,
}

fn lo01_assert_refusal_gate(args: &[&str], predicate: Lo01RefusalPredicate) {
    let repo = lo_f1_repo();
    let mut command_args = match predicate {
        Lo01RefusalPredicate::Json => vec!["--json"],
        Lo01RefusalPredicate::MachineLines | Lo01RefusalPredicate::MachineJson => {
            vec!["--machine"]
        }
        _ => Vec::new(),
    };
    command_args.extend_from_slice(args);
    let output = run_libra_command(&command_args, repo.path());

    match predicate {
        Lo01RefusalPredicate::Message => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let expected = format!("fatal: {LO01_REFUSAL_MESSAGE}");
            assert_eq!(stderr.lines().next(), Some(expected.as_str()));
        }
        Lo01RefusalPredicate::Code => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().nth(1), Some("Error-Code: LBR-CLI-002"));
        }
        Lo01RefusalPredicate::Exit => assert_eq!(output.status.code(), Some(129)),
        Lo01RefusalPredicate::Stdout => assert!(output.stdout.is_empty()),
        Lo01RefusalPredicate::Json => {
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("expected JSON error on stderr");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false,
                    "error_code": "LBR-CLI-002",
                    "category": "cli",
                    "exit_code": 129,
                    "severity": "fatal",
                    "message": LO01_REFUSAL_MESSAGE,
                })
            );
        }
        Lo01RefusalPredicate::MachineLines => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1);
        }
        Lo01RefusalPredicate::MachineJson => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(stderr.lines().next().expect("expected machine error line"))
                    .expect("expected machine error JSON");
            assert_eq!(
                actual,
                serde_json::json!({
                    "ok": false,
                    "error_code": "LBR-CLI-002",
                    "category": "cli",
                    "exit_code": 129,
                    "severity": "fatal",
                    "message": LO01_REFUSAL_MESSAGE,
                })
            );
        }
    }
}

macro_rules! log_refusal_gates {
    ($(($name:ident, [$($arg:expr),+ $(,)?], $predicate:ident)),+ $(,)?) => {
        $(
            #[allow(non_snake_case)]
            #[test]
            fn $name() {
                lo01_assert_refusal_gate(
                    &[$($arg),+],
                    Lo01RefusalPredicate::$predicate,
                );
            }
        )+
    };
}

log_refusal_gates! {
    (lo01_s_then_name_only__msg, ["log", "-1", "--format=%s", "-s", "--name-only"], Message),
    (lo01_s_then_name_only__code, ["log", "-1", "--format=%s", "-s", "--name-only"], Code),
    (lo01_s_then_name_only__exit, ["log", "-1", "--format=%s", "-s", "--name-only"], Exit),
    (lo01_s_then_name_only__stdout, ["log", "-1", "--format=%s", "-s", "--name-only"], Stdout),
    (lo01_s_then_name_only__json, ["log", "-1", "--format=%s", "-s", "--name-only"], Json),
    (lo01_s_then_name_only__machine_lines, ["log", "-1", "--format=%s", "-s", "--name-only"], MachineLines),
    (lo01_s_then_name_only__machine_json, ["log", "-1", "--format=%s", "-s", "--name-only"], MachineJson),

    (lo01_no_patch_then_name_status__msg, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], Message),
    (lo01_no_patch_then_name_status__code, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], Code),
    (lo01_no_patch_then_name_status__exit, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], Exit),
    (lo01_no_patch_then_name_status__stdout, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], Stdout),
    (lo01_no_patch_then_name_status__json, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], Json),
    (lo01_no_patch_then_name_status__machine_lines, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], MachineLines),
    (lo01_no_patch_then_name_status__machine_json, ["log", "-1", "--format=%s", "--name-status", "--no-patch", "--name-status"], MachineJson),

    (lo01_name_only_and_name_status__msg, ["log", "-1", "--format=%s", "--name-only", "--name-status"], Message),
    (lo01_name_only_and_name_status__code, ["log", "-1", "--format=%s", "--name-only", "--name-status"], Code),
    (lo01_name_only_and_name_status__exit, ["log", "-1", "--format=%s", "--name-only", "--name-status"], Exit),
    (lo01_name_only_and_name_status__stdout, ["log", "-1", "--format=%s", "--name-only", "--name-status"], Stdout),
    (lo01_name_only_and_name_status__json, ["log", "-1", "--format=%s", "--name-only", "--name-status"], Json),
    (lo01_name_only_and_name_status__machine_lines, ["log", "-1", "--format=%s", "--name-only", "--name-status"], MachineLines),
    (lo01_name_only_and_name_status__machine_json, ["log", "-1", "--format=%s", "--name-only", "--name-status"], MachineJson),
}

const LO02_REFUSAL_MESSAGE: &str =
    "unexpected value '5' for '--no-abbrev' found; no more were expected";

#[derive(Clone, Copy)]
enum Lo02RefusalPredicate {
    Message,
    Code,
    Exit,
    Stdout,
    Json,
    MachineLines,
    MachineJson,
}

fn lo02_assert_refusal_gate(args: &[&str], predicate: Lo02RefusalPredicate) {
    let repo = lo_f1_repo();
    let mut command_args = match predicate {
        Lo02RefusalPredicate::Json => vec!["--json"],
        Lo02RefusalPredicate::MachineLines | Lo02RefusalPredicate::MachineJson => {
            vec!["--machine"]
        }
        _ => Vec::new(),
    };
    command_args.extend_from_slice(args);
    let output = run_libra_command(&command_args, repo.path());

    match predicate {
        Lo02RefusalPredicate::Message => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let expected = format!("error: {LO02_REFUSAL_MESSAGE}");
            assert_eq!(stderr.lines().next(), Some(expected.as_str()));
        }
        Lo02RefusalPredicate::Code => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().nth(1), Some("Error-Code: LBR-CLI-002"));
        }
        Lo02RefusalPredicate::Exit => assert_eq!(output.status.code(), Some(129)),
        Lo02RefusalPredicate::Stdout => assert!(output.stdout.is_empty()),
        Lo02RefusalPredicate::Json => {
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("expected JSON error on stderr");
            assert_eq!(actual["ok"], false);
            assert_eq!(actual["error_code"], "LBR-CLI-002");
            assert_eq!(actual["category"], "cli");
            assert_eq!(actual["exit_code"], 129);
            assert_eq!(actual["severity"], "error");
            assert_eq!(actual["message"], LO02_REFUSAL_MESSAGE);
            assert!(actual["usage"].as_str().is_some());
        }
        Lo02RefusalPredicate::MachineLines => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1);
        }
        Lo02RefusalPredicate::MachineJson => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(stderr.lines().next().expect("expected machine error line"))
                    .expect("expected machine error JSON");
            assert_eq!(actual["error_code"], "LBR-CLI-002");
            assert_eq!(actual["severity"], "error");
            assert_eq!(actual["message"], LO02_REFUSAL_MESSAGE);
            assert!(actual["usage"].as_str().is_some());
        }
    }
}

macro_rules! log_no_abbrev_refusal_gates {
    ($(($name:ident, $predicate:ident)),+ $(,)?) => {
        $(
            #[allow(non_snake_case)]
            #[test]
            fn $name() {
                lo02_assert_refusal_gate(
                    &["log", "--no-abbrev=5", "--oneline", "-1"],
                    Lo02RefusalPredicate::$predicate,
                );
            }
        )+
    };
}

log_no_abbrev_refusal_gates! {
    (lo02_no_abbrev_with_value__msg, Message),
    (lo02_no_abbrev_with_value__code, Code),
    (lo02_no_abbrev_with_value__exit, Exit),
    (lo02_no_abbrev_with_value__stdout, Stdout),
    (lo02_no_abbrev_with_value__json, Json),
    (lo02_no_abbrev_with_value__machine_lines, MachineLines),
    (lo02_no_abbrev_with_value__machine_json, MachineJson),
}

const LO03_ALL_MATCH_WITH_VALUE_MESSAGE: &str =
    "unexpected value '1' for '--all-match' found; no more were expected";
const LO03_INVALID_PATTERN_MESSAGE: &str = "invalid --grep pattern 'a\\(': regex parse error:";

#[derive(Clone, Copy)]
enum Lo03RefusalPredicate {
    Message,
    Code,
    Exit,
    Stdout,
    Json,
    JsonMessage,
    MachineLines,
    MachineJson,
}

fn lo03_assert_refusal_gate(
    args: &[&str],
    expected_message: &str,
    predicate: Lo03RefusalPredicate,
) {
    let repo = lo_f1_repo();
    let mut command_args = match predicate {
        Lo03RefusalPredicate::Json | Lo03RefusalPredicate::JsonMessage => vec!["--json"],
        Lo03RefusalPredicate::MachineLines | Lo03RefusalPredicate::MachineJson => {
            vec!["--machine"]
        }
        _ => Vec::new(),
    };
    command_args.extend_from_slice(args);
    let output = run_libra_command(&command_args, repo.path());

    match predicate {
        Lo03RefusalPredicate::Message => {
            let prefix = if expected_message.starts_with("unexpected value") {
                "error: "
            } else {
                "fatal: "
            };
            let expected = format!("{prefix}{expected_message}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().next(), Some(expected.as_str()));
        }
        Lo03RefusalPredicate::Code => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("Error-Code: LBR-CLI-002"));
        }
        Lo03RefusalPredicate::Exit => assert_eq!(output.status.code(), Some(129)),
        Lo03RefusalPredicate::Stdout => assert!(output.stdout.is_empty()),
        Lo03RefusalPredicate::Json => {
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("expected JSON error on stderr");
            assert_eq!(actual["ok"], false);
            assert_eq!(actual["error_code"], "LBR-CLI-002");
            assert_eq!(actual["exit_code"], 129);
        }
        Lo03RefusalPredicate::JsonMessage => {
            let actual: serde_json::Value =
                serde_json::from_slice(&output.stderr).expect("expected JSON error on stderr");
            assert!(
                actual["message"]
                    .as_str()
                    .is_some_and(|message| message.starts_with(expected_message))
            );
        }
        Lo03RefusalPredicate::MachineLines => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(stderr.lines().count(), 1);
        }
        Lo03RefusalPredicate::MachineJson => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(stderr.lines().next().expect("expected machine error line"))
                    .expect("expected machine error JSON");
            assert_eq!(actual["error_code"], "LBR-CLI-002");
            assert!(
                actual["message"]
                    .as_str()
                    .is_some_and(|message| message.starts_with(expected_message))
            );
        }
    }
}

macro_rules! log_lo03_refusal_gates {
    ($(($name:ident, $args:expr, $message:expr, $predicate:ident)),+ $(,)?) => {
        $(
            #[allow(non_snake_case)]
            #[test]
            fn $name() {
                lo03_assert_refusal_gate(
                    &$args,
                    $message,
                    Lo03RefusalPredicate::$predicate,
                );
            }
        )+
    };
}

log_lo03_refusal_gates! {
    (lo03_all_match_with_value__msg, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, Message),
    (lo03_all_match_with_value__code, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, Code),
    (lo03_all_match_with_value__exit, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, Exit),
    (lo03_all_match_with_value__stdout, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, Stdout),
    (lo03_all_match_with_value__json, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, Json),
    (lo03_all_match_with_value__machine_lines, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, MachineLines),
    (lo03_all_match_with_value__machine_json, ["log", "--all-match=1", "-1"], LO03_ALL_MATCH_WITH_VALUE_MESSAGE, MachineJson),

    (lo03_invalid_later_pattern__msg, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, Message),
    (lo03_invalid_later_pattern__code, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, Code),
    (lo03_invalid_later_pattern__exit, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, Exit),
    (lo03_invalid_later_pattern__stdout, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, Stdout),
    (lo03_invalid_later_pattern__json, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, Json),
    (lo03_invalid_later_pattern__json_msg, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, JsonMessage),
    (lo03_invalid_later_pattern__machine_lines, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, MachineLines),
    (lo03_invalid_later_pattern__machine_json, ["log", "--format=%s", "--grep=", "--grep=a\\("], LO03_INVALID_PATTERN_MESSAGE, MachineJson),

    (lo03_first_invalid_pattern_reported__msg, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, Message),
    (lo03_first_invalid_pattern_reported__code, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, Code),
    (lo03_first_invalid_pattern_reported__exit, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, Exit),
    (lo03_first_invalid_pattern_reported__stdout, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, Stdout),
    (lo03_first_invalid_pattern_reported__json, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, Json),
    (lo03_first_invalid_pattern_reported__json_msg, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, JsonMessage),
    (lo03_first_invalid_pattern_reported__machine_lines, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, MachineLines),
    (lo03_first_invalid_pattern_reported__machine_json, ["log", "--format=%s", "--grep=a\\(", "--grep=b\\{"], LO03_INVALID_PATTERN_MESSAGE, MachineJson),
}

fn lo03_log_subjects(filters: &[&str]) -> Vec<String> {
    let repo = lo_f1_repo();
    let mut args = vec!["log", "--format=%s"];
    args.extend_from_slice(filters);
    let output = run_libra_command(&args, repo.path());
    assert_cli_success(&output, "log grep filter");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn lo03_multi_grep_union() {
    assert_eq!(
        lo03_log_subjects(&["--grep=i", "--grep=r"]),
        vec!["fourth", "third", "initial"]
    );
}

#[test]
fn lo03_all_match_intersection() {
    assert_eq!(
        lo03_log_subjects(&["--all-match", "--grep=i", "--grep=r"]),
        vec!["third"]
    );
}

#[test]
fn lo03_all_match_three_patterns() {
    assert!(lo03_log_subjects(&["--all-match", "--grep=i", "--grep=r", "--grep=x"]).is_empty());
}

#[test]
fn lo03_empty_pattern_inverted() {
    assert!(lo03_log_subjects(&["--grep=", "--invert-grep"]).is_empty());
}

#[test]
fn lo03_empty_pattern_in_union() {
    assert_eq!(
        lo03_log_subjects(&["--grep=", "--grep=xyz"]),
        vec!["fourth", "third", "second", "initial"]
    );
}

#[test]
fn lo03_all_match_with_empty_pattern() {
    assert_eq!(
        lo03_log_subjects(&["--all-match", "--grep=", "--grep=r"]),
        vec!["fourth", "third"]
    );
}

#[test]
fn lo03_invert_multi_grep() {
    assert_eq!(
        lo03_log_subjects(&["--invert-grep", "--grep=i", "--grep=r"]),
        vec!["second"]
    );
}

#[test]
fn lo03_invert_ignores_all_match() {
    assert_eq!(
        lo03_log_subjects(&["--invert-grep", "--all-match", "--grep=i", "--grep=r"]),
        vec!["second"]
    );
}

#[test]
fn lo03_ignore_case_all_match() {
    assert_eq!(
        lo03_log_subjects(&["-i", "--grep=I", "--grep=R", "--all-match"]),
        vec!["third"]
    );
}

#[test]
fn lo03_fixed_strings_multi() {
    assert_eq!(
        lo03_log_subjects(&["--fixed-strings", "--grep=.", "--grep=r"]),
        vec!["fourth", "third"]
    );
}

#[test]
fn lo03_all_match_without_patterns() {
    assert_eq!(
        lo03_log_subjects(&["--all-match"]),
        vec!["fourth", "third", "second", "initial"]
    );
}

#[test]
fn lo03_all_match_invert_without_patterns() {
    assert_eq!(
        lo03_log_subjects(&["--all-match", "--invert-grep"]),
        vec!["fourth", "third", "second", "initial"]
    );
}

#[test]
fn lo03_repeated_all_match() {
    assert_eq!(
        lo03_log_subjects(&["--all-match", "--all-match", "--grep=i", "--grep=r"]),
        vec!["third"]
    );
}

#[test]
fn lo03_json_all_match() {
    let repo = lo_f1_repo();
    let json_output = run_libra_command(
        &["--json", "log", "--all-match", "--grep=i", "--grep=r"],
        repo.path(),
    );
    assert_cli_success(&json_output, "JSON log grep filter");
    let machine_output = run_libra_command(
        &["--machine", "log", "--all-match", "--grep=i", "--grep=r"],
        repo.path(),
    );
    assert_cli_success(&machine_output, "machine log grep filter");
    let json = parse_json_stdout(&json_output);
    let machine_json = parse_json_stdout(&machine_output);
    let subjects_from_output = |json: &serde_json::Value| {
        json["data"]["commits"]
            .as_array()
            .expect("commits should be an array")
            .iter()
            .map(|commit| {
                commit["subject"]
                    .as_str()
                    .expect("commit subject should be a string")
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            subjects_from_output(&json),
            subjects_from_output(&machine_json)
        ),
        (vec!["third".to_string()], vec!["third".to_string()])
    );
}

fn lo04_log_subjects(filters: &[&str]) -> Vec<String> {
    let repo = lo_f1_repo();
    lo04_log_subjects_in_repo(&repo, filters)
}

fn lo04_log_subjects_in_repo(repo: &tempfile::TempDir, filters: &[&str]) -> Vec<String> {
    lo04_log_subjects_with_command(repo, "log", filters)
}

fn lo04_log_subjects_with_command(
    repo: &tempfile::TempDir,
    command: &str,
    filters: &[&str],
) -> Vec<String> {
    let mut args = vec![command, "--format=%s"];
    args.extend_from_slice(filters);
    let output = run_libra_command(&args, repo.path());
    assert_cli_success(&output, "log identity filter");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn lo04_multi_author_union() {
    assert_eq!(
        lo04_log_subjects(&["--author=Thor", "--author=Aster"]),
        vec!["third", "second", "initial"]
    );
}

#[test]
fn lo04_all_match_multi_author_union() {
    assert_eq!(
        lo04_log_subjects(&["--all-match", "--author=Thor", "--author=Aster"]),
        vec!["third", "second", "initial"]
    );
}

#[test]
fn lo04_grep_and_author_intersection() {
    assert_eq!(
        lo04_log_subjects(&["--author=A U Thor", "--grep=r"]),
        vec!["third"]
    );
}

#[test]
fn lo04_grep_union_and_author() {
    assert_eq!(
        lo04_log_subjects(&["--author=A U Thor", "--grep=s", "--grep=l"]),
        vec!["initial"]
    );
}

#[test]
fn lo04_all_match_grep_with_author_union() {
    assert_eq!(
        lo04_log_subjects(&["--all-match", "--author=Thor", "--author=Night", "--grep=i"]),
        vec!["third", "initial"]
    );
}

#[test]
fn lo04_grep_with_author_union() {
    assert_eq!(
        lo04_log_subjects(&["--author=Thor", "--author=Night", "--grep=i"]),
        vec!["third", "initial"]
    );
}

#[test]
fn lo04_all_match_full_intersection() {
    assert_eq!(
        lo04_log_subjects(&["--all-match", "--author=A U Thor", "--grep=i", "--grep=r"]),
        vec!["third"]
    );
}

#[test]
fn lo04_multi_committer_union() {
    let repo = lo_f1_repo_with_distinct_committers();
    assert_eq!(
        lo04_log_subjects_in_repo(&repo, &["--committer=Thor", "--committer=xx"]),
        vec!["fourth", "third", "second", "initial"]
    );
}

#[test]
fn lo04_author_union_and_committer() {
    let repo = lo_f1_repo_with_distinct_committers();
    assert_eq!(
        lo04_log_subjects_in_repo(
            &repo,
            &["--author=Night", "--author=Aster", "--committer=Thor"]
        ),
        vec!["fourth", "second"]
    );
}

#[test]
fn lo05_short_decoration_order() {
    let repo = lo_f2_repo();
    let output = run_libra_command(&["log", "--decorate=short", "--format=%s%d"], repo.path());
    assert_cli_success(&output, "log with short decorations");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "three (HEAD -> main, tag: reach, octopus-b, octopus-a)\ntwo (tag: t2, tag: t1, zz, aa)\none\n"
    );
}

#[test]
fn lo05_full_decoration_order() {
    let repo = lo_f2_repo();
    let output = run_libra_command(&["log", "--decorate=full", "--format=%s%d"], repo.path());
    assert_cli_success(&output, "log with full decorations");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "three (HEAD -> refs/heads/main, tag: refs/tags/reach, refs/heads/octopus-b, refs/heads/octopus-a)\ntwo (tag: refs/tags/t2, tag: refs/tags/t1, refs/heads/zz, refs/heads/aa)\none\n"
    );
}

#[test]
fn lo05_oneline_decoration_order() {
    let repo = lo_f2_repo();
    let output = run_libra_command(&["log", "--decorate=short", "--oneline", "-2"], repo.path());
    assert_cli_success(&output, "log oneline with decorations");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let second_line = stdout.lines().nth(1).expect("expected a second log line");
    let (_, decoration_and_subject) = second_line
        .split_once(' ')
        .expect("expected a commit hash followed by a space");
    assert_eq!(decoration_and_subject, "(tag: t2, tag: t1, zz, aa) two");
}

#[test]
fn lo05_percent_big_d_order() {
    let repo = lo_f2_repo();
    let output = run_libra_command(
        &["log", "--decorate=short", "--format=%s%D", "-1"],
        repo.path(),
    );
    assert_cli_success(&output, "log with raw decoration placeholder");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "threeHEAD -> main, tag: reach, octopus-b, octopus-a\n"
    );
}

#[test]
fn lo05_json_refs_order_unchanged() {
    let repo = lo_f2_repo();
    let output = run_libra_command(&["--json", "log", "-1"], repo.path());
    assert_cli_success(&output, "JSON log with refs");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("expected JSON log output");
    assert_eq!(
        json["data"]["commits"][0]["refs"],
        serde_json::json!(["HEAD -> main", "tag: reach", "octopus-a", "octopus-b"])
    );
}

#[test]
fn log_identity_patterns_support_separated_values_and_history_alias() {
    let repo = lo_f1_repo_with_distinct_committers();
    let output = run_libra_command(
        &[
            "--max-connections",
            "2",
            "--color",
            "history",
            "--format=%s",
            "--committer",
            "Thor",
            "--committer",
            "xx",
            "--",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "history with repeated committer patterns");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        vec!["fourth", "third", "second", "initial"]
    );
}

#[test]
fn log_identity_repeated_committer_patterns_filter_json_union() {
    let repo = lo_f1_repo_with_distinct_committers();
    let output = run_libra_command(
        &["--json", "log", "--committer=Thor", "--committer=xx"],
        repo.path(),
    );
    assert_cli_success(&output, "JSON log with repeated committer patterns");
    let json = parse_json_stdout(&output);
    let commits = json["data"]["commits"]
        .as_array()
        .expect("commits should be an array");
    let subjects = commits
        .iter()
        .map(|commit| {
            commit["subject"]
                .as_str()
                .expect("subject should be a string")
        })
        .collect::<Vec<_>>();

    assert_eq!(subjects, ["fourth", "third", "second", "initial"]);
    assert_eq!(json["data"]["total"], 4);
}

fn lo02_rev_parse(repo: &tempfile::TempDir, revision: &str) -> String {
    let output = run_libra_command(&["rev-parse", revision], repo.path());
    assert_cli_success(&output, "rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn lo02_log_stdout(repo: &tempfile::TempDir, args: &[&str]) -> String {
    let output = run_libra_command(args, repo.path());
    assert_cli_success(&output, "log");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn lo02_no_abbrev_oneline_full() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(&repo, &["log", "--no-abbrev", "--oneline", "-1"]),
        format!("{full} fourth\n")
    );
}

#[test]
fn lo02_abbrev_commit_then_no_abbrev() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--abbrev-commit", "--no-abbrev", "--oneline", "-1"]
        ),
        format!("{full} fourth\n")
    );
}

#[test]
fn lo02_no_abbrev_then_abbrev_commit() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--no-abbrev", "--abbrev-commit", "--oneline", "-1"]
        ),
        format!("{full} fourth\n")
    );
}

#[test]
fn lo02_abbrev_n_then_no_abbrev() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--abbrev=10", "--no-abbrev", "--oneline", "-1"]
        ),
        format!("{full} fourth\n")
    );
}

#[test]
fn lo02_no_abbrev_then_abbrev_n() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--no-abbrev", "--abbrev=10", "--oneline", "-1"]
        ),
        format!("{} fourth\n", &full[..10])
    );
}

#[test]
fn lo02_no_abbrev_format_h_p() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");
    let parent = lo02_rev_parse(&repo, "HEAD~1");

    assert_eq!(
        lo02_log_stdout(&repo, &["log", "--no-abbrev", "--format=%h %p", "-1"]),
        format!("{full} {parent}\n")
    );
}

#[test]
fn lo02_no_abbrev_parents_oneline() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");
    let parent = lo02_rev_parse(&repo, "HEAD~1");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--no-abbrev", "--parents", "--oneline", "-1"]
        ),
        format!("{full} {parent} fourth\n")
    );
}

#[test]
fn lo02_no_abbrev_children_oneline() {
    let repo = lo_f1_repo();
    let child = lo02_rev_parse(&repo, "HEAD");
    let parent = lo02_rev_parse(&repo, "HEAD~1");

    let output = lo02_log_stdout(
        &repo,
        &["log", "--no-abbrev", "--children", "--oneline", "-2"],
    );
    let parent_line = output
        .lines()
        .find(|line| line.starts_with(&parent))
        .expect("the selected parent commit should be shown");

    assert_eq!(parent_line, format!("{parent} {child} third"));
}

#[test]
fn lo02_repeated_no_abbrev() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");

    assert_eq!(
        lo02_log_stdout(
            &repo,
            &["log", "--no-abbrev", "--no-abbrev", "--oneline", "-1"]
        ),
        format!("{full} fourth\n")
    );
}

#[test]
fn lo02_json_short_hash_unchanged() {
    let repo = lo_f1_repo();
    let full = lo02_rev_parse(&repo, "HEAD");
    let output = run_libra_command(&["--json", "log", "--no-abbrev", "-1"], repo.path());
    assert_cli_success(&output, "json log --no-abbrev");
    let json = parse_json_stdout(&output);

    assert_eq!(json["data"]["commits"][0]["short_hash"], &full[..7]);
}

fn lo01_log_output(args: &[&str]) -> std::process::Output {
    let repo = lo_f1_repo();
    run_libra_command(args, repo.path())
}

#[test]
fn lo01_no_patch_then_stat_shows_stat() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "--no-patch", "--stat", "--stat"]);
    assert_cli_success(&output, "log --no-patch --stat");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.starts_with(" 1 file changed"))
    );
}

#[test]
fn lo01_s_then_shortstat_shows_shortstat() {
    let output = lo01_log_output(&[
        "log",
        "-1",
        "--format=%s",
        "-s",
        "--shortstat",
        "--shortstat",
    ]);
    assert_cli_success(&output, "log -s --shortstat");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.starts_with(" 1 file changed"))
    );
}

#[test]
fn lo01_no_patch_then_patch_with_stat_shows_patch() {
    let output = lo01_log_output(&[
        "log",
        "-1",
        "--format=%s",
        "--no-patch",
        "--patch-with-stat",
        "--patch-with-stat",
    ]);
    assert_cli_success(&output, "log --no-patch --patch-with-stat");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "diff --git a/file b/file")
    );
}

#[test]
fn lo01_patch_no_patch_stat_drops_patch() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "-p", "--no-patch", "--stat"]);
    assert_cli_success(&output, "log -p --no-patch --stat");
    assert!(
        !String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.starts_with("diff --git"))
    );
}

#[test]
fn lo01_name_only_then_no_patch_is_silent() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "--name-only", "--no-patch"]);
    assert_cli_success(&output, "log --name-only --no-patch");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_repeated_no_patch_accepted() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "-s", "-s"]);
    assert_cli_success(&output, "log -s -s");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_stat_then_no_patch_is_silent() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "--stat", "--no-patch"]);
    assert_cli_success(&output, "log --stat --no-patch");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_patch_then_no_patch_is_silent() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "-p", "--no-patch"]);
    assert_cli_success(&output, "log -p --no-patch");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_trailing_no_patch_clears_name_only() {
    let output = lo01_log_output(&[
        "log",
        "-1",
        "--format=%s",
        "-s",
        "--name-only",
        "--no-patch",
    ]);
    assert_cli_success(&output, "log -s --name-only --no-patch");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_combined_short_flags() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "-sp"]);
    assert_cli_success(&output, "log -sp");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "diff --git a/file b/file")
    );
}

#[test]
fn lo01_no_format_flags_is_plain() {
    let output = lo01_log_output(&["log", "-1", "--format=%s"]);
    assert_cli_success(&output, "log without diff format flags");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n");
}

#[test]
fn lo01_stat_alone_shows_stat() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "--stat"]);
    assert_cli_success(&output, "log --stat");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.starts_with(" 1 file changed"))
    );
}

#[test]
fn lo01_patch_alone_shows_patch() {
    let output = lo01_log_output(&["log", "-1", "--format=%s", "-p", "-p"]);
    assert_cli_success(&output, "log -p");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "diff --git a/file b/file")
    );
}

#[test]
fn lo01_stat_clears_no_patch_before_repeated_name_only() {
    let output = lo01_log_output(&[
        "log",
        "-1",
        "--format=%s",
        "-s",
        "--stat",
        "--name-only",
        "--name-only",
    ]);
    assert_cli_success(&output, "log -s --stat --name-only --name-only");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fourth\n\nfile\n");
}

#[test]
fn lo00_date_format_committer_date() {
    let repo = lo_f1_repo();
    let output = run_libra_command(
        &["log", "--format=%cd", "--date=format:%Y-%m-%d", "-1"],
        repo.path(),
    );
    assert_cli_success(&output, "log --date=format:%Y-%m-%d");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "2026-01-02\n");
}

#[test]
fn lo00_date_format_with_space_both_dates() {
    let repo = lo_f1_repo_with_dates("2026-01-02T03:04:05Z", "2026-01-03T04:05:06Z");
    let output = run_libra_command(
        &["log", "--format=%ad|%cd", "--date=format:%Y/%m/%d %H", "-1"],
        repo.path(),
    );
    assert_cli_success(&output, "log --date=format:%Y/%m/%d %H");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "2026/01/02 03|2026/01/03 04\n"
    );
}

#[test]
fn lo00_date_format_medium_header() {
    let repo = lo_f1_repo();
    let output = run_libra_command(&["log", "--date=format:%Y-%m-%d", "-1"], repo.path());
    assert_cli_success(&output, "log --date=format:%Y-%m-%d");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "Date:   2026-01-02"),
        "unexpected log output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn lo00_date_format_fuller_header() {
    let repo = lo_f1_repo();
    let output = run_libra_command(
        &["log", "--pretty=fuller", "--date=format:%F", "-1"],
        repo.path(),
    );
    assert_cli_success(&output, "log --pretty=fuller --date=format:%F");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "AuthorDate: 2026-01-02"),
        "unexpected log output: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn test_log_first_parent_skips_merged_branch_commits() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();

    // main: a unique commit.
    std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo.path()), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "MAIN_ONE", "--no-verify"], repo.path()),
        "commit MAIN_ONE",
    );

    // feature: a side-branch commit with a distinct subject + file.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], repo.path()),
        "switch -c feature",
    );
    std::fs::write(repo.path().join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], repo.path()), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "SIDE_BRANCH", "--no-verify"], repo.path()),
        "commit SIDE_BRANCH",
    );

    // main diverges, then merges feature -> a two-parent merge commit.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    std::fs::write(repo.path().join("a.txt"), "a2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo.path()), "add a2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "MAIN_TWO", "--no-verify"], repo.path()),
        "commit MAIN_TWO",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "feature"], repo.path()),
        "merge feature",
    );

    // Plain log includes the merged side-branch commit; --first-parent omits it.
    let plain = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&plain, "log --oneline");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain_out.contains("SIDE_BRANCH"),
        "plain log should include the side-branch commit:\n{plain_out}"
    );

    let fp = run_libra_command(&["log", "--first-parent", "--oneline"], repo.path());
    assert_cli_success(&fp, "log --first-parent --oneline");
    let fp_out = String::from_utf8_lossy(&fp.stdout);
    assert!(
        !fp_out.contains("SIDE_BRANCH"),
        "--first-parent should omit the merged side-branch commit:\n{fp_out}"
    );
    assert!(
        fp_out.contains("MAIN_TWO"),
        "--first-parent should keep first-parent history:\n{fp_out}"
    );
}

#[test]
fn test_log_pickaxe_s_finds_commit_that_changes_string_count() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();

    // A commit that does NOT touch the needle string.
    std::fs::write(repo.path().join("plain.txt"), "nothing special here\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "plain.txt"], repo.path()),
        "add plain.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "NEEDLE_ABSENT", "--no-verify"],
            repo.path(),
        ),
        "commit NEEDLE_ABSENT",
    );

    // A commit that introduces the needle string.
    std::fs::write(repo.path().join("target.txt"), "line with FINDME token\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "target.txt"], repo.path()),
        "add target.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "NEEDLE_ADDED", "--no-verify"],
            repo.path(),
        ),
        "commit NEEDLE_ADDED",
    );

    let out = run_libra_command(&["log", "-S", "FINDME", "--oneline"], repo.path());
    assert_cli_success(&out, "log -S FINDME");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("NEEDLE_ADDED"),
        "pickaxe -S should include the commit that added the string:\n{stdout}"
    );
    assert!(
        !stdout.contains("NEEDLE_ABSENT"),
        "pickaxe -S should skip commits that don't change the string count:\n{stdout}"
    );
}

#[test]
fn test_log_pickaxe_g_matches_diff_line_regex() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();

    // A commit whose added line does NOT match the regex.
    std::fs::write(repo.path().join("a.txt"), "plain content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], repo.path()),
        "add a.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "GNOMATCH", "--no-verify"], repo.path()),
        "commit GNOMATCH",
    );

    // A commit whose added line matches the regex.
    std::fs::write(repo.path().join("b.txt"), "fn handler_v2() {}\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b.txt"], repo.path()),
        "add b.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "GMATCH", "--no-verify"], repo.path()),
        "commit GMATCH",
    );

    let out = run_libra_command(&["log", "-G", "handler_v[0-9]", "--oneline"], repo.path());
    assert_cli_success(&out, "log -G handler_v[0-9]");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("GMATCH"),
        "-G should match the commit whose diff line matches the regex:\n{stdout}"
    );
    assert!(
        !stdout.contains("GNOMATCH"),
        "-G should skip commits with no matching added/removed line:\n{stdout}"
    );
}

#[test]
fn test_log_skip_omits_leading_commits() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    for tag in ["SK_A", "SK_B", "SK_C"] {
        let file = format!("{tag}.txt");
        std::fs::write(repo.path().join(&file), "x\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", file.as_str()], repo.path()),
            "add skip file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", tag, "--no-verify"], repo.path()),
            "commit skip",
        );
    }

    // Newest is SK_C; --skip 1 -n 1 should show only the 2nd-newest (SK_B).
    let out = run_libra_command(&["log", "--skip", "1", "-n", "1", "--oneline"], repo.path());
    assert_cli_success(&out, "log --skip 1 -n 1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("SK_B"),
        "--skip 1 -n 1 should show the 2nd-newest commit:\n{stdout}"
    );
    assert!(
        !stdout.contains("SK_C"),
        "--skip 1 should omit the newest commit:\n{stdout}"
    );
    assert!(
        !stdout.contains("SK_A"),
        "-n 1 should not reach older commits:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_log_corrupt_head_reference_returns_repo_corrupt() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let db = get_db_conn_instance().await;
    let head = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Head))
        .filter(reference::Column::Remote.is_null())
        .one(&db)
        .await
        .unwrap()
        .expect("expected HEAD row");
    let mut head: reference::ActiveModel = head.into();
    head.name = Set(None);
    head.commit = Set(Some("not-a-valid-hash".to_string()));
    head.update(&db).await.unwrap();

    let output = run_libra_command(&["log", "--oneline"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to resolve HEAD"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("invalid detached HEAD commit hash"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_log_json_output_includes_commit_list() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "log", "-n", "1"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "log");
    assert_eq!(json["data"]["commits"][0]["subject"], "base");
    assert!(json["data"]["commits"][0]["files"].as_array().is_some());
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_quiet_does_not_initialize_pager() {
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

    let args = LogArgs::try_parse_from(["libra", "--oneline"]).unwrap();
    let output = OutputConfig {
        quiet: true,
        ..OutputConfig::default()
    };

    let result = libra::command::log::execute_safe(args, &output).await;
    assert!(
        result.is_ok(),
        "quiet log should not initialize pager: {result:?}"
    );
}

/// M-AMB A3: a revision that cannot be resolved (a genuinely ambiguous short
/// object name, or a nonexistent hex/name) makes `log` exit non-zero with an
/// error instead of silently exiting 0; tokens after `--` and tokens that name
/// existing paths or carry pathspec syntax stay silent pathspecs (Git parity).
#[test]
fn test_log_unresolvable_revision_fails() {
    let repo = create_committed_repo_via_cli();
    let fixture = create_ambiguous_prefix_fixture(repo.path());
    let prefix = fixture.prefix.clone();

    // A3: ambiguous short object name — git-style diagnostic, non-zero exit.
    let output = run_libra_command(&["log", "--oneline", "-1", &prefix], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "log <ambiguous> must fail: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(human.contains(&format!("short object ID {prefix} is ambiguous")));
    assert!(human.contains("The candidates are:"));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(output.stdout.is_empty());

    // A3: nonexistent hex revision — non-zero exit with an error.
    let output = run_libra_command(&["log", "--oneline", "-1", "deadbeef1234"], repo.path());
    assert_ne!(
        output.status.code(),
        Some(0),
        "log <nonexistent hex> must not silently exit 0"
    );
    let (human, _) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("unknown revision or path"),
        "unexpected stderr: {human}"
    );
    assert!(output.stdout.is_empty());

    // A3: nonexistent bare name — same strictness (this used to exit 0, N1).
    let output = run_libra_command(&["log", "--oneline", "-1", "no-such-rev"], repo.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());

    // Parity controls: an existing path and `--`-separated nonexistent tokens
    // stay silent pathspecs (Git exits 0 without output for both).
    let output = run_libra_command(&["log", "--oneline", "-1", "tracked.txt"], repo.path());
    assert_cli_success(&output, "log <existing path> must stay a pathspec");

    let output = run_libra_command(
        &["log", "--oneline", "-1", "--", "no-such-file.zzz"],
        repo.path(),
    );
    assert_cli_success(&output, "log -- <nonexistent> must stay a silent pathspec");

    // A pathspec-glob token before `--` is also a silent pathspec, never an error.
    let output = run_libra_command(&["log", "--oneline", "-1", "*.zzz"], repo.path());
    assert_cli_success(&output, "log '*.zzz' must stay a silent pathspec");
}

#[test]
fn test_log_invalid_since_uses_command_usage_error() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["log", "--since", "not-a-date"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(stderr.starts_with("error: "));
    assert!(stderr.contains("supported formats: YYYY-MM-DD"));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
    assert_eq!(report.severity, "error");
}

#[test]
fn test_log_invalid_decorate_uses_command_usage_error() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "log", "--decorate=bogus"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(
        output.stdout.is_empty(),
        "unexpected stdout: {:?}",
        output.stdout
    );
    assert!(stderr.is_empty(), "unexpected human stderr: {stderr}");
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
    assert_eq!(report.severity, "error");
    assert_eq!(report.message, "invalid --decorate option: bogus");
    assert_eq!(report.hints, vec!["valid options: no, short, full, auto"]);

    // `%D` forcing must not bypass option validation.
    let output = run_log_with_snapshot(
        repo.path(),
        &["--json", "log", "--format=%D", "--decorate=bogus"],
    );
    assert_eq!(output.status.code(), Some(129));
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.message, "invalid --decorate option: bogus");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_log_decorate_no_skips_corrupt_reference_map() {
    let repo = create_committed_repo_via_cli();

    let create_branch = run_libra_command(&["branch", "topic"], repo.path());
    assert!(
        create_branch.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create_branch.stderr)
    );

    let _guard = ChangeDirGuard::new(repo.path());
    let db = get_db_conn_instance().await;
    let topic = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq("topic"))
        .filter(reference::Column::Remote.is_null())
        .one(&db)
        .await
        .unwrap()
        .expect("expected topic branch row");
    let mut topic: reference::ActiveModel = topic.into();
    topic.commit = Set(Some("not-a-valid-hash".to_string()));
    topic.update(&db).await.unwrap();

    let output = run_libra_command(&["log", "--decorate=no", "--oneline"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("base"),
        "expected log output to remain available, got: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_patch_fails_when_commit_blob_is_missing() {
    let repo = create_committed_repo_via_cli();

    let tracked_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let commit: Commit = load_object(&head).expect("expected HEAD commit object");
        let tree: Tree = load_object(&commit.tree_id).expect("expected HEAD tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &std::path::PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in HEAD tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &tracked_blob))
        .expect("failed to delete committed blob");
    std::fs::write(
        repo.path().join("tracked.txt"),
        "mutated worktree fallback\n",
    )
    .expect("failed to mutate worktree file");

    let output = run_libra_command(&["log", "-n", "1", "--patch"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to load blob object"),
        "expected repo corruption error, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_quiet_patch_fails_when_commit_blob_is_missing() {
    let repo = create_committed_repo_via_cli();

    let tracked_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let commit: Commit = load_object(&head).expect("expected HEAD commit object");
        let tree: Tree = load_object(&commit.tree_id).expect("expected HEAD tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &std::path::PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in HEAD tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &tracked_blob))
        .expect("failed to delete committed blob");
    std::fs::write(
        repo.path().join("tracked.txt"),
        "mutated worktree fallback\n",
    )
    .expect("failed to mutate worktree file");

    let output = run_libra_command(&["--quiet", "log", "-n", "1", "--patch"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to load blob object"),
        "expected repo corruption error, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_quiet_stat_respects_selected_history_range() {
    let repo = create_committed_repo_via_cli();

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nsecond\n").unwrap();
    let add_second = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_second.stderr)
    );
    let commit_second = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert!(
        commit_second.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_second.stderr)
    );

    std::fs::write(repo.path().join("tracked.txt"), "tracked\nthird\n").unwrap();
    let add_third = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_third.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_third.stderr)
    );
    let commit_third = run_libra_command(&["commit", "-m", "third", "--no-verify"], repo.path());
    assert!(
        commit_third.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_third.stderr)
    );

    let oldest_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let latest: Commit = load_object(&head).expect("expected latest commit");
        let middle_id = latest.parent_commit_ids[0];
        let middle: Commit = load_object(&middle_id).expect("expected middle commit");
        let oldest_id = middle.parent_commit_ids[0];
        let oldest: Commit = load_object(&oldest_id).expect("expected oldest commit");
        let tree: Tree = load_object(&oldest.tree_id).expect("expected oldest tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &std::path::PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in oldest tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &oldest_blob))
        .expect("failed to delete oldest committed blob");
    std::fs::write(
        repo.path().join("tracked.txt"),
        "mutated worktree fallback\n",
    )
    .expect("failed to mutate worktree file");

    let top_only = run_libra_command(&["--quiet", "log", "-n", "1", "--stat"], repo.path());
    assert!(
        top_only.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&top_only.stderr)
    );

    let output = run_libra_command(&["--quiet", "log", "-n", "2", "--stat"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to load blob object"),
        "expected repo corruption error, got: {stderr}"
    );

    // `--shortstat` reads the same per-commit stats, so quiet mode must validate
    // (and fail on) the missing blob just like `--stat`.
    let short_top = run_libra_command(&["--quiet", "log", "-n", "1", "--shortstat"], repo.path());
    assert!(
        short_top.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&short_top.stderr)
    );
    let short_output =
        run_libra_command(&["--quiet", "log", "-n", "2", "--shortstat"], repo.path());
    let (short_stderr, short_report) = parse_cli_error_stderr(&short_output.stderr);
    assert_eq!(short_output.status.code(), Some(128));
    assert_eq!(short_report.error_code, "LBR-REPO-002");
    assert!(
        short_stderr.contains("failed to load blob object"),
        "expected --shortstat to fail like --stat, got: {short_stderr}"
    );
}

#[test]
fn test_log_json_total_reflects_filtered_scope() {
    let repo = create_committed_repo_via_cli();

    let name_output = run_libra_command(&["config", "user.name", "Other User"], repo.path());
    assert!(
        name_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&name_output.stderr)
    );
    let email_output =
        run_libra_command(&["config", "user.email", "other@example.com"], repo.path());
    assert!(
        email_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&email_output.stderr)
    );

    std::fs::write(
        repo.path().join("tracked.txt"),
        "tracked\nupdated by other\n",
    )
    .expect("failed to update tracked.txt");
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );
    let commit_output = run_libra_command(
        &["commit", "-m", "other update", "--no-verify"],
        repo.path(),
    );
    assert!(
        commit_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_output.stderr)
    );

    let output = run_libra_command(&["--json", "log", "--author", "Other User"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "log");
    assert_eq!(json["data"]["total"], 1);
    let commits = json["data"]["commits"]
        .as_array()
        .expect("commits should be an array");
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0]["author_name"], "Other User");
    assert_eq!(commits[0]["subject"], "other update");
}

#[tokio::test]
#[serial(cwd)]
/// Tests retrieval of commits reachable from a specific commit hash
async fn test_get_reachable_commits() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let commit_id = create_test_commit_tree().await;

    let reachable_commits = get_reachable_commits(commit_id, None).await.unwrap();
    assert_eq!(reachable_commits.len(), 6);
}

#[tokio::test]
#[serial(cwd)]
/// Tests log command execution functionality
async fn test_execute_log() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    let _ = create_test_commit_tree().await;

    // let args = LogArgs { number: Some(1) };
    // execute(args).await;
    let head = Head::current().await;
    // check if the current branch has any commits
    if let Head::Branch(branch_name) = head.to_owned() {
        // Migrated from `Branch::find_branch` (lossy wrapper) to
        // `Branch::find_branch_result` per `docs/development/commands/branch.md` —
        // storage errors no longer silently degrade to "no commits yet".
        match Branch::find_branch_result(&branch_name, None).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                panic!("fatal: your current branch '{branch_name}' does not have any commits yet ")
            }
            Err(err) => {
                panic!("fatal: failed to query branch '{branch_name}': {err:?}")
            }
        }
    }

    let commit_hash = Head::current_commit().await.unwrap().to_string();

    let mut reachable_commits = get_reachable_commits(commit_hash.clone(), None)
        .await
        .unwrap();
    // newest first
    reachable_commits.sort_by_key(|c| std::cmp::Reverse(c.committer.timestamp));

    //the last seven commits
    let max_output_number = min(6, reachable_commits.len());
    let expected_msgs = [
        "Commit_6", "Commit_5", "Commit_4", "Commit_3", "Commit_2", "Commit_1",
    ];
    for (i, commit) in reachable_commits.iter().take(max_output_number).enumerate() {
        let msg = commit.message.trim_start_matches('\n');
        assert_eq!(msg, expected_msgs[i]);
    }
}

/// create a test commit tree structure as graph and create branch (master) head to commit 6
/// return a commit hash of commit 6
///            3 --  6
///          /      /
///    1 -- 2  --  5
//           \   /   \
///            4     7
async fn create_test_commit_tree() -> String {
    let mut commit_1 = Commit::from_tree_id(
        ObjectHash::new(&[1; 20]),
        vec![],
        &format_commit_msg("Commit_1", None),
    );
    commit_1.committer.timestamp = 1;
    // save_object(&commit_1);
    save_object(&commit_1, &commit_1.id).unwrap();

    let mut commit_2 = Commit::from_tree_id(
        ObjectHash::new(&[2; 20]),
        vec![commit_1.id],
        &format_commit_msg("Commit_2", None),
    );
    commit_2.committer.timestamp = 2;
    save_object(&commit_2, &commit_2.id).unwrap();

    let mut commit_3 = Commit::from_tree_id(
        ObjectHash::new(&[3; 20]),
        vec![commit_2.id],
        &format_commit_msg("Commit_3", None),
    );
    commit_3.committer.timestamp = 3;
    save_object(&commit_3, &commit_3.id).unwrap();

    let mut commit_4 = Commit::from_tree_id(
        ObjectHash::new(&[4; 20]),
        vec![commit_2.id],
        &format_commit_msg("Commit_4", None),
    );
    commit_4.committer.timestamp = 4;
    save_object(&commit_4, &commit_4.id).unwrap();

    let mut commit_5 = Commit::from_tree_id(
        ObjectHash::new(&[5; 20]),
        vec![commit_2.id, commit_4.id],
        &format_commit_msg("Commit_5", None),
    );
    commit_5.committer.timestamp = 5;
    save_object(&commit_5, &commit_5.id).unwrap();

    let mut commit_6 = Commit::from_tree_id(
        ObjectHash::new(&[6; 20]),
        vec![commit_3.id, commit_5.id],
        &format_commit_msg("Commit_6", None),
    );
    commit_6.committer.timestamp = 6;
    save_object(&commit_6, &commit_6.id).unwrap();

    let mut commit_7 = Commit::from_tree_id(
        ObjectHash::new(&[7; 20]),
        vec![commit_5.id],
        &format_commit_msg("Commit_7", None),
    );
    commit_7.committer.timestamp = 7;
    save_object(&commit_7, &commit_7.id).unwrap();

    // set current branch head to commit 6
    let head = Head::current().await;
    let branch_name = match head {
        Head::Branch(name) => name,
        _ => panic!("should be branch"),
    };

    Branch::update_branch(&branch_name, &commit_6.id.to_string(), None)
        .await
        .unwrap();

    commit_6.id.to_string()
}

#[tokio::test]
#[serial(cwd)]
/// Tests log command with --oneline parameter
async fn test_log_oneline() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create test commits
    let commit_id = create_test_commit_tree().await;
    let reachable_commits = get_reachable_commits(commit_id, None).await.unwrap();

    // Test oneline format
    let args = LogArgs::try_parse_from(["libra", "--number", "3", "--oneline"]);

    // Since execute function writes to stdout, we'll test the logic directly
    let mut sorted_commits = reachable_commits.clone();
    sorted_commits.sort_by_key(|c| std::cmp::Reverse(c.committer.timestamp));

    let max_commits = std::cmp::min(
        args.unwrap().number.unwrap_or(usize::MAX),
        sorted_commits.len(),
    );

    let expected_msgs = ["Commit_6", "Commit_5", "Commit_4"];
    for (i, commit) in sorted_commits.iter().take(max_commits).enumerate() {
        // Test short hash format (should be 7 characters)
        let short_hash = &commit.id.to_string()[..7];
        assert_eq!(short_hash.len(), 7);

        // Test that commit message parsing works
        let (msg, _) = libra::common_utils::parse_commit_msg(&commit.message);
        assert!(!msg.is_empty());

        // For our test commits, verify the expected format
        assert_eq!(msg.trim(), expected_msgs[i]);
    }
}

#[tokio::test]
#[serial(cwd)]
/// Tests log -p (patch) without pathspec: create A -> commit -> create B -> commit -> assert diffs contain both A and B contents
async fn test_log_patch_no_pathspec() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create file A and commit
    test::ensure_file("A.txt", Some("Content A\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("A.txt")],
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
        message: Some("Add A".to_string()),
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

    // Create file B and commit
    test::ensure_file("B.txt", Some("Content B\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("B.txt")],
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
        message: Some("Add B".to_string()),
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

    let bin_dir = temp_path.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let out_file = temp_path.path().join("less_out.txt");

    // On Windows we inline diff generation to avoid relying on spawned pager
    if cfg!(windows) {
        let diffs = collect_combined_diff_for_commits(2, Vec::new()).await;
        assert!(
            diffs.contains("Content A"),
            "patch should contain A content, got: {}",
            diffs
        );
        assert!(
            diffs.contains("Content B"),
            "patch should contain B content, got: {}",
            diffs
        );
    } else {
        // Unix: create shell script that writes stdin to file
        let less_path = bin_dir.join("less");
        let script = format!("#!/bin/sh\ncat - > \"{}\"\n", out_file.display());
        std::fs::write(&less_path, script.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&less_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Set PATH and run
        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", bin_dir.display(), old_path);
        let _path = test::ScopedEnvVar::set("PATH", &new_path);
        let _git_pager = test::ScopedEnvVar::unset("GIT_PAGER");
        let _env_pager = test::ScopedEnvVar::unset("PAGER");
        let _pager = test::ScopedEnvVar::set(LIBRA_PAGER_ENV, "always");

        let args = LogArgs::try_parse_from(["libra", "--number", "2", "-p"]).unwrap();
        libra::command::log::execute(args).await;

        let combined_out = std::fs::read_to_string(&out_file).unwrap_or_default();
        assert!(
            combined_out.contains("Content A"),
            "patch should contain A content, got: {}",
            combined_out
        );
        assert!(
            combined_out.contains("Content B"),
            "patch should contain B content, got: {}",
            combined_out
        );
    }
}

#[tokio::test]
#[serial(cwd)]
/// Tests log -p with a specific pathspec: commit contains A and B, but log -p A should only include A
async fn test_log_patch_with_pathspec() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create files A and B and commit both in one commit
    test::ensure_file("A.txt", Some("Content A\n"));
    test::ensure_file("B.txt", Some("Content B\n"));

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
        message: Some("Add A and B".to_string()),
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

    let bin_dir = temp_path.path().join("bin2");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let out_file = temp_path.path().join("less_out_pathspec.txt");

    if cfg!(windows) {
        let paths = vec![util::to_workdir_path("A.txt")];
        let diffs = collect_combined_diff_for_commits(1, paths).await;
        assert!(
            diffs.contains("Content A"),
            "patch should contain A content, got: {}",
            diffs
        );
        assert!(
            !diffs.contains("Content B"),
            "patch should not contain B content when pathspec is A, got: {}",
            diffs
        );
    } else {
        let less_path = bin_dir.join("less");
        let script = format!("#!/bin/sh\ncat - > \"{}\"\n", out_file.display());
        std::fs::write(&less_path, script.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&less_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let old_path = std::env::var("PATH").unwrap_or_default();
        let new_path = format!("{}:{}", bin_dir.display(), old_path);
        let _path = test::ScopedEnvVar::set("PATH", &new_path);
        let _git_pager = test::ScopedEnvVar::unset("GIT_PAGER");
        let _env_pager = test::ScopedEnvVar::unset("PAGER");
        let _pager = test::ScopedEnvVar::set(LIBRA_PAGER_ENV, "always");

        let args = LogArgs::try_parse_from(["libra", "-p", "A.txt"]).unwrap();
        libra::command::log::execute(args).await;

        let out = std::fs::read_to_string(out_file).unwrap_or_default();
        assert!(
            out.contains("Content A"),
            "patch should contain A content, got: {}",
            out
        );
        assert!(
            !out.contains("Content B"),
            "patch should not contain B content when pathspec is A, got: {}",
            out
        );
    }
}

async fn collect_combined_diff_for_commits(count: usize, paths: Vec<std::path::PathBuf>) -> String {
    // Get head commit and reachable commits
    let commit_hash = Head::current_commit().await.unwrap().to_string();
    let reachable_commits = get_reachable_commits(commit_hash, None).await.unwrap();

    let max_output_number = std::cmp::min(count, reachable_commits.len());
    let mut out = String::new();
    for commit in reachable_commits.into_iter().take(max_output_number) {
        let tree = load_object::<Tree>(&commit.tree_id).unwrap();
        let new_blobs: Vec<(std::path::PathBuf, ObjectHash)> =
            tree.get_plain_items().expect("storage");

        let old_blobs: Vec<(std::path::PathBuf, ObjectHash)> =
            if !commit.parent_commit_ids.is_empty() {
                let parent = &commit.parent_commit_ids[0];
                let parent_hash = ObjectHash::from_str(&parent.to_string()).unwrap();
                let parent_commit = load_object::<Commit>(&parent_hash).unwrap();
                let parent_tree = load_object::<Tree>(&parent_commit.tree_id).unwrap();
                parent_tree.get_plain_items().expect("storage")
            } else {
                Vec::new()
            };

        let read_content =
            |file: &std::path::PathBuf, hash: &ObjectHash| match load_object::<Blob>(hash) {
                Ok(blob) => blob.data,
                Err(_) => {
                    let file = util::to_workdir_path(file);
                    std::fs::read(&file).unwrap()
                }
            };

        let diffs = Diff::diff(
            old_blobs,
            new_blobs,
            paths.clone().into_iter().collect(),
            read_content,
        );
        for d in diffs {
            out.push_str(&d.data);
        }
    }
    out
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_stat() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("file1.txt", Some("line1\nline2\nline3\n"));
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
        message: Some("Add file1".to_string()),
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

    test::ensure_file("file2.txt", Some("content A\ncontent B\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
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
        message: Some("Add file2".to_string()),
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

    let commit_hash = Head::current_commit().await.unwrap().to_string();
    let commit_id = ObjectHash::from_str(&commit_hash).unwrap();
    let commit = load_object::<Commit>(&commit_id).unwrap();

    let stats = libra::command::log::compute_commit_stat(&commit, Vec::new())
        .await
        .unwrap();

    assert!(!stats.is_empty());
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].path, "file2.txt");
    assert_eq!(stats[0].insertions, 2);
    assert_eq!(stats[0].deletions, 0);

    let stat_output = libra::command::log::format_stat_output(&stats);
    assert!(stat_output.contains("file2.txt"));
    assert!(stat_output.contains("2"));
    assert!(stat_output.contains("1 file"));
    assert!(stat_output.contains("2 insertion"));
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_patch_with_stat_shows_diffstat_before_patch() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("file1.txt", Some("line1\nline2\n"));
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
        message: Some("add file1".to_string()),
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

    test::ensure_file("file1.txt", Some("line1\nline2\nline3\n"));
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
        message: Some("extend file1".to_string()),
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

    // `--patch-with-stat` emits the diffstat block, then the patch.
    let out = run_libra_command(&["log", "--patch-with-stat", "-1"], temp_path.path());
    assert_cli_success(&out, "log --patch-with-stat");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stat_pos = stdout
        .find("1 file changed")
        .expect("diffstat summary present");
    let patch_pos = stdout.find("diff --git").expect("patch body present");
    assert!(
        stat_pos < patch_pos,
        "diffstat must precede the patch body:\n{stdout}"
    );
    assert!(
        stdout.contains("+line3"),
        "patch shows the added line:\n{stdout}"
    );

    // `-p --stat` is the same thing and likewise shows both, in stat-then-patch order.
    let combo = run_libra_command(&["log", "-p", "--stat", "-1"], temp_path.path());
    assert_cli_success(&combo, "log -p --stat");
    let combo_out = String::from_utf8_lossy(&combo.stdout);
    let combo_stat = combo_out.find("1 file changed").expect("stat present");
    let combo_patch = combo_out.find("diff --git").expect("patch present");
    assert!(
        combo_stat < combo_patch,
        "-p --stat: stat before patch:\n{combo_out}"
    );

    // Plain `-p` still shows the patch with no diffstat summary line.
    let patch_only = run_libra_command(&["log", "-p", "-1"], temp_path.path());
    assert_cli_success(&patch_only, "log -p");
    let patch_only_out = String::from_utf8_lossy(&patch_only.stdout);
    assert!(patch_only_out.contains("diff --git"));
    assert!(
        !patch_only_out.contains("1 file changed"),
        "plain -p has no diffstat summary:\n{patch_only_out}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_stat_with_modifications() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("test.txt", Some("line1\nline2\nline3\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test.txt")],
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

    test::ensure_file("test.txt", Some("line1\nline2 modified\nline3\nline4\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("test.txt")],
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
        message: Some("Modify test.txt".to_string()),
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

    let commit_hash = Head::current_commit().await.unwrap().to_string();
    let commit_id = ObjectHash::from_str(&commit_hash).unwrap();
    let commit = load_object::<Commit>(&commit_id).unwrap();

    let stats = libra::command::log::compute_commit_stat(&commit, Vec::new())
        .await
        .unwrap();

    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].path, "test.txt");
    assert_eq!(stats[0].insertions, 2);
    assert_eq!(stats[0].deletions, 1);
}

#[tokio::test]
#[serial(cwd)]
/// Tests log command with commit hash abbreviation parameters
async fn test_log_abbrev_params() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create test commits
    let commit_id = create_test_commit_tree().await;
    let reachable_commits = get_reachable_commits(commit_id, None).await.unwrap();

    // Get the minimum unique hash length calculated by the log command
    let len = libra::utils::util::get_min_unique_hash_length(&reachable_commits);

    // Test with a single commit for consistency
    let commit = reachable_commits.first().unwrap();
    let commit_str = commit.id.to_string();
    let full_hash = commit_str.clone();
    // Extract the full hash length for subsequent oversized-abbreviation boundary tests
    let full_hash_len = full_hash.len();
    // Define an abbreviation length much larger than the hash (e.g., +1000) to simulate an extreme edge case
    let oversized_abbrev = full_hash_len + 1000;

    // Helper function to run log command and get the output
    let run_log_command = |args: &[&str]| -> String {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .arg("log")
            .args(args)
            .output()
            .expect("Failed to execute log command");
        assert!(
            output.status.success(),
            "Log command failed with stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("Failed to parse log output")
    };

    // Helper function to extract the commit hash from log output
    let extract_commit_hash = |output: &str, oneline: bool| -> String {
        if oneline {
            // Oneline format: "hash message"
            output.split_whitespace().next().unwrap().to_string()
        } else {
            // Non-oneline format: "commit hash"
            output
                .lines()
                .find(|line| line.starts_with("commit "))
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_string()
        }
    };

    let oneline_abbrev_over_len = format!("--abbrev={}", full_hash_len + 1);
    let oneline_abbrev_oversized = format!("--abbrev={}", oversized_abbrev);

    let non_oneline_abbrev_over_len = format!("--abbrev={}", full_hash_len + 1);
    let non_oneline_abbrev_oversized = format!("--abbrev={}", oversized_abbrev);

    // Test cases for oneline format
    let oneline_test_cases = vec![
        // (args, expected_hash_length)
        (vec!["--oneline"], len), // Default oneline uses min unique length
        (vec!["--oneline", "--abbrev=0"], 7), // oneline with abbrev=0 uses default 7
        (vec!["--oneline", "--abbrev=5"], 5), // oneline with abbrev=5 uses 5 characters
        (vec!["--oneline", "--no-abbrev-commit"], full_hash_len), // oneline with no_abbrev_commit uses full hash
        (vec!["--oneline", &oneline_abbrev_over_len], full_hash_len),
        (vec!["--oneline", &oneline_abbrev_oversized], full_hash_len),
    ];

    // Test oneline format cases
    for (args, expected_len) in oneline_test_cases {
        let output = run_log_command(&args);
        let hash = extract_commit_hash(&output, true);
        assert_eq!(
            hash.len(),
            expected_len,
            "Failed oneline test with args: {:?}, got hash: '{}' (length: {}), expected length: {}",
            args,
            hash,
            hash.len(),
            expected_len
        );
        // Also verify it's a prefix of the full hash
        assert!(
            commit_str.starts_with(&hash),
            "Hash '{}' is not a prefix of full hash '{}'",
            hash,
            commit_str
        );
    }

    // Test cases for non-oneline format
    let non_oneline_test_cases = vec![
        // (args, expected_hash_length)
        (vec![], full_hash_len),        // Default non-oneline uses full hash
        (vec!["--abbrev-commit"], len), // non-oneline with abbrev_commit uses min unique length
        (vec!["--abbrev-commit", "--abbrev=3"], 3), // non-oneline with abbrev_commit and abbrev=3 uses 3 characters
        (vec!["--abbrev-commit", "--no-abbrev-commit"], full_hash_len), // non-oneline with both uses full hash
        (
            vec!["--abbrev-commit", &non_oneline_abbrev_over_len],
            full_hash_len,
        ),
        (
            vec!["--abbrev-commit", &non_oneline_abbrev_oversized],
            full_hash_len,
        ),
    ];

    // Test non-oneline format cases
    for (args, expected_len) in non_oneline_test_cases {
        let output = run_log_command(&args);
        let hash = extract_commit_hash(&output, false);
        assert_eq!(
            hash.len(),
            expected_len,
            "Failed non-oneline test with args: {:?}, got hash: '{}' (length: {}), expected length: {}",
            args,
            hash,
            hash.len(),
            expected_len
        );
        // Also verify it's a prefix of the full hash
        assert!(
            commit_str.starts_with(&hash),
            "Hash '{}' is not a prefix of full hash '{}'",
            hash,
            commit_str
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_graph() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let commit_id = create_test_commit_tree().await;

    let args = LogArgs::try_parse_from(["libra", "--number", "6", "--graph"]).unwrap();
    assert!(args.graph);

    let mut graph_state = libra::command::log::GraphState::new();

    let commit_hash = ObjectHash::from_str(&commit_id).unwrap();
    let commit = load_object::<Commit>(&commit_hash).unwrap();

    let rendered = graph_state.render(&commit);
    assert!(!rendered.prefix.is_empty());
    assert!(rendered.prefix.contains('*'));
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_graph_simple_chain() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("file1.txt", Some("content1\n"));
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
        message: Some("First commit".to_string()),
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

    test::ensure_file("file2.txt", Some("content2\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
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

    let commit_hash = Head::current_commit().await.unwrap().to_string();
    let reachable_commits = get_reachable_commits(commit_hash, None).await.unwrap();

    let mut graph_state = libra::command::log::GraphState::new();

    for commit in reachable_commits.iter().take(2) {
        let rendered = graph_state.render(commit);
        assert!(rendered.prefix.starts_with("* ") || rendered.prefix.contains("* "));
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_stat_and_graph_combined() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("combo.txt", Some("line1\nline2\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("combo.txt")],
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
        message: Some("Add combo file".to_string()),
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

    let args = LogArgs::try_parse_from(["libra", "--graph", "--stat"]).unwrap();
    assert!(args.graph);
    assert!(args.stat);

    let commit_hash = Head::current_commit().await.unwrap().to_string();
    let commit_id = ObjectHash::from_str(&commit_hash).unwrap();
    let commit = load_object::<Commit>(&commit_id).unwrap();

    let stats = libra::command::log::compute_commit_stat(&commit, Vec::new())
        .await
        .unwrap();
    assert_eq!(stats.len(), 1);

    let mut graph_state = libra::command::log::GraphState::new();
    let rendered = graph_state.render(&commit);
    assert!(!rendered.prefix.is_empty());
}

fn run_log_cmd(args: &[&str], cwd: &std::path::Path) -> (std::process::ExitStatus, String, String) {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(cwd)
        .arg("log")
        .args(args)
        .output()
        .expect("Failed to execute log command");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (output.status, stdout, stderr)
}

fn run_libra_cmd(
    args: &[&str],
    cwd: &std::path::Path,
) -> (std::process::ExitStatus, String, String) {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("Failed to execute libra command");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (output.status, stdout, stderr)
}

fn count_commit_lines(output: &str) -> usize {
    output.lines().filter(|l| l.starts_with("commit ")).count()
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_short_number_flag_equivalent_to_number() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let _ = create_test_commit_tree().await;

    let (status_short, out_short, err_short) = run_log_cmd(&["-2"], temp_path.path());
    assert!(status_short.success(), "log -2 failed: {err_short}");

    let (status_long, out_long, err_long) = run_log_cmd(&["-n", "2"], temp_path.path());
    assert!(status_long.success(), "log -n 2 failed: {err_long}");

    let short_count = count_commit_lines(&out_short);
    let long_count = count_commit_lines(&out_long);

    assert_eq!(short_count, 2);
    assert_eq!(long_count, 2);
    assert_eq!(short_count, long_count);
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_short_number_flag_multi_digit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let _ = create_test_commit_tree().await;

    let (status_long, out_long, err_long) = run_log_cmd(&["-n", "10"], temp_path.path());
    assert!(status_long.success(), "log -n 10 failed: {err_long}");

    let expected_count = count_commit_lines(&out_long);

    let (status_short, out_short, err_short) = run_log_cmd(&["-10"], temp_path.path());
    assert!(status_short.success(), "log -10 failed: {err_short}");

    let short_count = count_commit_lines(&out_short);
    assert_eq!(short_count, expected_count);
}

#[tokio::test]
#[serial(cwd)]
/// Ensure `log -- -2` treats `-2` as a pathspec, not as `-n 2`.
async fn test_log_double_dash_disables_short_number_rewrite() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Commit a normal file first.
    test::ensure_file("a.txt", Some("A\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("a.txt")],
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
        message: Some("Add a".to_string()),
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

    // Commit a file named "-2" to validate pathspec handling.
    test::ensure_file("-2", Some("dash\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("-2")],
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
        message: Some("Add dash".to_string()),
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

    let (status, out, err) = run_log_cmd(&["--", "-2"], temp_path.path());
    assert!(status.success(), "log -- -2 failed: {err}");

    // Only the commit touching "-2" should be listed.
    assert_eq!(count_commit_lines(&out), 1);
    assert!(out.contains("Add dash"));
}

#[tokio::test]
#[serial(cwd)]
/// Ensure `log` rewrite does not trigger when `log` is a positional path for another subcommand.
async fn test_add_with_log_path_does_not_trigger_log_rewrite() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create files named "log" and "-2".
    test::ensure_file("log", Some("logfile\n"));
    test::ensure_file("-2", Some("dashfile\n"));

    let (status_add, _out_add, err_add) =
        run_libra_cmd(&["add", "log", "--", "-2"], temp_path.path());
    assert!(status_add.success(), "add failed: {err_add}");

    let (status_status, out_status, err_status) =
        run_libra_cmd(&["status", "--porcelain"], temp_path.path());
    assert!(
        status_status.success(),
        "status --porcelain failed: {err_status}"
    );

    // Both files should be staged (porcelain v1 uses "A  <path>").
    assert!(out_status.lines().any(|l| l == "A  log"));
    assert!(out_status.lines().any(|l| l == "A  -2"));
}

#[tokio::test]
#[serial(cwd)]
/// Ensure `libra -- log -2` treats `log` as the subcommand and rewrites `-2` correctly.
async fn test_log_short_number_flag_with_double_dash_before_subcommand() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let _ = create_test_commit_tree().await;

    let (status, out, err) = run_libra_cmd(&["--", "log", "-2"], temp_path.path());
    assert!(status.success(), "libra -- log -2 failed: {err}");
    assert_eq!(count_commit_lines(&out), 2);
}

#[test]
fn test_log_machine_output_is_single_line_json() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--machine", "log", "-n", "1"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine output should be exactly one non-empty line, got: {stdout}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(non_empty_lines[0]).expect("machine output should be valid JSON");
    assert_eq!(parsed["command"], "log");
    assert!(parsed["data"]["commits"].as_array().is_some());
}

#[test]
fn test_log_json_root_commit_has_empty_parents_and_added_files() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "log", "-n", "1"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    let commit = &json["data"]["commits"][0];

    // Root commit has no parents.
    let parents = commit["parents"]
        .as_array()
        .expect("parents should be an array");
    assert!(parents.is_empty(), "root commit should have no parents");

    // Root commit files should all be "added".
    let files = commit["files"]
        .as_array()
        .expect("files should be an array");
    assert!(
        !files.is_empty(),
        "root commit should have at least one file"
    );
    for file in files {
        assert_eq!(
            file["status"], "added",
            "root commit files should all be 'added', got: {}",
            file["status"]
        );
    }
}

#[test]
fn test_log_json_since_filter_restricts_results() {
    let repo = create_committed_repo_via_cli();

    // The committed repo has one commit. Querying with --since far in the future
    // should return zero commits.
    let output = run_libra_command(&["--json", "log", "--since", "2099-01-01"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    let commits = json["data"]["commits"]
        .as_array()
        .expect("commits should be an array");
    assert!(
        commits.is_empty(),
        "no commits should match a future --since date"
    );
}

#[test]
fn test_log_json_oneline_flag_does_not_alter_schema() {
    let repo = create_committed_repo_via_cli();

    let plain = run_libra_command(&["--json", "log", "-n", "1"], repo.path());
    let with_oneline = run_libra_command(&["--json", "log", "-n", "1", "--oneline"], repo.path());
    assert!(plain.status.success());
    assert!(with_oneline.status.success());

    let plain_json = parse_json_stdout(&plain);
    let oneline_json = parse_json_stdout(&with_oneline);

    // JSON schema should be identical regardless of --oneline.
    assert_eq!(
        plain_json["data"]["commits"][0]["hash"],
        oneline_json["data"]["commits"][0]["hash"]
    );
    assert_eq!(
        plain_json["data"]["commits"][0]["subject"],
        oneline_json["data"]["commits"][0]["subject"]
    );
    assert_eq!(
        plain_json["data"]["commits"][0]["author_name"],
        oneline_json["data"]["commits"][0]["author_name"]
    );
}

// ============================================================================
// --grep 参数测试
// ============================================================================

// Test grep parameter parsing
#[test]
fn test_log_args_grep() {
    let args = LogArgs::parse_from(["libra", "--grep", "fix"]);
    assert_eq!(args.grep, vec!["fix".to_string()]);

    let args = LogArgs::parse_from(["libra"]);
    assert!(args.grep.is_empty());
}

// Test grep combined with other arguments
#[test]
fn test_grep_with_other_args() {
    let args = LogArgs::parse_from(["libra", "--grep", "feature", "--oneline", "-n", "5"]);
    assert_eq!(args.grep, vec!["feature".to_string()]);
    assert!(args.oneline);
    assert_eq!(args.number, Some(5));
}

// Test case-sensitive matching
#[test]
fn test_grep_case_sensitive() {
    let args = LogArgs::parse_from(["libra", "--grep", "FIX"]);
    assert_eq!(args.grep, vec!["FIX".to_string()]);
}

// Test empty string grep
#[test]
fn test_grep_empty_string() {
    let args = LogArgs::parse_from(["libra", "--grep", ""]);
    assert_eq!(args.grep, vec!["".to_string()]);
}

// Test graph with grep combination
#[test]
fn test_graph_with_grep() {
    let args = LogArgs::parse_from(["libra", "--graph", "--grep", "fix"]);
    assert!(args.graph);
    assert_eq!(args.grep, vec!["fix".to_string()]);
}

// Integration test: verify actual filtering behavior
#[tokio::test]
#[serial(cwd)]
async fn test_log_grep_filtering() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create first commit: fix message
    test::ensure_file("file1.txt", Some("content1\n"));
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
        message: Some("fix: bug fix".to_string()),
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

    // Create second commit: feat message
    test::ensure_file("file2.txt", Some("content2\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file2.txt")],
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
        message: Some("feat: new feature".to_string()),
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

    // Create third commit: docs message
    test::ensure_file("file3.txt", Some("content3\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from("file3.txt")],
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
        message: Some("docs: update readme".to_string()),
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

    // Test grep "fix" - should only show the fix commit
    let (status, stdout, stderr) = run_log_cmd(&["--grep", "fix"], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    assert!(stdout.contains("fix: bug fix"));
    assert!(!stdout.contains("feat: new feature"));
    assert!(!stdout.contains("docs: update readme"));

    // Test grep "feat" - should only show the feat commit
    let (status, stdout, stderr) = run_log_cmd(&["--grep", "feat"], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    assert!(stdout.contains("feat: new feature"));
    assert!(!stdout.contains("fix: bug fix"));
    assert!(!stdout.contains("docs: update readme"));

    // Test grep "nonexistent" - should show no commits
    let (status, stdout, stderr) = run_log_cmd(&["--grep", "nonexistent"], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    assert!(!stdout.contains("fix: bug fix"));
    assert!(!stdout.contains("feat: new feature"));
    assert!(!stdout.contains("docs: update readme"));
    // With no matches, stdout should be empty
    assert!(stdout.is_empty());

    // Test empty grep pattern - should show all commits
    let (status, stdout, stderr) = run_log_cmd(&["--grep", ""], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    assert!(stdout.contains("fix: bug fix"));
    assert!(stdout.contains("feat: new feature"));
    assert!(stdout.contains("docs: update readme"));

    // Test case-sensitive matching - "Fix" should not match "fix"
    let (status, stdout, stderr) = run_log_cmd(&["--grep", "Fix"], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    assert!(!stdout.contains("fix: bug fix"));
    assert!(!stdout.contains("feat: new feature"));
    assert!(!stdout.contains("docs: update readme"));
    assert!(stdout.is_empty());

    // Test case-insensitive should not work (we document case-sensitive)
    // but that's the intended behavior

    // Test grep with -n limit
    let (status, stdout, stderr) = run_log_cmd(&["--grep", "fix", "-n", "1"], temp_path.path());
    assert!(status.success(), "log --grep failed: {stderr}");
    // Should show at most 1 commit with "fix"
    let commit_count = count_commit_lines(&stdout);
    assert_eq!(commit_count, 1);
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_reverse_outputs_oldest_first() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
        message: Some("first".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    test::ensure_file("b.txt", Some("b\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["b.txt".into()],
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
        message: Some("second".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let (_, out, _) = run_log_cmd(&["--oneline", "--reverse"], temp_path.path());
    let first_idx = out.find("first").expect("first commit should appear");
    let second_idx = out.find("second").expect("second commit should appear");
    assert!(
        first_idx < second_idx,
        "--reverse should list oldest first: {out}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_range_excludes_start_commit() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
        message: Some("base".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;
    let base = Head::current_commit().await.unwrap();

    test::ensure_file("b.txt", Some("b\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["b.txt".into()],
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
        message: Some("tip".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let (_, out, _) = run_log_cmd(
        &["--oneline", "--range", &format!("{}..HEAD", base)],
        temp_path.path(),
    );
    assert!(out.contains("tip"), "range should include tip: {out}");
    assert!(!out.contains("base"), "range should exclude base: {out}");
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_all_includes_branches() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("a.txt", Some("a\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
        message: Some("main only".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("side".to_string()),
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: false,
        all: false,
        contains: vec![],
        no_contains: vec![],
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        column: None,
        verbose: 0,
        ..Default::default()
    })
    .await;

    test::ensure_file("side.txt", Some("side\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["side.txt".into()],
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
        message: Some("side only".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let (_, out, _) = run_log_cmd(&["--oneline", "--all"], temp_path.path());
    assert!(
        out.contains("side only"),
        "--all should include side branch: {out}"
    );
    assert!(
        out.contains("main only"),
        "--all should include main branch: {out}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_follow_detects_rename() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("old.txt", Some("content\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["old.txt".into()],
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
        message: Some("add old".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    std::fs::remove_file(temp_path.path().join("old.txt")).unwrap();
    test::ensure_file("new.txt", Some("content\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["old.txt".into(), "new.txt".into()],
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
        message: Some("rename".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let (_, out, _) = run_log_cmd(&["--oneline", "--follow", "new.txt"], temp_path.path());
    // The follow filter is best-effort; assert the command succeeds and
    // includes the rename commit at minimum.
    assert!(
        out.contains("rename"),
        "--follow should include rename commit: {out}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_log_line_range_flag_accepted() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    test::ensure_file("a.txt", Some("line1\nline2\n"));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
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
        message: Some("add a".to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;

    let (status, out, err) = run_log_cmd(&["--oneline", "-L1,2:a.txt"], temp_path.path());
    assert!(status.success(), "-L flag should be accepted: {err}");
    // Line-range tracking is best-effort; just ensure the flag parses.
    assert!(
        out.contains("add a") || out.is_empty(),
        "-L should not produce unexpected output: {out}"
    );
}

#[test]
fn log_shortstat_shows_summary_line_without_per_file_bars() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Modify the tracked file and add a new one, then commit.
    std::fs::write(p.join("tracked.txt"), "a\nb\nc\n").unwrap();
    std::fs::write(p.join("new.txt"), "x\ny\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", "new.txt"], p),
        "add changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "changes", "--no-verify"], p),
        "commit changes",
    );

    let out = run_libra_command(&["log", "--shortstat", "-1"], p);
    assert_cli_success(&out, "log --shortstat -1");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();

    // The diffstat summary line is present...
    assert!(
        s.contains("files changed") || s.contains("file changed"),
        "shortstat summary line present: {s:?}"
    );
    assert!(s.contains("insertion"), "insertions reported: {s:?}");
    // ...but the per-file bar lines (` <path> | N +++`) are NOT.
    assert!(
        !s.contains(" | "),
        "shortstat must omit per-file bars: {s:?}"
    );
}

#[test]
fn log_format_is_alias_for_pretty() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `--format=<x>` renders identically to `--pretty=<x>`.
    let fmt = run_libra_command(&["log", "--format=%s", "-1"], p);
    assert_cli_success(&fmt, "log --format=%s");
    let pretty = run_libra_command(&["log", "--pretty=%s", "-1"], p);
    assert_cli_success(&pretty, "log --pretty=%s");
    assert_eq!(
        String::from_utf8_lossy(&fmt.stdout),
        String::from_utf8_lossy(&pretty.stdout),
        "--format must alias --pretty"
    );
    assert!(
        String::from_utf8_lossy(&fmt.stdout).contains("base"),
        "subject placeholder rendered: {}",
        String::from_utf8_lossy(&fmt.stdout)
    );

    // ADR-LG-05 item 2: `--oneline`, `--pretty`, and `--format` are
    // last-one-wins rather than mutually exclusive.
    let pretty_last = run_libra_command(&["log", "--format=%H", "--pretty=%s", "-1"], p);
    assert_cli_success(&pretty_last, "log --format then --pretty");
    assert_eq!(
        String::from_utf8_lossy(&pretty_last.stdout).trim(),
        "base",
        "--pretty after --format wins"
    );
    let format_last = run_libra_command(&["log", "--pretty=%s", "--format=%H", "-1"], p);
    assert_cli_success(&format_last, "log --pretty then --format");
    assert_eq!(
        String::from_utf8_lossy(&format_last.stdout).trim().len(),
        40,
        "--format after --pretty wins"
    );
}

#[test]
fn log_parents_and_children_annotate_commit_lines() {
    use std::fs;

    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head = |s: &str| {
        let out = run_libra_command(&["rev-parse", s], p);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let short = |full: &str| full.chars().take(7).collect::<String>();

    let c0 = head("HEAD");
    fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "c1",
    );
    let c1 = head("HEAD");
    fs::write(p.join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "c2",
    );
    let c2 = head("HEAD");

    // --parents: c1's line carries c0 (its parent); c2's carries c1.
    let parents = run_libra_command(&["log", "--oneline", "--parents"], p);
    assert_cli_success(&parents, "log --oneline --parents");
    let pj = String::from_utf8_lossy(&parents.stdout).into_owned();
    let c1_line = pj
        .lines()
        .find(|l| l.starts_with(&short(&c1)))
        .expect("c1 line");
    assert!(
        c1_line.contains(&short(&c0)),
        "c1 line must show parent c0: {c1_line:?}"
    );

    // --children: c0's line carries c1 (its child in range); c1's carries c2.
    let children = run_libra_command(&["log", "--oneline", "--children"], p);
    assert_cli_success(&children, "log --oneline --children");
    let cj = String::from_utf8_lossy(&children.stdout).into_owned();
    let c0_line = cj
        .lines()
        .find(|l| l.starts_with(&short(&c0)))
        .expect("c0 line");
    assert!(
        c0_line.contains(&short(&c1)),
        "c0 line must show child c1: {c0_line:?}"
    );
    let c1_cline = cj
        .lines()
        .find(|l| l.starts_with(&short(&c1)))
        .expect("c1 line");
    assert!(
        c1_cline.contains(&short(&c2)),
        "c1 line must show child c2: {c1_cline:?}"
    );

    // --parents and --children are mutually exclusive.
    let conflict = run_libra_command(&["log", "--parents", "--children"], p);
    assert!(
        !conflict.status.success(),
        "--parents conflicts with --children"
    );
}

#[test]
fn log_grep_ignore_case_and_invert_grep() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for msg in ["Fix alpha", "add beta", "FIX gamma"] {
        assert_cli_success(
            &run_libra_command(&["commit", "--allow-empty", "-m", msg, "--no-verify"], p),
            "commit",
        );
    }
    let subjects = |args: &[&str]| -> String {
        let out = run_libra_command(args, p);
        assert!(out.status.success(), "log ok: {args:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Case-sensitive --grep matches only "Fix alpha".
    let cs = subjects(&["log", "--oneline", "--grep", "Fix"]);
    assert!(cs.contains("Fix alpha"), "cs: {cs:?}");
    assert!(!cs.contains("FIX gamma"), "cs excludes other case: {cs:?}");
    assert!(!cs.contains("add beta"), "cs excludes non-match: {cs:?}");

    // -i makes it case-insensitive: both Fix/FIX match.
    let ci = subjects(&["log", "--oneline", "--grep", "Fix", "-i"]);
    assert!(
        ci.contains("Fix alpha") && ci.contains("FIX gamma"),
        "ci: {ci:?}"
    );
    assert!(
        !ci.contains("add beta"),
        "ci still excludes non-match: {ci:?}"
    );

    // --invert-grep keeps the non-matching commits (case-sensitive).
    let inv = subjects(&["log", "--oneline", "--grep", "Fix", "--invert-grep"]);
    assert!(
        inv.contains("add beta") && inv.contains("FIX gamma"),
        "inv: {inv:?}"
    );
    assert!(
        !inv.contains("Fix alpha"),
        "inv excludes the match: {inv:?}"
    );

    // -i + --invert-grep: exclude both Fix and FIX.
    let both = subjects(&["log", "--oneline", "--grep", "Fix", "-i", "--invert-grep"]);
    assert!(both.contains("add beta"), "both keeps non-match: {both:?}");
    assert!(
        !both.contains("Fix alpha") && !both.contains("FIX gamma"),
        "both excludes all case-folded matches: {both:?}"
    );
}

#[test]
fn test_log_author_date_order_lists_all_commits() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=3 {
        std::fs::write(p.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("f{i}.txt")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("c{i}"), "--no-verify"], p),
            "commit",
        );
    }

    // `--author-date-order` is accepted and lists every commit. For commits
    // whose author and committer dates match (the common case), the order is
    // the same as the default committer-date order.
    let ado = run_libra_command(&["log", "--author-date-order", "--oneline"], p);
    assert_cli_success(&ado, "log --author-date-order");
    let default = run_libra_command(&["log", "--oneline"], p);
    assert_cli_success(&default, "log --oneline");
    assert_eq!(
        ado.stdout, default.stdout,
        "author-date-order matches default when author == committer date"
    );
    assert!(
        String::from_utf8_lossy(&ado.stdout).contains("c3"),
        "lists the newest commit"
    );
}

#[test]
fn test_log_date_order_selects_default_and_conflicts() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=3 {
        std::fs::write(p.join(format!("g{i}.txt")), format!("{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &format!("g{i}.txt")], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("d{i}"), "--no-verify"], p),
            "commit",
        );
    }

    // `--date-order` selects Libra's default committer-date order (parity no-op).
    let date_order = run_libra_command(&["log", "--date-order", "--oneline"], p);
    assert_cli_success(&date_order, "log --date-order");
    let default = run_libra_command(&["log", "--oneline"], p);
    assert_cli_success(&default, "log --oneline");
    assert_eq!(
        date_order.stdout, default.stdout,
        "--date-order matches the default committer-date order"
    );

    // `--date-order` conflicts with `--author-date-order`.
    let conflict = run_libra_command(&["log", "--date-order", "--author-date-order"], p);
    assert!(
        !conflict.status.success(),
        "--date-order and --author-date-order conflict"
    );
}

#[test]
fn log_no_expand_tabs_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("t.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t.txt"], p), "stage t.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "msg\twith\ttab", "--no-verify"], p),
        "commit with tabs",
    );

    let plain = run_libra_command(&["log"], p);
    assert_cli_success(&plain, "log");
    // `--no-expand-tabs` is accepted and a no-op: Libra never expands tabs in
    // commit messages, so the output is identical.
    let out = run_libra_command(&["log", "--no-expand-tabs"], p);
    assert_cli_success(&out, "log --no-expand-tabs");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "log --no-expand-tabs matches plain log (no-op)"
    );
}

#[test]
fn log_no_notes_flag_hides_default_notes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // ADR-LG-03: built-in formats show notes by default, so `--no-notes` is no
    // longer a no-op — it suppresses the block that plain `log` now displays.
    assert!(
        run_libra_command(&["notes", "add", "-m", "a note", "HEAD"], p)
            .status
            .success()
    );

    let plain = run_libra_command(&["log"], p);
    assert_cli_success(&plain, "log");
    assert!(
        String::from_utf8_lossy(&plain.stdout).contains("Notes:"),
        "plain log shows the default note block"
    );
    assert!(
        String::from_utf8_lossy(&plain.stdout).contains("    a note"),
        "plain log shows the note body"
    );
    let out = run_libra_command(&["log", "--no-notes"], p);
    assert_cli_success(&out, "log --no-notes");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("Notes:"),
        "log --no-notes suppresses the note block"
    );
}

#[test]
fn log_no_mailmap_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let plain = run_libra_command(&["log"], p);
    assert_cli_success(&plain, "log");
    // `--no-mailmap` is accepted and a no-op: Libra's log never applies a
    // mailmap, so the output is unchanged.
    let out = run_libra_command(&["log", "--no-mailmap"], p);
    assert_cli_success(&out, "log --no-mailmap");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "log --no-mailmap matches plain log (no-op)"
    );
}

#[test]
fn log_no_show_signature_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let plain = run_libra_command(&["log"], p);
    assert_cli_success(&plain, "log");
    // `--no-show-signature` is accepted and a no-op: Libra's log never displays
    // commit signatures inline, so the output is unchanged.
    let out = run_libra_command(&["log", "--no-show-signature"], p);
    assert_cli_success(&out, "log --no-show-signature");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&plain.stdout),
        "log --no-show-signature matches plain log (no-op)"
    );
}

#[test]
fn test_log_pretty_named_presets() {
    use std::fs;

    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Add a commit with a subject and a body to exercise body display.
    fs::write(p.join("x.txt"), "x").expect("write x");
    assert_cli_success(&run_libra_command(&["add", "x.txt"], p), "add x");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "feat: the subject\n\nbody text here",
                "--no-verify",
            ],
            p,
        ),
        "commit with body",
    );

    let run = |preset: &str| -> String {
        let out = run_libra_command(&["log", &format!("--pretty={preset}"), "-1"], p);
        assert_cli_success(&out, preset);
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // short: commit + Author, NO Date / NO Commit, subject only (no body).
    let short = run("short");
    assert!(short.contains("commit "), "short header: {short}");
    assert!(short.contains("Author: "), "short Author: {short}");
    assert!(!short.contains("Date:"), "short has no Date: {short}");
    assert!(!short.contains("Commit:"), "short has no Commit: {short}");
    assert!(
        short.contains("    feat: the subject"),
        "short subject: {short}"
    );
    assert!(
        !short.contains("body text here"),
        "short omits the body: {short}"
    );

    // full: Author + Commit (no Date), subject + body.
    let full = run("full");
    assert!(full.contains("Author: "), "full Author: {full}");
    assert!(full.contains("Commit: "), "full Commit: {full}");
    assert!(!full.contains("Date:"), "full has no Date: {full}");
    assert!(
        full.contains("    body text here"),
        "full shows body: {full}"
    );

    // fuller: Author/AuthorDate/Commit/CommitDate (labels aligned), subject + body.
    let fuller = run("fuller");
    assert!(
        fuller.contains("Author:     "),
        "fuller Author pad: {fuller}"
    );
    assert!(
        fuller.contains("AuthorDate: "),
        "fuller AuthorDate: {fuller}"
    );
    assert!(
        fuller.contains("Commit:     "),
        "fuller Commit pad: {fuller}"
    );
    assert!(
        fuller.contains("CommitDate: "),
        "fuller CommitDate: {fuller}"
    );
    assert!(
        fuller.contains("    body text here"),
        "fuller body: {fuller}"
    );

    // reference: one-line `<hash> (<subject>, <date>)`, no header block.
    let reference = run("reference");
    assert!(
        reference.contains("(feat: the subject, "),
        "reference one-liner: {reference}"
    );
    assert!(
        !reference.contains("Author:"),
        "reference is compact: {reference}"
    );
    assert!(
        !reference.contains("commit "),
        "reference is compact: {reference}"
    );

    // raw: object headers (tree/author/committer) + indented message.
    let raw = run("raw");
    assert!(raw.contains("commit "), "raw header: {raw}");
    assert!(raw.contains("\ntree "), "raw tree line: {raw}");
    assert!(raw.contains("\nauthor "), "raw author line: {raw}");
    assert!(raw.contains("\ncommitter "), "raw committer line: {raw}");
    assert!(raw.contains("    feat: the subject"), "raw message: {raw}");

    // medium is Git's default format: commit + Author + Date + subject + body.
    let medium = run("medium");
    assert!(medium.contains("Author: "), "medium Author: {medium}");
    assert!(medium.contains("Date:   "), "medium Date line: {medium}");
    assert!(
        !medium.contains("Commit:"),
        "medium has no Commit line: {medium}"
    );
    assert!(
        medium.contains("    body text here"),
        "medium shows body: {medium}"
    );
}

/// Helper: stage a file and commit it, returning the new HEAD commit hash.
async fn commit_file(path: &str, content: &str, message: &str) -> String {
    test::ensure_file(path, Some(content));
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![path.into()],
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
        message: Some(message.to_string()),
        no_verify: true,
        ..Default::default()
    })
    .await;
    Head::current_commit().await.unwrap().to_string()
}

/// `log` accepts a positional revision range (`A..B`, `A...B`), a positional
/// single revision, `^EXCLUDE` plus an include, and a range followed by a
/// pathspec — matching Git's `log [<revision>...] [<path>...]` (previously these
/// only worked via the `--range` flag).
#[tokio::test]
#[serial(cwd)]
async fn test_log_positional_revision_range() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let base = commit_file("a.txt", "a\n", "base").await;
    let _mid = commit_file("a.txt", "a\nb\n", "mid").await;
    let _tip = commit_file("c.txt", "c\n", "tip").await;
    let p = temp_path.path();

    // Positional `A..HEAD` range: includes mid+tip, excludes base.
    let (st, out, err) = run_log_cmd(&["--oneline", &format!("{base}..HEAD")], p);
    assert!(st.success(), "positional range should succeed: {err}");
    assert!(
        out.contains("tip") && out.contains("mid"),
        "range includes tip+mid: {out}"
    );
    assert!(!out.contains("base"), "range excludes base: {out}");

    // Positional single revision: history from `base` back (just base here).
    let (st, out, _) = run_log_cmd(&["--oneline", &base], p);
    assert!(st.success(), "positional single rev should succeed");
    assert!(out.contains("base"), "single rev shows base: {out}");
    assert!(
        !out.contains("tip"),
        "single rev excludes later commits: {out}"
    );

    // Positional symmetric range `A...HEAD`.
    let (st, out, _) = run_log_cmd(&["--oneline", &format!("{base}...HEAD")], p);
    assert!(
        st.success() && out.contains("tip"),
        "symmetric range includes tip: {out}"
    );

    // `^EXCLUDE INCLUDE` positional form.
    let (st, out, _) = run_log_cmd(&["--oneline", &format!("^{base}"), "HEAD"], p);
    assert!(st.success(), "^exclude + include should succeed");
    assert!(
        out.contains("tip") && !out.contains("base"),
        "^base HEAD excludes base: {out}"
    );

    // Range followed by a pathspec: only commits touching a.txt in the range.
    let (st, out, _) = run_log_cmd(&["--oneline", &format!("{base}..HEAD"), "a.txt"], p);
    assert!(st.success(), "range + pathspec should succeed");
    assert!(out.contains("mid"), "a.txt changed in mid: {out}");
    assert!(!out.contains("tip"), "tip did not touch a.txt: {out}");
}

/// A bare positional argument that is BOTH a valid revision and an existing path
/// is rejected as ambiguous (matching Git's refusal to guess); `--range`
/// disambiguates.
#[tokio::test]
#[serial(cwd)]
async fn test_log_positional_ambiguous_rev_and_path_errors() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    commit_file("a.txt", "a\n", "base").await;
    // A worktree file literally named "HEAD": both a revision and a path.
    test::ensure_file("HEAD", Some("not a ref\n"));

    let p = temp_path.path();
    let (st, _out, err) = run_log_cmd(&["HEAD"], p);
    assert!(!st.success(), "ambiguous name should be rejected");
    assert!(
        err.contains("ambiguous") && err.contains("--range"),
        "error should flag ambiguity and suggest --range: {err}"
    );

    // `--range HEAD` disambiguates to the revision and succeeds.
    let (st, _out, err) = run_log_cmd(&["--oneline", "--range", "HEAD"], p);
    assert!(
        st.success(),
        "--range HEAD should resolve the revision: {err}"
    );
}

/// Positional `A...B` is a true symmetric difference and `A..B` / `^A` exclude
/// the full ancestor closure of the excluded side, verified on a DIVERGENT
/// history (a regression guard for both the symmetric-range and exclusion fixes).
#[test]
#[serial(cwd, env, hash_kind)]
fn test_log_positional_symmetric_and_exclusion_divergent() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let p = repo.path();
    let run = |args: &[&str]| run_libra_command(args, p);
    run(&["config", "set", "user.name", "t"]);
    run(&["config", "set", "user.email", "t@t"]);

    std::fs::write(p.join("f.txt"), "base\n").unwrap();
    run(&["add", "f.txt"]);
    run(&["commit", "-m", "base", "--no-verify"]);
    run(&["branch", "side"]);
    std::fs::write(p.join("f.txt"), "main1\n").unwrap();
    run(&["add", "f.txt"]);
    run(&["commit", "-m", "mainA", "--no-verify"]);
    run(&["switch", "side"]);
    std::fs::write(p.join("g.txt"), "side1\n").unwrap();
    run(&["add", "g.txt"]);
    run(&["commit", "-m", "sideA", "--no-verify"]);
    run(&["switch", "main"]);

    // A...B symmetric difference: both unique tips, never the shared base.
    let out =
        String::from_utf8_lossy(&run(&["log", "main...side", "--pretty=%s"]).stdout).to_string();
    assert!(
        out.contains("mainA") && out.contains("sideA"),
        "symmetric includes both: {out}"
    );
    assert!(
        !out.contains("base"),
        "symmetric excludes shared base: {out}"
    );

    // A..B excludes everything reachable from A (including the shared base).
    let out =
        String::from_utf8_lossy(&run(&["log", "main..side", "--pretty=%s"]).stdout).to_string();
    assert!(out.contains("sideA"), "main..side includes sideA: {out}");
    assert!(
        !out.contains("mainA") && !out.contains("base"),
        "main..side excludes mainA+base: {out}"
    );

    // ^A B positional form behaves like A..B.
    let out =
        String::from_utf8_lossy(&run(&["log", "^main", "side", "--pretty=%s"]).stdout).to_string();
    assert!(
        out.contains("sideA") && !out.contains("base"),
        "^main side excludes base: {out}"
    );
}

/// A pathspec that merely contains `..` (a parent-directory path) is NOT
/// misclassified as a revision range — it falls back to a pathspec filter.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_log_positional_parent_dir_path_not_misclassified() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let p = repo.path();
    let run = |args: &[&str]| run_libra_command(args, p);
    run(&["config", "set", "user.name", "t"]);
    run(&["config", "set", "user.email", "t@t"]);
    std::fs::write(p.join("f.txt"), "1\n").unwrap();
    run(&["add", "f.txt"]);
    run(&["commit", "-m", "c1", "--no-verify"]);

    // Run from a subdirectory with `../f.txt` as the pathspec: it contains `..`
    // but is a path, not a range, so it must succeed and filter by that file.
    let sub = p.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let out = run_libra_command(&["log", "../f.txt", "--pretty=%s"], &sub);
    assert!(
        out.status.success(),
        "../f.txt pathspec should not error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("c1"),
        "should list commits touching f.txt: {stdout}"
    );

    // A range-syntax token that is NEITHER a valid revision NOR an existing path
    // is a typoed revision and must error (not silently filter by a missing path).
    let out = run_libra_command(&["log", "definitely-not-a-ref..HEAD", "--pretty=%s"], p);
    assert!(!out.status.success(), "typoed revision range should error");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown revision or path"),
        "typo error should mention unknown revision or path: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// `log --trailer` / `--only-trailers` (Libra extensions, lore.md §1.9).
// ---------------------------------------------------------------------------

/// Three commits: one with a Reviewed-by trailer (via commit --trailer), one
/// with -s + --trailer combined (regression: must form ONE trailer block), one
/// with no trailers.
fn trailer_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit_with = |file: &str, args: &[&str]| {
        std::fs::write(p.join(file), file).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        let mut argv = vec!["commit", "--no-verify"];
        argv.extend_from_slice(args);
        assert_cli_success(&run_libra_command(&argv, p), "commit");
    };
    commit_with(
        "a.txt",
        &[
            "-m",
            "add a",
            "--trailer",
            "Reviewed-by: Alice <alice@example.com>",
        ],
    );
    commit_with(
        "b.txt",
        &["-m", "add b", "-s", "--trailer", "Change-Id: I12345"],
    );
    commit_with("c.txt", &["-m", "add c"]);
    repo
}

#[test]
#[serial(cwd, env, hash_kind)]
fn test_log_trailer_filter_and_json() {
    let repo = trailer_repo();
    let p = repo.path();
    // Key filter: only the Reviewed-by commit.
    let out = run_libra_command(&["log", "--trailer", "reviewed-by", "--no-pager"], p);
    assert_cli_success(&out, "trailer key filter");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("add a") && !text.contains("add b") && !text.contains("add c"));
    // Key=value exact filter.
    let out = run_libra_command(&["log", "--trailer", "Change-Id=I12345", "--no-pager"], p);
    assert!(String::from_utf8_lossy(&out.stdout).contains("add b"));
    let out = run_libra_command(&["log", "--trailer", "Change-Id=WRONG", "--no-pager"], p);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("add b"));
    // -s + --trailer roundtrip: BOTH trailers live in one block, so filtering
    // by the custom key finds the commit even though -s appended afterward.
    let out = run_libra_command(&["log", "--trailer", "signed-off-by", "--no-pager"], p);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("add b"),
        "-s + --trailer form one Git-parseable block"
    );
    // JSON: additive trailers field, empty for trailer-less commits.
    let out = run_libra_command(&["--json", "log"], p);
    assert_cli_success(&out, "json log");
    let json = parse_json_stdout(&out);
    let commits = json["data"]["commits"].as_array().expect("commits");
    let by_subject = |subj: &str| {
        commits
            .iter()
            .find(|c| c["subject"].as_str() == Some(subj))
            .unwrap_or_else(|| panic!("missing {subj}"))
    };
    let a = by_subject("add a");
    assert_eq!(a["trailers"][0]["key"].as_str(), Some("Reviewed-by"));
    assert_eq!(
        a["trailers"][0]["value"].as_str(),
        Some("Alice <alice@example.com>")
    );
    let b = by_subject("add b");
    let keys: Vec<&str> = b["trailers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["key"].as_str())
        .collect();
    assert!(
        keys.contains(&"Change-Id") && keys.contains(&"Signed-off-by"),
        "one block carries both: {keys:?}"
    );
    let c = by_subject("add c");
    assert!(
        c["trailers"].as_array().is_some_and(|a| a.is_empty()),
        "trailer-less commit has an empty array"
    );
    // Filtered JSON agrees with the human path.
    let out = run_libra_command(&["--json", "log", "--trailer", "reviewed-by"], p);
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["commits"].as_array().unwrap().len(), 1);
}

#[test]
#[serial(cwd, env, hash_kind)]
fn test_log_only_trailers_display_and_errors() {
    let repo = trailer_repo();
    let p = repo.path();
    let out = run_libra_command(&["log", "--only-trailers", "--no-pager"], p);
    assert_cli_success(&out, "--only-trailers");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Reviewed-by: Alice <alice@example.com>"),
        "trailer lines shown: {text}"
    );
    assert!(
        !text.contains("add a\n") || !text.contains("    add a"),
        "message bodies replaced by trailer blocks"
    );
    // Key-filtered display via --trailer.
    let out = run_libra_command(
        &[
            "log",
            "--only-trailers",
            "--trailer",
            "change-id",
            "--no-pager",
        ],
        p,
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Change-Id: I12345"));
    assert!(
        !text.contains("Signed-off-by"),
        "display filtered to the selected key: {text}"
    );
    // clap exclusions + empty key usage error.
    let out = run_libra_command(&["log", "--only-trailers", "--oneline"], p);
    assert_eq!(out.status.code(), Some(129), "conflicts with --oneline");
    let out = run_libra_command(&["log", "--trailer", "=x", "--no-pager"], p);
    assert_eq!(out.status.code(), Some(129), "empty key is a usage error");
}

#[test]
fn test_log_literal_pathspecs_global() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "x.txt"], p), "add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "x", "--no-verify"], p),
        "commit x",
    );
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", literal_name], p),
        "add star",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "star", "--no-verify"], p),
        "commit star",
    );
    let out = run_libra_command(
        &[
            "--literal-pathspecs",
            "log",
            "--oneline",
            "--",
            literal_name,
        ],
        p,
    );
    assert_cli_success(&out, "log literal");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("star"), "{text}");
    assert_eq!(
        text.lines().filter(|line| !line.is_empty()).count(),
        1,
        "only the {literal_name} commit: {text}"
    );
}

/// FIX-AD-01: `log -- <pathspec>` matches through the shared pathspec engine
/// (wildcards and `:(literal)`), like Git. `--literal-pathspecs` still turns
/// them literal (see the test above).
#[test]
fn test_log_pathspec_globs_match_via_shared_engine() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "x.txt"], p), "add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "x-commit", "--no-verify"], p),
        "commit x",
    );
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", literal_name], p),
        "add star",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "star-commit", "--no-verify"], p),
        "commit star",
    );

    // `*.txt` matches both the literal glob name and `x.txt` (Git glob parity).
    let glob = run_libra_command(&["log", "--oneline", "--", "*.txt"], p);
    assert_cli_success(&glob, "glob pathspec");
    let text = String::from_utf8_lossy(&glob.stdout);
    assert!(
        text.contains("x-commit") && text.contains("star-commit"),
        "{text}"
    );

    // A narrower wildcard matches only the one commit.
    let narrow = run_libra_command(&["log", "--oneline", "--", "x*"], p);
    assert_cli_success(&narrow, "narrow wildcard");
    let text = String::from_utf8_lossy(&narrow.stdout);
    assert!(text.contains("x-commit"), "{text}");
    assert!(!text.contains("star-commit"), "{text}");

    // `:(literal)` disables the wildcard and matches the literal name.
    let literal = run_libra_command(
        &[
            "log",
            "--oneline",
            "--",
            &format!(":(literal){literal_name}"),
        ],
        p,
    );
    assert_cli_success(&literal, "literal magic");
    let text = String::from_utf8_lossy(&literal.stdout);
    assert!(text.contains("star-commit"), "{text}");
    assert!(!text.contains("x-commit"), "{text}");

    // `--stat` must render the engine-expanded paths too, not the raw prefix
    // (FIX-AD-01 review P1-1).
    let stat = run_libra_command(&["log", "--oneline", "--stat", "--", "*.txt"], p);
    assert_cli_success(&stat, "log --stat glob");
    let text = String::from_utf8_lossy(&stat.stdout);
    assert!(text.contains("x.txt"), "the glob reaches --stat: {text}");
    assert!(text.contains(literal_name), "{text}");
}

#[test]
fn log_grep_signed_commit_uses_message_only() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let tree_output = run_libra_command(&["rev-parse", "HEAD^{tree}"], p);
    assert_cli_success(&tree_output, "resolve fixture tree");
    let tree = String::from_utf8(tree_output.stdout)
        .unwrap()
        .trim()
        .to_string();
    let branch_output = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert_cli_success(&branch_output, "resolve fixture branch");
    let branch = String::from_utf8(branch_output.stdout)
        .unwrap()
        .trim()
        .to_string();

    for (header, kind) in [
        ("gpgsig", "PGP"),
        ("gpgsig", "SSH"),
        ("gpgsig-sha256", "PGP"),
        ("gpgsig-sha256", "SSH"),
        ("", "unsigned"),
    ] {
        // An opaque signature fixture is sufficient: this gate checks message
        // selection, not cryptographic verification. The search token occurs
        // only in the signature header, never in the actual subject/body.
        let signature_header = if header.is_empty() {
            String::new()
        } else {
            format!(
                "{header} -----BEGIN {kind} SIGNATURE-----\n FiX OnlySignatureToken\n -----END {kind} SIGNATURE-----\n"
            )
        };
        // The first blank line ends the object headers; the next newline and
        // spaces belong to the user's message and must remain searchable.
        let raw = format!(
            "tree {tree}\nauthor fixture <fixture@example.invalid> 1700000000 +0000\ncommitter fixture <fixture@example.invalid> 1700000000 +0000\n{signature_header}\n\n  add beta\n\nBody Needle\n\nTicket: 42\n"
        );
        let object = run_libra_command_with_stdin(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            p,
            &raw,
        );
        assert_cli_success(&object, "store signature-header fixture commit");
        let oid = String::from_utf8(object.stdout).unwrap().trim().to_string();
        assert_eq!(oid.len(), 40);
        assert_cli_success(
            &run_libra_command(&["update-ref", &branch, &oid], p),
            "point fixture branch at signed-body commit",
        );

        for mode in ["human", "json", "machine"] {
            for (pattern, ignore_case, invert, expected) in [
                ("OnlySignatureToken", false, false, 0),
                ("Fix", true, false, 0),
                ("Fix", true, true, 1),
                ("Body Needle", false, false, 1),
                ("body needle", true, false, 1),
                ("Body Needle", false, true, 0),
                ("\n  add beta", false, false, 1),
            ] {
                let mut args = match mode {
                    "human" => vec!["log", "--oneline"],
                    "json" => vec!["--json", "log"],
                    "machine" => vec!["--machine", "log"],
                    _ => unreachable!(),
                };
                args.extend(["--grep", pattern]);
                if ignore_case {
                    args.push("-i");
                }
                if invert {
                    args.push("--invert-grep");
                }
                let output = run_libra_command(&args, p);
                assert_cli_success(&output, "log signed fixture selection");
                let text = String::from_utf8_lossy(&output.stdout);
                assert!(
                    !text.contains("OnlySignatureToken"),
                    "signature must not be presented as message text"
                );
                if mode == "human" {
                    assert_eq!(
                        text.lines().count(),
                        expected,
                        "{header}/{kind} {args:?}: {text}"
                    );
                    assert_eq!(text.contains("add beta"), expected == 1);
                } else {
                    let output = parse_json_stdout(&output);
                    let commits = output["data"]["commits"].as_array().unwrap();
                    assert_eq!(commits.len(), expected, "{header}/{kind} {args:?}");
                    assert_eq!(output["data"]["total"], expected);
                    if expected == 1 {
                        assert_eq!(commits[0]["hash"], oid);
                        assert_eq!(commits[0]["subject"], "add beta");
                    }
                }
            }
        }
    }
}

fn two_commit_shallow_repo(delete_parent: bool) -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("second.txt"), "second\n").expect("write second");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    let log = run_libra_command(&["log", "--pretty=%H"], repo.path());
    assert_cli_success(&log, "log hashes");
    let hashes: Vec<String> = String::from_utf8_lossy(&log.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert!(hashes.len() >= 2, "expected two commits: {hashes:?}");
    let child = hashes[0].clone();
    let parent = hashes[1].clone();
    if delete_parent {
        fs::remove_file(loose_object_path(repo.path(), &parent)).expect("delete parent");
    }
    fs::write(
        repo.path().join(".libra").join("shallow"),
        format!("{child}\n"),
    )
    .expect("write shallow");
    (repo, child, parent)
}

/// M-WALK W1/W3: log stops at the shallow boundary and does not error.
#[test]
fn test_log_stops_at_shallow_boundary_matrix() {
    let (repo, child, parent) = two_commit_shallow_repo(true);
    let oneline = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&oneline, "log --oneline on shallow");
    let text = String::from_utf8_lossy(&oneline.stdout);
    assert!(
        text.contains(&child[..7]),
        "oneline must show the boundary commit: {text}"
    );
    assert!(
        !text.contains(&parent[..7]),
        "oneline must not walk past shallow: {text}"
    );

    let one = run_libra_command(&["log", "--format=%s", "-1", "HEAD"], repo.path());
    assert_cli_success(&one, "log -1 HEAD");
    assert_eq!(
        String::from_utf8_lossy(&one.stdout).trim(),
        "second",
        "W1 subject"
    );

    let graph = run_libra_command(&["log", "--graph", "--oneline"], repo.path());
    assert_cli_success(&graph, "log --graph on shallow");

    let path = run_libra_command(&["log", "--oneline", "--", "second.txt"], repo.path());
    assert_cli_success(&path, "log -- path on shallow");

    let (range_repo, range_child, range_parent) = two_commit_shallow_repo(false);
    let range = run_libra_command(
        &[
            "log",
            "--oneline",
            &format!("{range_parent}..{range_child}"),
        ],
        range_repo.path(),
    );
    assert_cli_success(&range, "log A..B crossing shallow");
    let range_text = String::from_utf8_lossy(&range.stdout);
    assert!(
        range_text.contains(&range_child[..7]),
        "range must include the boundary: {range_text}"
    );
    assert!(
        !range_text.contains(&range_parent[..7]),
        "range must stop at the boundary: {range_text}"
    );
}

/// M-WALK W4: deleting `.libra/shallow` exposes the missing parent.
#[test]
fn test_log_missing_parent_without_shallow_fails() {
    let (repo, _child, _parent) = two_commit_shallow_repo(true);
    fs::remove_file(repo.path().join(".libra").join("shallow")).expect("remove shallow");
    let output = run_libra_command(&["log", "--oneline"], repo.path());
    assert!(
        !output.status.success(),
        "log must fail when the parent is missing and shallow is gone"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("LBR-REPO-002") || combined.contains("storage broken"),
        "must report missing history: {combined}"
    );
    assert!(
        combined.contains("fsck"),
        "must hint to run fsck: {combined}"
    );
}

/// M-WALK W5: a complete repository is unchanged.
#[test]
fn test_log_complete_repo_still_walks_parents() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("second.txt"), "second\n").expect("write second");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    let output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    assert_cli_success(&output, "log on complete repo");
    let count = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    assert_eq!(count, 2, "complete history must still list both commits");
}

fn fresh_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    repo
}

fn commit_at(
    repo: &std::path::Path,
    path: &str,
    body: &str,
    message: &str,
    committer: u64,
    author: u64,
) {
    fs::write(repo.join(path), body).expect("write file");
    assert_cli_success(&run_libra_command(&["add", path], repo), "add");
    let committer_date = format!("{committer} +0000");
    let author_date = format!("{author} +0000");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", message, "--no-verify"],
            repo,
            &[
                ("GIT_COMMITTER_DATE", committer_date.as_str()),
                ("GIT_AUTHOR_DATE", author_date.as_str()),
            ],
        ),
        "commit",
    );
}

fn rev_list_count(repo: &std::path::Path, specs: &[&str]) -> u64 {
    let mut args = vec!["rev-list", "--count"];
    args.extend_from_slice(specs);
    let output = run_libra_command(&args, repo);
    assert_cli_success(&output, "rev-list --count");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("rev-list count")
}

fn log_with_counts(repo: &std::path::Path, args: &[&str]) -> (std::process::Output, u64, u64) {
    let loaded_path = repo.join(".commits-loaded");
    let basis_path = repo.join(".abbrev-basis");
    let _ = fs::remove_file(&loaded_path);
    let _ = fs::remove_file(&basis_path);
    let output = run_libra_command_with_env(
        args,
        repo,
        &[
            (
                "LIBRA_TEST_LOG_COMMITS_LOADED_PATH",
                loaded_path.to_str().expect("loaded path"),
            ),
            (
                "LIBRA_TEST_LOG_ABBREV_BASIS_COUNT_PATH",
                basis_path.to_str().expect("basis path"),
            ),
        ],
    );
    assert_cli_success(&output, &args.join(" "));
    let loaded = fs::read_to_string(&loaded_path)
        .expect("load counter")
        .trim()
        .parse()
        .expect("load counter integer");
    let basis = fs::read_to_string(&basis_path)
        .expect("abbrev basis counter")
        .trim()
        .parse()
        .expect("abbrev basis integer");
    (output, loaded, basis)
}

fn assert_loads(repo: &std::path::Path, args: &[&str], expected: u64) {
    let (_output, loaded, _basis) = log_with_counts(repo, args);
    assert_eq!(loaded, expected, "{args:?}");
}

fn log_subjects(repo: &std::path::Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["log", "--format=%s"];
    args.extend_from_slice(extra);
    let output = run_libra_command(&args, repo);
    assert_cli_success(&output, "log subjects");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn linear_history(n: usize) -> tempfile::TempDir {
    let repo = fresh_repo();
    for i in 1..=n {
        commit_at(
            repo.path(),
            "f.txt",
            &format!("v{i}\nFINDME {i}\n"),
            &format!("m{i}"),
            1_900_000_000 + i as u64,
            1_900_000_000 + i as u64,
        );
    }
    assert_eq!(rev_list_count(repo.path(), &["HEAD"]), n as u64);
    repo
}

/// Merge with strictly increasing committer times, so the date-priority walk
/// matches a global newest-first sort. Subjects newest-first: G, M2, S, R.
fn monotonic_merge_repo() -> tempfile::TempDir {
    let repo = fresh_repo();
    commit_at(
        repo.path(),
        "r.txt",
        "r\n",
        "R",
        1_910_000_001,
        1_910_000_001,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], repo.path()),
        "switch side",
    );
    commit_at(
        repo.path(),
        "s.txt",
        "s\n",
        "S",
        1_910_000_002,
        1_910_000_002,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    commit_at(
        repo.path(),
        "m.txt",
        "m\n",
        "M2",
        1_910_000_003,
        1_910_000_003,
    );
    let stamp = "1910000004 +0000";
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "side", "-m", "G", "--no-edit", "--no-verify"],
            repo.path(),
            &[("GIT_COMMITTER_DATE", stamp), ("GIT_AUTHOR_DATE", stamp)],
        ),
        "merge side",
    );
    repo
}

/// Clock-skewed history from ADR-BRL-02: M(10), P2(9), P1(5), B(5), A(5).
/// Same-second commits are ordered by discovery ordinal.
fn skew_repo() -> tempfile::TempDir {
    let repo = fresh_repo();
    commit_at(
        repo.path(),
        "a.txt",
        "a\n",
        "A",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "side"], repo.path()),
        "orphan side",
    );
    commit_at(
        repo.path(),
        "b.txt",
        "b\n",
        "B",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    commit_at(
        repo.path(),
        "p1.txt",
        "p1\n",
        "P1",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "side"], repo.path()),
        "switch side",
    );
    commit_at(
        repo.path(),
        "p2.txt",
        "p2\n",
        "P2",
        1_920_000_009,
        1_920_000_009,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main for merge",
    );
    let stamp = "1920000010 +0000";
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "merge",
                "side",
                "-m",
                "M",
                "--no-edit",
                "--no-verify",
                "--allow-unrelated-histories",
            ],
            repo.path(),
            &[("GIT_COMMITTER_DATE", stamp), ("GIT_AUTHOR_DATE", stamp)],
        ),
        "merge unrelated side",
    );
    repo
}

fn oneline_lines(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

fn prefix_bytes(text: &str, n: usize) -> String {
    let mut out = String::new();
    for line in text.lines().take(n) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[test]
fn log_limit_loads_bounded_commits() {
    let repo = linear_history(8);
    let (_output, loaded, _basis) = log_with_counts(repo.path(), &["log", "--oneline", "-1"]);
    assert_eq!(loaded, 2, "tip plus the parent enqueued on the frontier");
    assert!(loaded < rev_list_count(repo.path(), &["HEAD"]));
}

#[test]
fn log_limit_with_skip_loads_bounded_commits() {
    let repo = linear_history(8);
    let (_output, loaded, _basis) = log_with_counts(
        repo.path(),
        &["log", "-n", "3", "--skip", "2", "--format=%s"],
    );
    assert_eq!(loaded, 6, "skip 2 + 3 yields, plus the next parent");
    assert_eq!(rev_list_count(repo.path(), &["HEAD"]), 8);
}

#[test]
fn log_config_follow_without_pathspec_stays_eligible() {
    let repo = linear_history(8);
    assert_cli_success(
        &run_libra_command(&["config", "log.follow", "true"], repo.path()),
        "config log.follow",
    );
    let (_output, loaded, _basis) = log_with_counts(repo.path(), &["log", "--oneline", "-1"]);
    assert_eq!(loaded, 2, "log.follow without a pathspec stays eligible");
}

#[test]
fn log_prefix_human_is_unlimited_prefix() {
    let repo = monotonic_merge_repo();
    let full = run_libra_command(&["log", "--oneline"], repo.path());
    assert_cli_success(&full, "log --oneline");
    let full_text = String::from_utf8_lossy(&full.stdout);
    let lines: Vec<&str> = full_text.lines().collect();
    assert!(lines.len() >= 3, "merge history: {full_text}");
    for line in &lines {
        let hash = line.split_whitespace().next().expect("hash");
        assert_eq!(hash.len(), 7, "7-character abbreviation: {line}");
        assert!(hash.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
    for n in [1usize, 3, lines.len()] {
        let limited = run_libra_command(&["log", "--oneline", "-n", &n.to_string()], repo.path());
        assert_cli_success(&limited, "limited oneline");
        let limited_text = String::from_utf8_lossy(&limited.stdout);
        assert_eq!(limited_text.as_ref(), prefix_bytes(&full_text, n));
    }
}

#[test]
fn log_prefix_abbrev_from_output_set_min_7() {
    let repo = linear_history(8);
    let (limited, loaded, basis) = log_with_counts(repo.path(), &["log", "--oneline", "-1"]);
    assert_eq!(loaded, 2);
    assert_eq!(
        basis, 1,
        "abbreviation uses the printed commit, not the frontier"
    );
    let hash = oneline_lines(&limited.stdout)
        .first()
        .expect("line")
        .split_whitespace()
        .next()
        .expect("hash")
        .to_string();
    assert_eq!(hash.len(), 7);

    let (unlimited, _loaded, full_basis) = log_with_counts(repo.path(), &["log", "--oneline"]);
    assert_eq!(
        full_basis, 8,
        "unlimited log abbreviates from every reachable commit"
    );
    let full_hash = oneline_lines(&unlimited.stdout)
        .first()
        .expect("line")
        .split_whitespace()
        .next()
        .expect("hash")
        .to_string();
    assert_eq!(full_hash.len(), 7);
    assert_eq!(hash, full_hash);
}

#[test]
fn log_skew_uses_date_priority_order() {
    let repo = skew_repo();
    assert_eq!(
        log_subjects(repo.path(), &[]),
        vec!["M", "P2", "P1", "B", "A"]
    );
}

#[test]
fn log_skew_limited_is_prefix() {
    let repo = skew_repo();
    let full = log_subjects(repo.path(), &[]);
    for n in [1usize, 3] {
        let limited = log_subjects(repo.path(), &["-n", &n.to_string()]);
        assert_eq!(limited, full[..n]);
    }
}

#[test]
fn log_skew_same_second_tie_deterministic() {
    let repo = skew_repo();
    let first = log_subjects(repo.path(), &[]);
    let second = log_subjects(repo.path(), &[]);
    assert_eq!(first, second);
    assert_eq!(first, vec!["M", "P2", "P1", "B", "A"]);
}

#[test]
fn log_prefix_json_is_unlimited_prefix() {
    let repo = monotonic_merge_repo();
    let unlimited = run_libra_command(&["--json", "log"], repo.path());
    assert_cli_success(&unlimited, "json log");
    let unlimited_json = parse_json_stdout(&unlimited);
    let all = unlimited_json["data"]["commits"]
        .as_array()
        .expect("commits");
    let n = 2;
    let limited = run_libra_command(&["--json", "log", "-n", &n.to_string()], repo.path());
    assert_cli_success(&limited, "json log -n");
    let limited_json = parse_json_stdout(&limited);
    let head = limited_json["data"]["commits"]
        .as_array()
        .expect("limited commits");
    assert_eq!(head.len(), n);
    assert_eq!(head.as_slice(), &all[..n]);
}

#[test]
fn log_prefix_machine_is_unlimited_prefix() {
    let repo = monotonic_merge_repo();
    let unlimited = run_libra_command(&["--machine", "log"], repo.path());
    assert_cli_success(&unlimited, "machine log");
    let unlimited_json = parse_json_stdout(&unlimited);
    let all = unlimited_json["data"]["commits"]
        .as_array()
        .expect("commits");
    let n = 2;
    let limited = run_libra_command(&["--machine", "log", "-n", &n.to_string()], repo.path());
    assert_cli_success(&limited, "machine log -n");
    let limited_json = parse_json_stdout(&limited);
    let head = limited_json["data"]["commits"]
        .as_array()
        .expect("limited commits");
    assert_eq!(head.len(), n);
    assert_eq!(head.as_slice(), &all[..n]);
}

#[test]
fn log_boundary_first_parent_shallow_unchanged() {
    let repo = monotonic_merge_repo();
    assert_eq!(
        log_subjects(repo.path(), &["--first-parent"]),
        vec!["G", "M2", "R"]
    );

    let (shallow_repo, child, parent) = two_commit_shallow_repo(true);
    let output = run_libra_command(&["log", "--format=%s"], shallow_repo.path());
    assert_cli_success(&output, "shallow log");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("second"), "{text}");
    assert!(
        !text.contains(&parent),
        "must not print the hidden parent id"
    );
    assert!(text.lines().filter(|line| !line.trim().is_empty()).count() == 1);
    let _ = (child, parent);
}

#[test]
fn log_edge_skip_beyond_history() {
    let repo = linear_history(3);
    let output = run_libra_command(&["log", "--skip", "10", "--format=%s"], repo.path());
    assert_cli_success(&output, "skip beyond history");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
}

#[test]
fn log_edge_empty_history() {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    let output = run_libra_command(&["log"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(report.message.contains("does not have any commits yet"));
}

#[test]
fn log_edge_multi_root() {
    let repo = fresh_repo();
    commit_at(
        repo.path(),
        "a.txt",
        "a\n",
        "A",
        1_930_000_001,
        1_930_000_001,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "other"], repo.path()),
        "orphan",
    );
    commit_at(
        repo.path(),
        "b.txt",
        "b\n",
        "B",
        1_930_000_003,
        1_930_000_003,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    let stamp = "1930000004 +0000";
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "merge",
                "other",
                "-m",
                "M",
                "--no-edit",
                "--no-verify",
                "--allow-unrelated-histories",
            ],
            repo.path(),
            &[("GIT_COMMITTER_DATE", stamp), ("GIT_AUTHOR_DATE", stamp)],
        ),
        "merge roots",
    );
    assert_eq!(log_subjects(repo.path(), &[]), vec!["M", "B", "A"]);
}

#[test]
fn log_edge_shallow_merge() {
    let repo = monotonic_merge_repo();
    let hashes = run_libra_command(&["log", "--format=%H"], repo.path());
    assert_cli_success(&hashes, "hashes");
    let ids: Vec<String> = String::from_utf8_lossy(&hashes.stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    assert!(ids.len() >= 2, "{ids:?}");
    let merge = &ids[0];
    let parent = &ids[1];
    fs::remove_file(loose_object_path(repo.path(), parent)).expect("delete parent");
    fs::write(
        repo.path().join(".libra").join("shallow"),
        format!("{merge}\n"),
    )
    .expect("shallow");
    let output = run_libra_command(&["log", "--format=%s"], repo.path());
    assert_cli_success(&output, "shallow merge");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "G");
}

#[test]
fn log_ineligible_graph_children_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    assert_loads(repo.path(), &["log", "--graph", "-n", "1"], total);
    assert_loads(repo.path(), &["log", "--children", "-n", "1"], total);
}

#[test]
fn log_ineligible_reverse_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    assert_loads(
        repo.path(),
        &["log", "--reverse", "-n", "1", "--format=%s"],
        total,
    );
}

#[test]
fn log_ineligible_filters_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    for args in [
        vec!["log", "--author", "Test", "-n", "1"],
        vec!["log", "--committer", "Test", "-n", "1"],
        vec!["log", "--grep", "m1", "-n", "1"],
        vec!["log", "--since", "2000-01-01", "-n", "1"],
        vec!["log", "--until", "2099-01-01", "-n", "1"],
    ] {
        let refs: Vec<&str> = args.to_vec();
        assert_loads(repo.path(), &refs, total);
    }
}

#[test]
fn log_ineligible_pickaxe_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    assert_loads(repo.path(), &["log", "-S", "FINDME", "-n", "1"], total);
    assert_loads(repo.path(), &["log", "-G", "FINDME", "-n", "1"], total);
}

#[test]
fn log_ineligible_merge_parent_filters_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    for args in [
        &["log", "--merges", "-n", "1"][..],
        &["log", "--no-merges", "-n", "1"][..],
        &["log", "--min-parents", "1", "-n", "1"][..],
        &["log", "--max-parents", "2", "-n", "1"][..],
        &["log", "--trailer", "Signed-off-by", "-n", "1"][..],
    ] {
        assert_loads(repo.path(), args, total);
    }
}

#[test]
fn log_ineligible_follow_line_range_pathspec_walk_full_history() {
    let repo = linear_history(8);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    assert_loads(repo.path(), &["log", "--follow", "f.txt", "-n", "1"], total);
    assert_loads(repo.path(), &["log", "-L", "1,1:f.txt", "-n", "1"], total);
    assert_loads(repo.path(), &["log", "-n", "1", "--", "f.txt"], total);
}

#[test]
fn log_ineligible_exclusion_range_walk_full_history() {
    let repo = linear_history(8);
    let hashes = run_libra_command(&["log", "--format=%H"], repo.path());
    assert_cli_success(&hashes, "hashes");
    let ids: Vec<String> = String::from_utf8_lossy(&hashes.stdout)
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    let exclude = &ids[4];
    let range = format!("{exclude}..HEAD");
    let shown = rev_list_count(repo.path(), &[&range]);
    let total = rev_list_count(repo.path(), &["HEAD"]);
    assert!(shown < total, "range must hide the exclusion closure");
    let (_output, loaded, _basis) = log_with_counts(repo.path(), &["log", "-n", "1", &range]);
    assert_eq!(
        loaded, total,
        "the hook counts the exclusion closure plus the shown commits"
    );
    assert_ne!(loaded, shown);
}

#[test]
fn log_order_author_date_unlimited_stays_full_sort() {
    let repo = fresh_repo();
    commit_at(
        repo.path(),
        "c1.txt",
        "1\n",
        "C1",
        1_940_000_100,
        1_940_000_100,
    );
    commit_at(
        repo.path(),
        "c2.txt",
        "2\n",
        "C2",
        1_940_000_200,
        1_940_000_300,
    );
    commit_at(
        repo.path(),
        "c3.txt",
        "3\n",
        "C3",
        1_940_000_300,
        1_940_000_200,
    );
    assert_eq!(
        log_subjects(repo.path(), &["--author-date-order"]),
        vec!["C2", "C3", "C1"]
    );
    let (_output, loaded, _basis) =
        log_with_counts(repo.path(), &["log", "--author-date-order", "--format=%s"]);
    assert_eq!(loaded, 3);
}

#[test]
fn log_order_author_date_limited_stays_full_sort() {
    let repo = fresh_repo();
    commit_at(
        repo.path(),
        "c1.txt",
        "1\n",
        "C1",
        1_940_000_100,
        1_940_000_100,
    );
    commit_at(
        repo.path(),
        "c2.txt",
        "2\n",
        "C2",
        1_940_000_200,
        1_940_000_300,
    );
    commit_at(
        repo.path(),
        "c3.txt",
        "3\n",
        "C3",
        1_940_000_300,
        1_940_000_200,
    );
    assert_eq!(
        log_subjects(repo.path(), &["--author-date-order", "-n", "1"]),
        vec!["C2"]
    );
    let (_output, loaded, _basis) = log_with_counts(
        repo.path(),
        &["log", "--author-date-order", "-n", "1", "--format=%s"],
    );
    assert_eq!(loaded, 3, "author-date order does not stop early");
}

#[test]
fn log_order_date_order_matches_default() {
    let repo = skew_repo();
    let default = run_libra_command(&["log", "--format=%s"], repo.path());
    let dated = run_libra_command(&["log", "--date-order", "--format=%s"], repo.path());
    assert_cli_success(&default, "default");
    assert_cli_success(&dated, "date-order");
    assert_eq!(default.stdout, dated.stdout);
    assert_eq!(
        String::from_utf8_lossy(&default.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec!["M", "P2", "P1", "B", "A"]
    );
}

#[test]
fn log_pipe_head_equivalent_to_max_count() {
    let repo = skew_repo();
    let full = run_libra_command(&["log", "--format=%s"], repo.path());
    assert_cli_success(&full, "full");
    let text = String::from_utf8_lossy(&full.stdout);
    for n in [1usize, 3] {
        let limited = run_libra_command(&["log", "-n", &n.to_string(), "--format=%s"], repo.path());
        assert_cli_success(&limited, "limited");
        assert_eq!(
            String::from_utf8_lossy(&limited.stdout).as_ref(),
            prefix_bytes(&text, n)
        );
    }
}

#[test]
fn log_ineligible_all_multiple_tips_walk_full_history() {
    let repo = linear_history(8);
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], repo.path()),
        "switch side",
    );
    commit_at(
        repo.path(),
        "side.txt",
        "side\n",
        "SIDE",
        1_900_000_100,
        1_900_000_100,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    let tips = rev_list_count(repo.path(), &["main", "side"]);
    assert_eq!(tips, 9);
    assert_loads(repo.path(), &["log", "-n", "1", "main", "side"], tips);
    let all = rev_list_count(repo.path(), &["--all"]);
    assert_loads(repo.path(), &["log", "--all", "-n", "1"], all);
}

/// LO-06 reuses fixture F2: the `HEAD` decoration may appear only on the
/// commit HEAD points to, whatever range, order or limit the log renders.
fn lo06_log_stdout(repo: &tempfile::TempDir, args: &[&str]) -> String {
    let output = run_libra_command(args, repo.path());
    assert_cli_success(&output, "log with decorations");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn lo06_head_absent_outside_range() {
    let repo = lo_f2_repo();
    assert_eq!(
        lo06_log_stdout(
            &repo,
            &["log", "--decorate=short", "--format=%s%d", "-1", "HEAD~1"]
        ),
        "two (tag: t2, tag: t1, zz, aa)\n"
    );
}

#[test]
fn lo06_reverse_keeps_head_on_head_commit() {
    let repo = lo_f2_repo();
    assert_eq!(
        lo06_log_stdout(
            &repo,
            &["log", "--decorate=short", "--format=%s%d", "--reverse"]
        ),
        "one\ntwo (tag: t2, tag: t1, zz, aa)\nthree (HEAD -> main, tag: reach, octopus-b, octopus-a)\n"
    );
}

#[test]
fn lo06_skip_does_not_move_head() {
    let repo = lo_f2_repo();
    assert_eq!(
        lo06_log_stdout(
            &repo,
            &["log", "--decorate=short", "--format=%s%d", "--skip=1"]
        ),
        "two (tag: t2, tag: t1, zz, aa)\none\n"
    );
}

#[test]
fn lo06_other_branch_has_no_head() {
    let repo = lo_f2_repo();
    assert_eq!(
        lo06_log_stdout(&repo, &["log", "--decorate=short", "--format=%s%d", "zz"]),
        "two (tag: t2, tag: t1, zz, aa)\none\n"
    );
}

#[test]
fn lo06_detached_head_on_its_commit() {
    let repo = lo_f2_repo();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD~1"], repo.path()),
        "detach HEAD~1",
    );
    assert_eq!(
        lo06_log_stdout(&repo, &["log", "--decorate=short", "--format=%s%d", "main"]),
        "three (tag: reach, octopus-b, octopus-a, main)\ntwo (HEAD, tag: t2, tag: t1, zz, aa)\none\n"
    );
}

/// LO-07 decoration-filter gates: fixture F2, `log --decorate=short
/// --format=%s%d -1 HEAD~1` plus the given options; the expected stdout is
/// the row value plus `\n`. Options are passed literally, never through a
/// shell.
fn lo07_decoration_output(options: &[&str]) -> String {
    let repo = lo_f2_repo();
    let mut args = vec!["log", "--decorate=short", "--format=%s%d", "-1", "HEAD~1"];
    args.extend_from_slice(options);
    let output = run_libra_command(&args, repo.path());
    assert_cli_success(&output, "log with decoration filters");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn lo07_glob_shorthand_heads() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/a*"]),
        "two (aa)\n"
    );
}

#[test]
fn lo07_glob_full_heads() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=refs/heads/*"]),
        "two (zz, aa)\n"
    );
}

#[test]
fn lo07_short_name_glob_does_not_match() {
    assert_eq!(lo07_decoration_output(&["--decorate-refs=a*"]), "two\n");
}

#[test]
fn lo07_star_matches_all_refs() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=*"]),
        "two (tag: t2, tag: t1, zz, aa)\n"
    );
}

#[test]
fn lo07_shorthand_tag_exact() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=tags/t2"]),
        "two (tag: t2)\n"
    );
}

#[test]
fn lo07_prefix_respects_component_boundary() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=refs/heads/a"]),
        "two\n"
    );
}

#[test]
fn lo07_shorthand_namespace_prefix() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads"]),
        "two (zz, aa)\n"
    );
}

#[test]
fn lo07_trailing_slash_stripped() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=refs/heads/"]),
        "two (zz, aa)\n"
    );
}

#[test]
fn lo07_question_mark_glob() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=tags/t?"]),
        "two (tag: t2, tag: t1)\n"
    );
}

#[test]
fn lo07_star_crosses_slash() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=*t1"]),
        "two (tag: t1)\n"
    );
}

#[test]
fn lo07_bracket_class_glob() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/[a]a"]),
        "two (aa)\n"
    );
}

#[test]
fn lo07_repeated_include_union() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/aa", "--decorate-refs=tags/t1"]),
        "two (tag: t1, aa)\n"
    );
}

#[test]
fn lo07_comma_is_literal() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/aa,tags/t1"]),
        "two\n"
    );
}

#[test]
fn lo07_empty_include_matches_all_refs() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs="]),
        "two (tag: t2, tag: t1, zz, aa)\n"
    );
}

#[test]
fn lo07_exclude_glob() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs-exclude=heads/*"]),
        "two (tag: t2, tag: t1)\n"
    );
}

#[test]
fn lo07_exclude_short_name_no_match() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs-exclude=aa"]),
        "two (tag: t2, tag: t1, zz, aa)\n"
    );
}

#[test]
fn lo07_repeated_exclude() {
    assert_eq!(
        lo07_decoration_output(&[
            "--decorate-refs-exclude=heads/aa",
            "--decorate-refs-exclude=tags/t1"
        ]),
        "two (tag: t2, zz)\n"
    );
}

#[test]
fn lo07_include_then_exclude() {
    assert_eq!(
        lo07_decoration_output(&[
            "--decorate-refs=heads/*",
            "--decorate-refs-exclude=heads/z*"
        ]),
        "two (aa)\n"
    );
}

#[test]
fn lo07_exclude_beats_include() {
    assert_eq!(
        lo07_decoration_output(&[
            "--decorate-refs=heads/aa",
            "--decorate-refs-exclude=heads/aa"
        ]),
        "two\n"
    );
}

#[test]
fn lo07_empty_exclude_drops_all_refs() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs-exclude="]),
        "two\n"
    );
}

#[test]
fn lo07_class_with_regex_set_operator() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/[a&&b]a"]),
        "two (aa)\n"
    );
}

#[test]
fn lo07_posix_class() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/[[:alpha:]][[:alpha:]]"]),
        "two (zz, aa)\n"
    );
}

#[test]
fn lo07_backslash_escape_in_glob() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/\\a*"]),
        "two (aa)\n"
    );
}

#[test]
fn lo07_backslash_without_glob_is_literal_prefix() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/\\aa"]),
        "two\n"
    );
}

#[test]
fn lo07_unterminated_class_matches_nothing() {
    assert_eq!(
        lo07_decoration_output(&["--decorate-refs=heads/a["]),
        "two\n"
    );
}

/// LO-08 gates: `HEAD` passes the same decoration filters as any other
/// decoration, and `HEAD -> <branch>` needs both `HEAD` and the branch.
fn lo08_decoration_output(options: &[&str]) -> String {
    let repo = lo_f2_repo();
    let mut args = vec!["log", "--decorate=short", "--format=%s%d", "-1"];
    args.extend_from_slice(options);
    let output = run_libra_command(&args, repo.path());
    assert_cli_success(&output, "log with HEAD decoration filters");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn lo08_include_head_only() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs=HEAD"]),
        "three (HEAD)\n"
    );
}

#[test]
fn lo08_exclude_head() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs-exclude=HEAD"]),
        "three (tag: reach, octopus-b, octopus-a, main)\n"
    );
}

#[test]
fn lo08_include_heads_drops_head() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs=refs/heads"]),
        "three (octopus-b, octopus-a, main)\n"
    );
}

#[test]
fn lo08_exclude_current_branch_keeps_bare_head() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs-exclude=refs/heads/main"]),
        "three (HEAD, tag: reach, octopus-b, octopus-a)\n"
    );
}

#[test]
fn lo08_head_and_branch_compose_arrow() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs=HEAD", "--decorate-refs=heads/main"]),
        "three (HEAD -> main)\n"
    );
}

#[test]
fn lo08_include_and_exclude_without_head() {
    assert_eq!(
        lo08_decoration_output(&[
            "--decorate-refs=heads/*",
            "--decorate-refs-exclude=heads/oc*"
        ]),
        "three (main)\n"
    );
}

#[test]
fn lo08_exclude_all_refs_keeps_head() {
    assert_eq!(
        lo08_decoration_output(&["--decorate-refs-exclude=*"]),
        "three (HEAD)\n"
    );
}

#[test]
fn lo08_detached_head_filtered_out() {
    let repo = lo_f2_repo();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], repo.path()),
        "detach HEAD",
    );
    let output = run_libra_command(
        &[
            "log",
            "--decorate=short",
            "--format=%s%d",
            "-1",
            "--decorate-refs=refs/heads",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "detached HEAD with head-only ref filter");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "three (octopus-b, octopus-a, main)\n"
    );
}

/// LG-01 (M-GREP G1..G10): `--grep` dialect, multi-pattern, and scope matrix.
#[test]
#[serial(cwd)]
fn test_log_grep_pattern_types_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Four commits whose subjects exercise the matrix.
    for (file, message) in [
        ("a.txt", "init"),
        ("b.txt", "fooXbar"),
        ("c.txt", "c++ (fix)"),
        ("d.txt", "foo.bar aaa"),
    ] {
        fs::write(p.join(file), format!("{file}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", message, "--no-verify"], p),
            "commit",
        );
    }

    let subjects = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "log grep");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // G1: BRE treats `+`/`(`/`)` literally, so the whole subject matches.
    assert_eq!(
        subjects(&["log", "--format=%s", "--grep", "c++ (fix)"]),
        vec!["c++ (fix)"]
    );
    // G2: `.` is the BRE any-char operator.
    assert_eq!(
        subjects(&["log", "--format=%s", "--grep", "foo.bar"]),
        vec!["foo.bar aaa", "fooXbar"]
    );
    // G3: `a+` is a literal BRE, so nothing matches; `-E` makes it ERE.
    assert!(subjects(&["log", "--format=%s", "--grep", "a+"]).is_empty());
    let extended = subjects(&["log", "--format=%s", "-E", "--grep", "a+"]);
    assert!(
        extended
            .iter()
            .any(|candidate| candidate.as_str() == "foo.bar aaa")
    );
    assert!(
        extended
            .iter()
            .any(|candidate| candidate.as_str() == "fooXbar")
    );
    // G4: fixed strings bypass the regex engine.
    assert_eq!(
        subjects(&["log", "--format=%s", "-F", "--grep", "foo.bar"]),
        vec!["foo.bar aaa"]
    );
    assert_eq!(
        subjects(&[
            "log",
            "--format=%s",
            "--fixed-strings",
            "--grep",
            "c++ (fix)"
        ]),
        vec!["c++ (fix)"]
    );
    // G5: explicit basic dialect and the Perl dialect (LG-14 engine).
    let basic = subjects(&["log", "--format=%s", "--basic-regexp", "--grep", r"a\+"]);
    assert!(
        basic
            .iter()
            .any(|candidate| candidate.as_str() == "foo.bar aaa")
    );
    assert!(
        basic
            .iter()
            .any(|candidate| candidate.as_str() == "fooXbar")
    );
    let perl = run_libra_command(&["log", "--grep", "a{2,}", "-P", "--format=%s", "HEAD"], p);
    assert_cli_success(&perl, "log -P --grep");
    let perl_text = String::from_utf8_lossy(&perl.stdout);
    assert_eq!(perl_text.trim(), "foo.bar aaa", "{perl_text}");
    // G6: `--all-match` requires every pattern; the default is any.
    assert_eq!(
        subjects(&[
            "log",
            "--format=%s",
            "--all-match",
            "--grep",
            "foo",
            "--grep",
            "aaa"
        ]),
        vec!["foo.bar aaa"]
    );
    let any = subjects(&["log", "--format=%s", "--grep", "foo", "--grep", "aaa"]);
    assert!(
        any.iter()
            .any(|candidate| candidate.as_str() == "foo.bar aaa")
    );
    assert!(any.iter().any(|candidate| candidate.as_str() == "fooXbar"));
    // G10: an invalid BRE is a CLI usage error naming the pattern.
    let invalid = run_libra_command(&["log", "--grep", r"a\(", "HEAD"], p);
    assert_eq!(invalid.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("invalid --grep pattern"), "{stderr}");
    assert!(stderr.contains(r"a\("), "{stderr}");
}

/// LG-02 (M-NOTES N1..N9): default notes display, switches, `%N`, and JSON.
#[test]
#[serial(cwd)]
fn test_log_displays_notes_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // N1: a default-ref note is displayed by the built-in format.
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "note body"], p),
        "add default note",
    );
    let default_log = run_libra_command(&["log", "-1"], p);
    assert_cli_success(&default_log, "log -1");
    let text = String::from_utf8_lossy(&default_log.stdout);
    assert!(text.contains("\nNotes:\n"), "{text:?}");
    assert!(text.contains("    note body"), "{text:?}");

    // N2: --no-notes suppresses the block.
    let no_notes = run_libra_command(&["log", "-1", "--no-notes"], p);
    assert_cli_success(&no_notes, "log --no-notes");
    let text = String::from_utf8_lossy(&no_notes.stdout);
    assert!(!text.contains("Notes:"), "{text:?}");

    // N3: --notes / --show-notes re-enable it.
    for flag in ["--notes", "--show-notes"] {
        let out = run_libra_command(&["log", "-1", flag], p);
        assert_cli_success(&out, "log notes flag");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Notes:"),
            "{flag}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // N4: another ref renders its short name and only its note.
    assert_cli_success(
        &run_libra_command(
            &[
                "notes",
                "--ref",
                "refs/notes/other",
                "add",
                "-m",
                "other body",
            ],
            p,
        ),
        "add other note",
    );
    let other = run_libra_command(&["log", "-1", "--notes=other"], p);
    assert_cli_success(&other, "log --notes=other");
    let text = String::from_utf8_lossy(&other.stdout);
    assert!(text.contains("Notes (other):"), "{text:?}");
    assert!(text.contains("other body"), "{text:?}");
    assert!(!text.contains("note body"), "{text:?}");

    // N5/N6: `%N` expands the note; a custom format suppresses the block.
    let placeholder = run_libra_command(&["log", "-1", "--format=%s%n%N"], p);
    assert_cli_success(&placeholder, "log %N");
    let text = String::from_utf8_lossy(&placeholder.stdout);
    assert!(text.contains("note body"), "{text:?}");
    assert!(!text.contains("Notes:"), "{text:?}");

    // N9: JSON gains a `notes` array without removing existing fields.
    let json = run_libra_command(&["--machine", "log", "-1"], p);
    assert_cli_success(&json, "machine log");
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
    let entry = &parsed["data"]["commits"][0];
    assert_eq!(entry["notes"][0], "note body");
    assert!(entry["hash"].is_string(), "existing fields preserved");
}

/// LG-02 (M-NOTES N8): `t3301` notes-display ports.
#[test]
#[serial(cwd)]
fn test_t3301_notes_display_ports() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "Reviewed-by: Alice"], p),
        "notes add",
    );

    // t3301:64 — `git log --format=%N` expands the note on HEAD.
    let fmt = run_libra_command(&["log", "-1", "--format=%N"], p);
    assert_cli_success(&fmt, "log %N");
    assert!(
        String::from_utf8_lossy(&fmt.stdout).contains("Reviewed-by: Alice"),
        "{}",
        String::from_utf8_lossy(&fmt.stdout)
    );

    // t3301:154 — default `log` shows the note block.
    let default_log = run_libra_command(&["log", "-1"], p);
    assert!(String::from_utf8_lossy(&default_log.stdout).contains("Notes:"));

    // t3301:282 — `--no-notes` hides it again.
    let hidden = run_libra_command(&["log", "-1", "--no-notes"], p);
    assert!(!String::from_utf8_lossy(&hidden.stdout).contains("Notes:"));
}

/// LG-05 (M-LAYOUT L1): default log layout matches Git — unpadded day, one
/// blank line between commits, and no blank line after the final commit.
#[test]
#[serial(cwd)]
fn test_log_default_layout_matches_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Rewrite the base commit with a single-digit day so the padding rule is
    // observable (`Fri Jan 2 ...`, not `Fri Jan 02 ...`).
    fs::write(p.join("tracked.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add one");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "second", "--no-verify"],
            p,
            &[
                ("GIT_AUTHOR_DATE", "2026-01-02T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2026-01-02T00:00:00Z"),
            ],
        ),
        "commit with fixed date",
    );

    let out = run_libra_command(&["log", "-2"], p);
    assert_cli_success(&out, "log -2");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.contains("Date:   Fri Jan 2 00:00:00 2026 +0000"),
        "unpadded day: {text:?}"
    );
    assert!(
        !text.contains("Jan 02"),
        "day must not be zero-padded: {text:?}"
    );
    // Exactly one blank line between the two commit records.
    let between = text.split("commit ").nth(2).expect("second commit record");
    assert!(
        between.starts_with(|c: char| c.is_ascii_alphanumeric()),
        "blank line separates records: {text:?}"
    );
    let separator_count = text.matches("\n\ncommit ").count();
    assert_eq!(
        separator_count, 1,
        "one blank line between commits: {text:?}"
    );
    // No trailing blank line after the last commit.
    assert!(text.ends_with('\n'), "newline-terminated: {text:?}");
    assert!(
        !text.ends_with("\n\n"),
        "no blank line after the last commit: {text:?}"
    );
}

/// LG-05 (M-LAYOUT L3): `--oneline` / `--pretty` / `--format` are last-wins.
#[test]
#[serial(cwd)]
fn test_log_format_last_one_wins() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let full_hash = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let format_after_oneline = run_libra_command(&["log", "-1", "--oneline", "--format=%H"], p);
    assert_cli_success(&format_after_oneline, "oneline then format");
    assert_eq!(
        String::from_utf8_lossy(&format_after_oneline.stdout).trim(),
        full_hash,
        "--format after --oneline wins"
    );

    let oneline_after_format = run_libra_command(&["log", "-1", "--format=%H", "--oneline"], p);
    assert_cli_success(&oneline_after_format, "format then oneline");
    let text = String::from_utf8_lossy(&oneline_after_format.stdout);
    assert!(
        text.trim().ends_with("base") && text.trim().starts_with(&full_hash[..7]),
        "--oneline after --format wins: {text:?}"
    );

    let pretty_after_oneline = run_libra_command(&["log", "-1", "--oneline", "--pretty=%s"], p);
    assert_cli_success(&pretty_after_oneline, "oneline then pretty");
    assert_eq!(
        String::from_utf8_lossy(&pretty_after_oneline.stdout).trim(),
        "base",
        "--pretty after --oneline wins"
    );

    let oneline_after_pretty = run_libra_command(&["log", "-1", "--pretty=%H", "--oneline"], p);
    assert_cli_success(&oneline_after_pretty, "pretty then oneline");
    let text = String::from_utf8_lossy(&oneline_after_pretty.stdout);
    assert!(
        text.trim().ends_with("base") && text.trim().starts_with(&full_hash[..7]),
        "--oneline after --pretty wins: {text:?}"
    );
}

/// LG-07 (M-GRAPH R1/R3/R4): `--graph` column allocation matches Git's
/// fixtures (fork with `|/`, two-way merge, octopus `*-.`), and `--graph`
/// implies topological order with LIFO tie handling.
#[test]
#[serial(cwd)]
fn test_log_graph_matches_git_fixtures() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |file: &str, content: &str, message: &str, date: &str| {
        fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", message, "--no-verify"],
                p,
                &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
            ),
            "commit",
        );
    };

    // Forked history: main (newer) and side (older) share the base commit.
    assert_cli_success(
        &run_libra_command(&["checkout", "-q", "-b", "side"], p),
        "branch",
    );
    commit("side1.txt", "s1\n", "side1", "2026-01-02T00:00:00Z");
    commit("side2.txt", "s2\n", "side2", "2026-01-03T00:00:00Z");
    assert_cli_success(
        &run_libra_command(&["checkout", "-q", "main"], p),
        "checkout main",
    );
    commit("main1.txt", "m1\n", "main1", "2026-01-04T00:00:00Z");
    commit("main2.txt", "m2\n", "main2", "2026-01-05T00:00:00Z");

    let fork = run_libra_command(&["log", "--graph", "--format=%s", "--all"], p);
    assert_cli_success(&fork, "fork graph");
    let lines: Vec<String> = String::from_utf8_lossy(&fork.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    // R1/R4: main commits first, then the side branch, then the `|/` join.
    assert_eq!(lines.len(), 6, "{lines:?}");
    assert!(
        lines[0].starts_with("* ") && lines[0].ends_with("main2"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("* ") && lines[1].ends_with("main1"),
        "{lines:?}"
    );
    assert!(
        lines[2].starts_with("| * ") && lines[2].ends_with("side2"),
        "{lines:?}"
    );
    assert!(
        lines[3].starts_with("| * ") && lines[3].ends_with("side1"),
        "{lines:?}"
    );
    assert_eq!(lines[4], "|/  ", "{lines:?}");
    assert!(
        lines[5].starts_with("* ") && lines[5].ends_with("base"),
        "{lines:?}"
    );

    // Two-way merge: merge commit, `|\`, side, main, `|/`, base.
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "--no-ff", "side", "-m", "merge", "--no-verify"],
            p,
            &[
                ("GIT_AUTHOR_DATE", "2026-01-06T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2026-01-06T00:00:00Z"),
            ],
        ),
        "merge",
    );
    let merged = run_libra_command(&["log", "--graph", "--format=%s", "--all"], p);
    assert_cli_success(&merged, "merge graph");
    let lines: Vec<String> = String::from_utf8_lossy(&merged.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        lines[0].starts_with("*   ") && lines[0].ends_with("merge"),
        "{lines:?}"
    );
    assert_eq!(lines[1], "|\\  ", "{lines:?}");
    assert!(lines.iter().any(|line| line == "|/  "), "{lines:?}");
    assert!(lines.iter().any(|line| line.ends_with("base")), "{lines:?}");
}

/// LG-07 (M-GRAPH R3): octopus merge fixture (`t4214:39`-style).
#[test]
#[serial(cwd)]
fn test_log_graph_octopus_fixture() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |file: &str, content: &str, message: &str, date: &str| {
        fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", message, "--no-verify"],
                p,
                &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
            ),
            "commit",
        );
    };

    assert_cli_success(&run_libra_command(&["checkout", "-q", "-b", "o1"], p), "o1");
    commit("o1.txt", "o1\n", "oct1", "2026-01-02T00:00:00Z");
    assert_cli_success(&run_libra_command(&["checkout", "-q", "main"], p), "main");
    assert_cli_success(&run_libra_command(&["checkout", "-q", "-b", "o2"], p), "o2");
    commit("o2.txt", "o2\n", "oct2", "2026-01-03T00:00:00Z");
    assert_cli_success(&run_libra_command(&["checkout", "-q", "main"], p), "main2");
    commit("main1.txt", "m\n", "main1", "2026-01-04T00:00:00Z");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "merge",
                "--no-ff",
                "o1",
                "o2",
                "-m",
                "octopus",
                "--no-verify",
            ],
            p,
            &[
                ("GIT_AUTHOR_DATE", "2026-01-05T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2026-01-05T00:00:00Z"),
            ],
        ),
        "octopus merge",
    );

    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], p);
    assert_cli_success(&out, "octopus graph");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        lines[0].starts_with("*-.") && lines[0].ends_with("octopus"),
        "{lines:?}"
    );
    assert_eq!(lines[1], "|\\ \\  ", "{lines:?}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("| | * ") && line.ends_with("oct2")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("| * | ") && line.ends_with("oct1")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "* / " || line.starts_with("* / ")),
        "{lines:?}"
    );
}

/// LG-14 (M-GTYPE P7): `log -P --grep` uses the same Perl engine as `grep -P`.
#[test]
#[serial(cwd)]
fn test_log_perl_regexp_grep() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (file, message) in [
        ("a.txt", "init"),
        ("b.txt", "fooXbar"),
        ("c.txt", "c++ (fix)"),
        ("d.txt", "foobar aaa"),
    ] {
        fs::write(p.join(file), format!("{file}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", message, "--no-verify"], p),
            "commit",
        );
    }

    // Lookahead is a Perl-only feature.
    let lookahead = run_libra_command(
        &["log", "-P", "--grep", "foo(?=bar)", "--format=%s", "HEAD"],
        p,
    );
    assert_cli_success(&lookahead, "log -P lookahead");
    assert_eq!(
        String::from_utf8_lossy(&lookahead.stdout).trim(),
        "foobar aaa"
    );

    // Backreference.
    let backref = run_libra_command(&["log", "-P", "--grep", r"(o)\1", "--format=%s", "HEAD"], p);
    assert_cli_success(&backref, "log -P backref");
    let backref_text = String::from_utf8_lossy(&backref.stdout);
    // Both subjects contain a doubled `o`.
    assert!(backref_text.contains("foobar aaa"), "{backref_text}");
    assert!(backref_text.contains("fooXbar"), "{backref_text}");

    // Unsupported PCRE syntax is a usage error naming the feature.
    let unsupported = run_libra_command(&["log", "-P", "--grep", r"\Kfoo", "HEAD"], p);
    assert_eq!(unsupported.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&unsupported.stderr).contains(r"\K"),
        "{}",
        String::from_utf8_lossy(&unsupported.stderr)
    );
}

fn log_readonly_snapshot(repo: &std::path::Path) -> String {
    use libra::storage::runtime::open_git_store_read_only;
    use sha2::{Digest, Sha256};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build snapshot runtime");
    let storage_dir = repo.join(".libra");
    let (references, notes) = runtime.block_on(async {
        let store = open_git_store_read_only(&storage_dir)
            .await
            .expect("open repository git store");
        let mut ref_rows: Vec<String> = store
            .list_refs(None)
            .await
            .expect("snapshot reference rows")
            .into_iter()
            .map(|r| format!("{:?}|{:?}", r.key, r.target))
            .collect();
        ref_rows.sort();
        let mut note_rows: Vec<String> = store
            .list_all_notes()
            .await
            .expect("snapshot notes rows")
            .into_iter()
            .map(|n| format!("{}|{}|{}", n.notes_ref, n.object, n.blob))
            .collect();
        note_rows.sort();
        (ref_rows.join("\n"), note_rows.join("\n"))
    });
    let mut snapshot = format!("reference:{references}\nnotes:{notes}\nrefs-files:\n");
    let refs_root = repo.join(".libra").join("refs");
    let mut refs = Vec::new();
    if refs_root.is_dir() {
        let mut stack = vec![refs_root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read refs dir") {
                let path = entry.expect("ref entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.is_file() {
                    let bytes = std::fs::read(&path).expect("read ref file");
                    let digest = Sha256::digest(&bytes);
                    refs.push(format!(
                        "{} {:x}",
                        path.strip_prefix(repo).unwrap().display(),
                        digest
                    ));
                }
            }
        }
    }
    refs.sort();
    for line in refs {
        snapshot.push_str(&line);
        snapshot.push('\n');
    }
    snapshot
}

fn run_log_with_snapshot(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    let before = log_readonly_snapshot(repo);
    let output = run_libra_command(args, repo);
    let after = log_readonly_snapshot(repo);
    assert_eq!(before, after, "log changed refs/notes: {args:?}");
    output
}

/// LS-01 (#949): a tag chain is peeled iteratively, so `log --decorate` and
/// `%D`/`%d` name every tag in the chain, including a 200-deep chain.
#[test]
fn decorate_nested_annotated_tags() {
    fn tag_object_id(repo: &std::path::Path, name: &str) -> String {
        let out = run_libra_command(&["show-ref", "--tags"], repo);
        assert_cli_success(&out, "show-ref --tags");
        let needle = format!("refs/tags/{name}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| {
                let mut parts = line.split_whitespace();
                let oid = parts.next()?;
                (parts.next() == Some(needle.as_str())).then(|| oid.to_string())
            })
            .unwrap_or_else(|| panic!("tag {name} missing from show-ref"))
    }

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], p),
        "disable vault signing",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "t1", "t1", "HEAD"], p),
        "tag t1",
    );
    let t1 = tag_object_id(p, "t1");
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "t2", "t2", &t1], p),
        "tag t2",
    );
    let t2 = tag_object_id(p, "t2");
    assert_ne!(t1, t2, "t2 must point at the t1 tag object");
    let t2_body = run_libra_command(&["cat-file", "-p", "refs/tags/t2"], p);
    assert_cli_success(&t2_body, "cat-file t2");
    let t2_body = String::from_utf8_lossy(&t2_body.stdout);
    assert!(t2_body.contains(&format!("object {t1}\n")), "{t2_body}");
    assert!(t2_body.contains("type tag\n"), "{t2_body}");

    // AC1: short decoration names both tags.
    let short = run_log_with_snapshot(p, &["log", "--decorate=short", "-1"]);
    assert_cli_success(&short, "log --decorate=short -1");
    let first = String::from_utf8_lossy(&short.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    assert!(
        first.contains("(HEAD -> main, tag: t2, tag: t1)"),
        "{first}"
    );

    // AC2/AC3: `%D` and `%d` force decoration even when piped.
    let upper = run_log_with_snapshot(p, &["log", "-1", "--format=%D"]);
    assert_cli_success(&upper, "log --format=%D");
    assert_eq!(
        String::from_utf8_lossy(&upper.stdout),
        "HEAD -> main, tag: t2, tag: t1\n"
    );
    let lower = run_log_with_snapshot(p, &["log", "-1", "--format=%d"]);
    assert_cli_success(&lower, "log --format=%d");
    assert_eq!(
        String::from_utf8_lossy(&lower.stdout),
        " (HEAD -> main, tag: t2, tag: t1)\n"
    );

    // AC4: a 200-layer annotated-tag chain is fully decorated.
    let mut previous = t1;
    for depth in 1..=200 {
        let name = format!("d{depth}");
        let target = if depth == 1 {
            let out = run_libra_command(&["rev-parse", "HEAD"], p);
            assert_cli_success(&out, "rev-parse HEAD");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            previous.clone()
        };
        assert_cli_success(
            &run_libra_command(&["tag", "-m", &name, &name, &target], p),
            &format!("tag {name}"),
        );
        previous = tag_object_id(p, &name);
    }
    let deep = run_log_with_snapshot(p, &["log", "-1", "--format=%D"]);
    assert_cli_success(&deep, "log deep --format=%D");
    let deep_stdout = String::from_utf8_lossy(&deep.stdout);
    let decorations: Vec<&str> = deep_stdout.trim_end().split(", ").collect();
    for depth in 1..=200 {
        let expected = format!("tag: d{depth}");
        assert!(
            decorations.iter().any(|item| *item == expected),
            "missing {expected} in {} decorations",
            decorations.len()
        );
    }

    // `%D` always renders decorations, independent of `--decorate=no` and
    // `--no-decorate`, matching Git.
    for flag in ["--decorate=no", "--no-decorate"] {
        let forced = run_log_with_snapshot(p, &["log", "-1", "--format=%D", flag]);
        assert_cli_success(&forced, flag);
        let forced = String::from_utf8_lossy(&forced.stdout);
        assert!(forced.contains("HEAD -> main"), "{forced}");
        assert!(forced.contains("tag: t2"), "{forced}");
        assert!(forced.contains("tag: t1"), "{forced}");
    }
}

#[test]
fn test_log_decorate_config_boolean_and_raw_suppression() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "v1", "v1"], p),
        "annotated v1",
    );
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let short = &oid[..7];
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], p),
            "config set",
        );
    };
    let stdout = |args: &[&str]| {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "log runs");
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: Git boolean true values enable short decoration.
    for value in ["true", "yes", "on", "1"] {
        set("log.decorate", value);
        assert_eq!(
            stdout(&["log", "-1", "--oneline"]),
            format!(
                "{short} (HEAD -> main, tag: v1) {}\n",
                first_subject(&stdout(&["log", "-1", "--oneline"]))
            ),
            "AC1: {value}"
        );
    }
    // AC2: false values disable it.
    for value in ["false", "no", "off", "0"] {
        set("log.decorate", value);
        assert!(
            !stdout(&["log", "-1", "--oneline"]).contains("HEAD -> main"),
            "AC2: {value} must not decorate"
        );
    }
    // AC3/AC4: an invalid value behaves like `no`, silently.
    set("log.decorate", "bogus");
    let out = run_libra_command(&["log", "-1", "--oneline"], p);
    assert_cli_success(&out, "AC4: no error for an invalid value");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        stdout(&["log", "-1", "--oneline"]),
        "AC3"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "AC4: stderr must stay empty"
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("HEAD -> main"));

    // AC5: `--pretty=raw` suppresses the configured decoration.
    set("log.decorate", "short");
    let raw = stdout(&["log", "-1", "--pretty=raw"]);
    assert_eq!(
        raw.lines().next(),
        Some(format!("commit {oid}").as_str()),
        "AC5"
    );

    // AC6: an explicit `--decorate=short` still wins.
    let explicit = stdout(&["log", "-1", "--pretty=raw", "--decorate=short"]);
    assert_eq!(
        explicit.lines().next(),
        Some(format!("commit {oid} (HEAD -> main, tag: v1)").as_str()),
        "AC6"
    );

    // AC7: `format.pretty=raw` is only a default and does not suppress.
    set("format.pretty", "raw");
    let from_config = stdout(&["log", "-1"]);
    assert_eq!(
        from_config.lines().next(),
        Some(format!("commit {oid} (HEAD -> main, tag: v1)").as_str()),
        "AC7"
    );

    // AC8: `--format=raw` suppresses like `--pretty=raw`.
    let format_raw = stdout(&["log", "-1", "--format=raw"]);
    assert_eq!(
        format_raw.lines().next(),
        Some(format!("commit {oid}").as_str()),
        "AC8"
    );
}

/// The subject line of a one-line `log -1 --oneline` output.
fn first_subject(line: &str) -> String {
    line.split_once(") ")
        .map(|(_, subject)| subject)
        .unwrap_or(line)
        .trim()
        .to_string()
}

#[test]
fn log_exclude_decoration_config() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "v", "v1"], p),
        "annotated v1",
    );
    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], p),
            "config set",
        );
    };
    let decoration = |args: &[&str]| {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "log runs");
        let line = String::from_utf8_lossy(&out.stdout).to_string();
        let line = line.lines().next().unwrap_or_default().to_string();
        // Return just the decoration, without the subject.
        match (line.find('('), line.rfind(')')) {
            (Some(start), Some(end)) if end > start => line[start..=end].to_string(),
            _ => String::new(),
        }
    };

    // AC1: exclude tags → only the HEAD arrow remains.
    set("log.excludeDecoration", "refs/tags/*");
    assert_eq!(
        decoration(&["log", "-1", "--oneline", "--decorate=short"]),
        "(HEAD -> main)",
        "AC1"
    );

    // AC2: a second exclude value also applies.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--add",
                "log.excludeDecoration",
                "refs/heads/*",
            ],
            p,
        ),
        "second exclude value",
    );
    assert_eq!(
        decoration(&["log", "-1", "--oneline", "--decorate=short"]),
        "(HEAD)",
        "AC2"
    );

    // AC3: an explicit `--decorate-refs` overrides the configured excludes.
    assert_eq!(
        decoration(&[
            "log",
            "-1",
            "--oneline",
            "--decorate=short",
            "--decorate-refs=refs/tags/v1",
        ]),
        "(tag: v1)",
        "AC3"
    );

    // AC4: an empty value is Git's empty exclusion pattern (HEAD survives).
    let empty = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "log.excludeDecoration", ""],
            empty.path(),
        ),
        "empty exclude value",
    );
    let out = run_libra_command(
        &["log", "-1", "--oneline", "--decorate=short"],
        empty.path(),
    );
    assert_cli_success(&out, "AC4: log runs");
    let line = String::from_utf8_lossy(&out.stdout).to_string();
    let first = line.lines().next().unwrap_or_default();
    assert!(first.contains("(HEAD)"), "AC4: {}", first);
}

#[test]
fn decorate_refs_issue_952_remaining() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F04: commit C is HEAD -> main, also branch `topic`, tag `v1-tag`
    // and the remote-tracking `origin/main`.
    let work = tempfile::tempdir().expect("work dir");
    let bare = work.path().join("origin");
    std::fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(&run_libra_command(&["init", "--bare"], &bare), "init bare");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init repo");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "v", "v1-tag"], &repo),
        "tag v1-tag",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], &repo),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", bare.to_str().expect("bare")],
            &repo,
        ),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &repo),
        "push main",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo),
        "fetch origin",
    );

    let decoration = |args: &[&str]| {
        let out = run_libra_command(args, &repo);
        assert_cli_success(&out, "log runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let line = text.lines().next().unwrap_or_default();
        match (line.find('('), line.rfind(')')) {
            (Some(start), Some(end)) if end > start => line[start..=end].to_string(),
            _ => String::new(),
        }
    };

    // AC1: an unprefixed wildcard selects only the tag.
    assert_eq!(
        decoration(&[
            "log",
            "-1",
            "--oneline",
            "--decorate=short",
            "--decorate-refs=*tag*"
        ]),
        "(tag: v1-tag)",
        "AC1"
    );

    // AC2: only HEAD survives its own include filter.
    assert_eq!(
        decoration(&[
            "log",
            "-1",
            "--oneline",
            "--decorate=short",
            "--decorate-refs=HEAD"
        ]),
        "(HEAD)",
        "AC2"
    );

    // AC3: excluding HEAD leaves the remaining decorations, arrow removed.
    assert_eq!(
        decoration(&[
            "log",
            "-1",
            "--oneline",
            "--decorate=short",
            "--decorate-refs-exclude=HEAD",
        ]),
        "(tag: v1-tag, origin/main, topic, main)",
        "AC3"
    );

    // AC4: the default order is HEAD arrow, tags, remote-tracking, local.
    assert_eq!(
        decoration(&["log", "-1", "--oneline", "--decorate=short"]),
        "(HEAD -> main, tag: v1-tag, origin/main, topic)",
        "AC4"
    );
}

#[test]
fn simplify_by_decoration() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F05: root → a → b(tag v1) → c on main; side branches from `a`
    // (s1, s2 tag v2) and is merged back into main.
    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    let commit = |msg: &str, file: &str, content: &str| {
        std::fs::write(p.join(file), content).expect("write file");
        assert_cli_success(&run_libra_command(&["add", file], p), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string()
    };
    let root = commit("root", "f", "r\n");
    let a = commit("a", "f", "a\n");
    let b = commit("b", "f", "b\n");
    assert_cli_success(&run_libra_command(&["tag", "-m", "v1", "v1"], p), "tag v1");
    let c = commit("c", "f", "c\n");
    assert_cli_success(
        &run_libra_command(&["branch", "side", &a], p),
        "branch side",
    );
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    commit("s1", "s", "s1\n");
    let s2 = commit("s2", "s", "s2\n");
    assert_cli_success(&run_libra_command(&["tag", "-m", "v2", "v2"], p), "tag v2");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge", "--no-ff"], p),
        "merge side",
    );
    let merge = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert!(
        !merge.is_empty() && merge != c,
        "the merge created a commit"
    );

    let list = |args: &[&str]| {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "log runs");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    // AC1: decorated commits plus the repository root (Git 2.56.0 fixture).
    assert_eq!(
        list(&["log", "--simplify-by-decoration", "--format=%H"]),
        vec![merge.clone(), s2.clone(), b.clone(), root.clone()],
        "AC1"
    );

    // AC2: only `v2` decorates → s2 plus the root.
    assert_eq!(
        list(&[
            "log",
            "--simplify-by-decoration",
            "--decorate-refs=refs/tags/v2",
            "--format=%H",
        ]),
        vec![s2.clone(), root.clone()],
        "AC2"
    );

    // AC3: excluding `v2` keeps the branch/merge decorations.
    assert_eq!(
        list(&[
            "log",
            "--simplify-by-decoration",
            "--decorate-refs-exclude=refs/tags/v2",
            "--format=%H",
        ]),
        vec![merge, s2, b, root],
        "AC3"
    );
}

#[test]
fn log_clear_decorations_and_initial_decoration_set() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    // Libra has no command that writes a `refs/notes/*` reference row, so the
    // fixture inserts one directly (the `reference` store accepts full names).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let store = libra::storage::runtime::open_git_store_read_write(&p.join(".libra"))
            .await
            .expect("open git store");
        store
            .update_ref_cas(
                &libra::storage::git_store::RefKey::LocalBranch {
                    name: "refs/notes/custom".to_string(),
                },
                None,
                Some(&libra::storage::git_store::RefTarget::Direct(oid.clone())),
                &[],
            )
            .await
            .expect("seeding the notes reference");
    });

    let decoration = |args: &[&str]| {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "log runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        text.lines().next().unwrap_or_default().to_string()
    };

    // Default: `refs/notes/*` is outside Git's decoration namespaces.
    let default_line = decoration(&["log", "-1", "--oneline", "--decorate=short"]);
    assert!(
        !default_line.contains("notes/custom"),
        "default must hide notes: {default_line}"
    );

    // `--clear-decorations` widens the namespaces.
    let cleared = decoration(&[
        "log",
        "-1",
        "--oneline",
        "--decorate=short",
        "--clear-decorations",
    ]);
    assert!(
        cleared.contains("notes/custom"),
        "--clear-decorations must show notes: {cleared}"
    );

    // `log.initialDecorationSet=all` behaves the same way.
    assert_cli_success(
        &run_libra_command(&["config", "set", "log.initialDecorationSet", "all"], p),
        "set initialDecorationSet",
    );
    let all_line = decoration(&["log", "-1", "--oneline", "--decorate=short"]);
    assert!(
        all_line.contains("notes/custom"),
        "initialDecorationSet=all must show notes: {all_line}"
    );
}

#[test]
fn log_colour_decorate_slots_match_git_bytes() {
    use super::{assert_cli_success, run_libra_command};

    // Commit C with HEAD -> main, an annotated tag v1 and origin/main, matching
    // the fixture used to probe `git 2.56.0`.
    let work = tempfile::tempdir().expect("work dir");
    let bare = work.path().join("origin");
    std::fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(&run_libra_command(&["init", "--bare"], &bare), "init bare");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init repo");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "v1", "v1"], &repo),
        "tag v1",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", bare.to_str().expect("bare")],
            &repo,
        ),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &repo),
        "push",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], &repo), "fetch");

    let first_line = || {
        let out = run_libra_command(&["log", "-1", "--decorate=short", "--color=always"], &repo);
        assert_cli_success(&out, "log runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        text.lines().next().unwrap_or_default().to_string()
    };
    let expected = |commit_sgr: &str, head: &str, branch: &str, tag: &str, remote: &str| {
        format!(
            "\x1b[{commit_sgr}mcommit {oid}\x1b[m\x1b[{commit_sgr}m (\x1b[m\x1b[{head}mHEAD\x1b[m\x1b[{commit_sgr}m -> \x1b[m\x1b[{branch}mmain\x1b[m\x1b[{commit_sgr}m, \x1b[m\x1b[{tag}mtag: \x1b[m\x1b[{tag}mv1\x1b[m\x1b[{commit_sgr}m, \x1b[m\x1b[{remote}morigin/main\x1b[m\x1b[{commit_sgr}m)\x1b[m"
        )
    };

    // Baseline: Git's default palette.
    assert_eq!(
        first_line(),
        expected("33", "1;36", "1;32", "1;33", "1;31"),
        "default palette"
    );

    let set = |key: &str, value: &str| {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], &repo),
            "config",
        );
    };
    let unset = |key: &str| {
        let _ = run_libra_command(&["config", "unset", key], &repo);
    };

    // AC1: color.decorate.branch=blue.
    set("color.decorate.branch", "blue");
    assert_eq!(
        first_line(),
        expected("33", "1;36", "34", "1;33", "1;31"),
        "AC1"
    );
    unset("color.decorate.branch");

    // AC2: color.decorate.remoteBranch=blue.
    set("color.decorate.remoteBranch", "blue");
    assert_eq!(
        first_line(),
        expected("33", "1;36", "1;32", "1;33", "34"),
        "AC2"
    );
    unset("color.decorate.remoteBranch");

    // AC3: color.decorate.tag=blue (prefix and name are separate segments).
    set("color.decorate.tag", "blue");
    assert_eq!(
        first_line(),
        expected("33", "1;36", "1;32", "34", "1;31"),
        "AC3"
    );
    unset("color.decorate.tag");

    // AC4: color.decorate.HEAD=blue.
    set("color.decorate.HEAD", "blue");
    assert_eq!(
        first_line(),
        expected("33", "34", "1;32", "1;33", "1;31"),
        "AC4"
    );
    unset("color.decorate.HEAD");

    // AC5: color.diff.commit=blue colours the commit line and separators.
    set("color.diff.commit", "blue");
    assert_eq!(
        first_line(),
        expected("34", "1;36", "1;32", "1;33", "1;31"),
        "AC5"
    );
    // AC6: the legacy `diff.color.commit` spelling behaves identically.
    unset("color.diff.commit");
    set("diff.color.commit", "blue");
    assert_eq!(
        first_line(),
        expected("34", "1;36", "1;32", "1;33", "1;31"),
        "AC6"
    );
}

#[test]
fn no_abbrev_issue_958_remaining() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F09: C1; C2/C3 on separate branches; merge commit M with parents
    // C2 and C3; HEAD -> M.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let commit_file = |name: &str, body: &str| {
        std::fs::write(repo.join(name), body).expect("write file");
        assert_cli_success(&run_libra_command(&["add", name], &repo), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", body, "--no-verify"], &repo),
            "commit",
        );
    };
    commit_file("f.txt", "c1");
    assert_cli_success(&run_libra_command(&["branch", "b1"], &repo), "branch b1");
    assert_cli_success(&run_libra_command(&["switch", "b1"], &repo), "switch b1");
    commit_file("g.txt", "c2");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &repo),
        "switch main",
    );
    commit_file("h.txt", "c3");
    assert_cli_success(
        &run_libra_command(&["merge", "b1", "-m", "M", "--no-verify"], &repo),
        "merge",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    // E(args): expand every abbreviated OID field of the plain run to its full
    // 40-character form, leaving all other bytes untouched.
    let expand = |args: &[&str]| {
        let text = out(args);
        let mut expanded = String::new();
        let mut token = String::new();
        let boundary = |ch: char| ch == ' ' || ch == '\n';
        let flush = |token: &mut String, expanded: &mut String| {
            let is_hex = token.len() >= 7
                && token.len() < 40
                && token.chars().all(|ch| ch.is_ascii_hexdigit());
            if is_hex {
                expanded.push_str(out(&["rev-parse", token]).trim());
            } else {
                expanded.push_str(token);
            }
            token.clear();
        };
        for ch in text.chars() {
            if boundary(ch) {
                flush(&mut token, &mut expanded);
                expanded.push(ch);
            } else {
                token.push(ch);
            }
        }
        flush(&mut token, &mut expanded);
        expanded
    };

    // AC1: `--no-abbrev --format=%h` equals `--format=%H`.
    assert_eq!(
        out(&["log", "--no-abbrev", "--format=%h"]),
        out(&["log", "--format=%H"]),
        "AC1"
    );
    // AC2: `--no-abbrev --format=%p` equals the expanded `--format=%p`.
    assert_eq!(
        out(&["log", "--no-abbrev", "--format=%p"]),
        expand(&["log", "--format=%p"]),
        "AC2"
    );
    // AC3: `--no-abbrev --parents --oneline` equals the expanded plain run.
    assert_eq!(
        out(&["log", "--no-abbrev", "--parents", "--oneline"]),
        expand(&["log", "--parents", "--oneline"]),
        "AC3"
    );
    // AC4: `--no-abbrev --children --oneline` equals the expanded plain run.
    assert_eq!(
        out(&["log", "--no-abbrev", "--children", "--oneline"]),
        expand(&["log", "--children", "--oneline"]),
        "AC4"
    );
    // AC5: the later `--no-abbrev` wins over `--abbrev=7`.
    assert_eq!(
        out(&["log", "--abbrev=7", "--no-abbrev", "--format=%h"]),
        out(&["log", "--format=%H"]),
        "AC5"
    );
    // AC6: the later `--abbrev=7` wins over `--no-abbrev`.
    assert_eq!(
        out(&["log", "--no-abbrev", "--abbrev=7", "--format=%h"]),
        out(&["log", "--abbrev=7", "--format=%h"]),
        "AC6"
    );
}

#[test]
fn no_walk_and_tags() {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    // Fixture F10: linear C1 -> C2 -> C3 (HEAD -> main) with distinct commit
    // dates, tagged v1 -> C1, v2 -> C2, rc1 -> C3.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let mut ids = Vec::new();
    for month in ["01", "02", "03"] {
        let body = format!("c{month}");
        std::fs::write(repo.join("f.txt"), &body).expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
        let date = format!("2026-{month}-01 00:00:00 +0000");
        let result = run_libra_command_with_env(
            &["commit", "-m", &body, "--no-verify"],
            &repo,
            &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
        );
        assert_cli_success(&result, "commit");
        let head = run_libra_command(&["rev-parse", "HEAD"], &repo);
        assert_cli_success(&head, "rev-parse HEAD");
        ids.push(String::from_utf8_lossy(&head.stdout).trim().to_string());
    }
    let (c1, c2, c3) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    for (tag, target) in [("v1", &c1), ("v2", &c2), ("rc1", &c3)] {
        assert_cli_success(&run_libra_command(&["tag", tag, target], &repo), "tag");
    }

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: `--no-walk` sorts by commit time (newest first).
    assert_eq!(
        out(&["log", "--no-walk", "--format=%H", &c1, &c3]),
        format!("{c3}\n{c1}\n"),
        "AC1"
    );
    // AC2: `--no-walk=unsorted` keeps the command-line order.
    assert_eq!(
        out(&["log", "--no-walk=unsorted", "--format=%H", &c1, &c3]),
        format!("{c1}\n{c3}\n"),
        "AC2"
    );
    // AC3: `--tags --no-walk` yields every tagged commit exactly once.
    let mut all = out(&["log", "--tags", "--no-walk", "--format=%H"])
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    all.sort();
    let mut expected = vec![c1.clone(), c2.clone(), c3.clone()];
    expected.sort();
    assert_eq!(all, expected, "AC3");
    // AC4: the pattern restricts the tag set.
    let mut matching = out(&["log", "--tags=v*", "--no-walk", "--format=%H"])
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    matching.sort();
    let mut expected_matching = vec![c1.clone(), c2.clone()];
    expected_matching.sort();
    assert_eq!(matching, expected_matching, "AC4");
    // AC5: without `--no-walk` the tags seed a full history walk (Git order:
    // newest commit first).
    assert_eq!(
        out(&["log", "--tags", "--format=%H"]),
        format!("{c3}\n{c2}\n{c1}\n"),
        "AC5"
    );
    // AC6: an unknown mode is rejected with LBR-CLI-002.
    let bad = run_libra_command(&["log", "--no-walk=bogus"], &repo);
    assert!(!bad.status.success(), "AC6 must fail");
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "AC6 stderr: {stderr}");
}

#[test]
fn before_and_after_aliases() {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    // Fixture F11: C1 (2026-01-01), C2 (2026-02-01), C3 (2026-03-01), linear.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let mut ids = Vec::new();
    for month in ["01", "02", "03"] {
        let body = format!("c{month}");
        std::fs::write(repo.join("f.txt"), &body).expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
        let date = format!("2026-{month}-01 00:00:00 +0000");
        let result = run_libra_command_with_env(
            &["commit", "-m", &body, "--no-verify"],
            &repo,
            &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
        );
        assert_cli_success(&result, "commit");
        let head = run_libra_command(&["rev-parse", "HEAD"], &repo);
        assert_cli_success(&head, "rev-parse HEAD");
        ids.push(String::from_utf8_lossy(&head.stdout).trim().to_string());
    }
    let (c1, c2, c3) = (ids[0].clone(), ids[1].clone(), ids[2].clone());

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1/AC2: the aliases behave exactly like `--since`/`--until`.
    assert_eq!(
        out(&["log", "--after=2026-01-15", "--format=%H"]),
        format!("{c3}\n{c2}\n"),
        "AC1"
    );
    assert_eq!(
        out(&["log", "--before=2026-02-15", "--format=%H"]),
        format!("{c2}\n{c1}\n"),
        "AC2"
    );

    // AC3/AC4/AC5: both spellings reject an unparseable date identically.
    let mut stderrs = Vec::new();
    for flag in ["--after=bogus", "--since=bogus"] {
        let result = run_libra_command(&["log", flag], &repo);
        assert!(!result.status.success(), "{flag} must fail");
        assert_eq!(result.status.code(), Some(129), "{flag} exit code (AC4)");
        let stderr = String::from_utf8_lossy(&result.stderr).to_string();
        assert!(stderr.contains("LBR-CLI-002"), "{flag} stderr: {stderr}");
        stderrs.push(stderr);
    }
    assert_eq!(stderrs[0], stderrs[1], "AC5 stderr must match");

    // AC6/AC7: both aliases are documented in `--help`.
    let help = out(&["log", "--help"]);
    assert!(help.contains("--after"), "AC6");
    assert!(help.contains("--before"), "AC7");
}

#[test]
fn diff_reverse_flag_r() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F12: C1 adds a.txt (line1/line2), C2 appends line3.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("a.txt"), "line1\nline2\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("a.txt"), "line1\nline2\nline3\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: the patch body matches `git log -R -p -1` byte for byte (labels
    // swapped, index hashes swapped, `line3` shown as a deletion).
    let patch = out(&["log", "-R", "-p", "-1"]);
    let body = patch
        .split_once("diff --git ")
        .map(|(_, rest)| format!("diff --git {rest}"))
        .expect("patch body");
    assert_eq!(
        body,
        "diff --git b/a.txt a/a.txt\n\
         index 83db48f..c0d0fb4 100644\n\
         --- b/a.txt\n\
         +++ a/a.txt\n\
         @@ -1,3 +1,2 @@\n\
         \x20line1\n\
         \x20line2\n\
         -line3\n",
        "AC1"
    );
    // AC2: `-R` leaves the commit order untouched.
    assert_eq!(
        out(&["log", "-R", "--format=%H"]),
        out(&["log", "--format=%H"]),
        "AC2"
    );
    // AC3: `--reverse` still prints oldest first.
    assert_eq!(
        out(&["log", "--reverse", "--format=%H"]),
        format!("{c1}\n{c2}\n"),
        "AC3"
    );
}

#[test]
fn empty_format_or_pretty_omits_header() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F14: three commits, each touching one file.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    for (index, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
        std::fs::write(repo.join(name), format!("line{index}\n")).expect("write file");
        assert_cli_success(&run_libra_command(&["add", name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }

    let run = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        result.stdout
    };

    // AC1/AC2/AC3: empty formats emit no bytes at all.
    assert!(run(&["log", "--format="]).is_empty(), "AC1");
    assert!(run(&["log", "--pretty="]).is_empty(), "AC2");
    assert!(run(&["log", "--format=tformat:"]).is_empty(), "AC3");
    // AC4: `format:` emits only the separators between the three commits.
    assert_eq!(run(&["log", "--format=format:"]), b"\n\n".to_vec(), "AC4");
    // AC5: `--stat` keeps the diffstat blocks, emits no commit header, and now
    // matches Git's column width and zero-clause omission byte for byte.
    let stat = String::from_utf8_lossy(&run(&["log", "--format=", "--stat"])).to_string();
    assert!(!stat.contains("commit "), "AC5 no commit header: {stat}");
    assert!(!stat.contains("Author:"), "AC5 no author line: {stat}");
    assert_eq!(
        stat,
        " c.txt | 1 +\n 1 file changed, 1 insertion(+)\n b.txt | 1 +\n 1 file changed, 1 insertion(+)\n a.txt | 1 +\n 1 file changed, 1 insertion(+)\n",
        "AC5 diffstat bytes"
    );
}

#[test]
fn output_to_file() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F15: three commits plus the `--output` guard targets.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    for index in 0..3 {
        let name = format!("f{index}.txt");
        std::fs::write(repo.join(&name), format!("line{index}\n")).expect("write file");
        assert_cli_success(&run_libra_command(&["add", &name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }
    let plain = {
        let result = run_libra_command(&["log", "--oneline"], &repo);
        assert_cli_success(&result, "plain log");
        result.stdout
    };
    let stderr_of = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        String::from_utf8_lossy(&result.stderr).to_string()
    };
    // The repository metadata manifest (volatile SQLite files excluded) so
    // AC6 can prove nothing inside `.libra/` changed.
    let manifest = || {
        let storage = repo.join(".libra");
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut stack = vec![storage.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(&storage)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                // Volatile bookkeeping (SQLite, oplog, logs, lock generations)
                // changes on every command and is not output-related state.
                if name.contains("libra.db")
                    || name.contains("oplog")
                    || name.contains("logs")
                    || name.ends_with(".lock")
                {
                    continue;
                }
                let bytes = std::fs::read(&path).unwrap_or_default();
                // A tiny FNV-1a digest is enough for equality checks here.
                let mut hash: u64 = 0xcbf29ce484222325;
                for byte in bytes {
                    hash ^= byte as u64;
                    hash = hash.wrapping_mul(0x100000001b3);
                }
                entries.push((name, format!("{hash:016x}")));
            }
        }
        entries.sort();
        entries
    };

    // AC1/AC2: a brand-new target receives the output, stdout stays empty.
    let out_arg = "out.log";
    let created = run_libra_command(&["log", "--oneline", "--output=out.log"], &repo);
    assert_cli_success(&created, "AC1 run");
    assert!(created.stdout.is_empty(), "AC2 stdout must be empty");
    assert_eq!(
        std::fs::read(repo.join(out_arg)).expect("read out.log"),
        plain,
        "AC1 contents"
    );

    // AC3: a dangling symlink creates its final target.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target.txt", repo.join("S.link")).expect("symlink");
        let linked = run_libra_command(&["log", "--oneline", "--output=S.link"], &repo);
        assert_cli_success(&linked, "AC3 run");
        assert_eq!(
            std::fs::read(repo.join("target.txt")).expect("read target.txt"),
            plain,
            "AC3 contents"
        );
    }

    // AC4/AC5/AC8 (and AC7) reject without touching the repository.
    let before = manifest();
    assert!(
        stderr_of(&["log", "--output=.libra/new-target"]).contains("LBR-IO-002"),
        "AC4"
    );
    std::fs::write(repo.join(".libra/existing-inside.txt"), "keep\n").expect("seed .libra file");
    std::fs::write(repo.join("exists.txt"), "keep\n").expect("seed file");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".libra/existing-inside.txt", repo.join("L.link"))
            .expect("symlink inside");
        std::fs::hard_link(repo.join(".libra/existing-inside.txt"), repo.join("H.link"))
            .expect("hard link");
    }
    let sealed = manifest();
    // `LS-37` opened in-place overwriting of existing targets, so this case
    // moved to `output_overwrite_and_protection`.
    #[cfg(unix)]
    {
        assert!(
            stderr_of(&["log", "--output=L.link"]).contains("LBR-IO-002"),
            "AC6 symlink target inside .libra"
        );
        assert!(
            stderr_of(&["log", "--output=H.link"]).contains("LBR-IO-002"),
            "AC6 hard link to .libra file"
        );
    }
    // The `--json` + `--output` combination moved to `output_json_to_file`
    // (`LS-36`), which supersedes this card's rejection.
    // AC8: an unwritable directory fails instead of truncating anything.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readonly = repo.join("R");
        std::fs::create_dir_all(&readonly).expect("mkdir R");
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555))
            .expect("chmod R");
        assert!(
            stderr_of(&["log", "--output=R/out.log"]).contains("LBR-IO-002"),
            "AC8"
        );
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o755))
            .expect("restore R");
    }
    // AC6: every rejected call left `.libra/` byte-identical (the two files the
    // test itself seeded are the only additions, both outside `.libra/`).
    let after = manifest();
    let added: Vec<&String> = after
        .iter()
        .map(|(name, _)| name)
        .filter(|name| !before.iter().any(|(other, _)| other == *name))
        .collect();
    assert_eq!(added, vec!["existing-inside.txt"], "AC6 additions");
    for (name, hash) in &before {
        let now = after
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, hash)| hash.clone());
        assert_eq!(now.as_ref(), Some(hash), "AC6 {name} unchanged");
    }
    assert!(sealed.iter().any(|(name, _)| name == "existing-inside.txt"));
}

#[test]
fn output_overwrite_and_protection() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F37: three commits, plus the overwrite/protection targets.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    for index in 0..3 {
        let name = format!("f{index}.txt");
        std::fs::write(repo.join(&name), format!("line{index}\n")).expect("write file");
        assert_cli_success(&run_libra_command(&["add", &name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }
    let plain = {
        let result = run_libra_command(&["log", "--oneline"], &repo);
        assert_cli_success(&result, "plain log");
        result.stdout
    };
    let stderr_of = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        String::from_utf8_lossy(&result.stderr).to_string()
    };
    let manifest = || {
        let storage = repo.join(".libra");
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut stack = vec![storage.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path
                    .strip_prefix(&storage)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                if name.contains("libra.db")
                    || name.contains("oplog")
                    || name.contains("logs")
                    || name.ends_with(".lock")
                {
                    continue;
                }
                let bytes = std::fs::read(&path).unwrap_or_default();
                let mut hash: u64 = 0xcbf29ce484222325;
                for byte in bytes {
                    hash ^= byte as u64;
                    hash = hash.wrapping_mul(0x100000001b3);
                }
                entries.push((name, format!("{hash:016x}")));
            }
        }
        entries.sort();
        entries
    };

    // AC1/AC2/AC3: an existing target is truncated in place (same inode and
    // permissions, no stale bytes).
    let existing = repo.join("E.txt");
    std::fs::write(&existing, "old content that must disappear\n").expect("seed E");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o640))
            .expect("chmod E");
    }
    #[cfg(unix)]
    let inode_before = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&existing).expect("stat E").ino()
    };
    let overwritten = run_libra_command(&["log", "--oneline", "--output=E.txt"], &repo);
    assert_cli_success(&overwritten, "AC1 run");
    assert_eq!(
        std::fs::read(&existing).expect("read E"),
        plain,
        "AC1 overwritten contents"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = std::fs::metadata(&existing).expect("stat E");
        assert_eq!(metadata.ino(), inode_before, "AC2 inode preserved");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o640,
            "AC3 mode preserved"
        );
    }

    // AC4/AC5/AC6: repository metadata stays unreachable through any link.
    std::fs::write(repo.join(".libra/inside.txt"), "repository state\n").expect("seed .libra");
    let before = manifest();
    assert!(
        stderr_of(&["log", "--output=.libra/inside.txt"]).contains("LBR-IO-002"),
        "AC4"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".libra/inside.txt", repo.join("L.link")).expect("symlink L");
        std::fs::hard_link(repo.join(".libra/inside.txt"), repo.join("H.link")).expect("hard link");
        assert!(
            stderr_of(&["log", "--output=L.link"]).contains("LBR-IO-002"),
            "AC5"
        );
        assert!(
            stderr_of(&["log", "--output=H.link"]).contains("LBR-IO-002"),
            "AC6"
        );
    }
    // AC7: the rejected calls left `.libra/` byte-identical.
    assert_eq!(manifest(), before, "AC7 manifest unchanged");
    // AC8: a directory target fails closed.
    std::fs::create_dir_all(repo.join("D")).expect("mkdir D");
    assert!(
        stderr_of(&["log", "--output=D"]).contains("LBR-IO-002"),
        "AC8"
    );
}

#[test]
fn output_json_to_file() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F36: three commits plus a fresh JSON output path.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    for index in 0..3 {
        let name = format!("f{index}.txt");
        std::fs::write(repo.join(&name), format!("line{index}\n")).expect("write file");
        assert_cli_success(&run_libra_command(&["add", &name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }
    let plain = {
        let result = run_libra_command(&["--json", "log"], &repo);
        assert_cli_success(&result, "plain json log");
        result.stdout
    };
    // AC1/AC2: the envelope goes to the file, stdout stays empty.
    let redirected = run_libra_command(&["--json", "log", "--output=out.json"], &repo);
    assert_cli_success(&redirected, "AC1 run");
    assert!(redirected.stdout.is_empty(), "AC2 stdout must be empty");
    assert_eq!(
        std::fs::read(repo.join("out.json")).expect("read out.json"),
        plain,
        "AC1 contents"
    );
}

#[test]
fn follow_boolean_flag_single_pathspec() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture F16: C1 adds a.txt, C2 renames it to b.txt, C3 edits b.txt.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let head = || {
        let result = run_libra_command(&["rev-parse", "HEAD"], &repo);
        assert_cli_success(&result, "rev-parse HEAD");
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };
    std::fs::write(repo.join("a.txt"), "1\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = head();
    assert_cli_success(
        &run_libra_command(&["mv", "a.txt", "b.txt"], &repo),
        "mv a -> b",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = head();
    std::fs::write(repo.join("b.txt"), "1\n2\n").expect("edit b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &repo), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo),
        "commit c3",
    );
    let c3 = head();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let expected = format!(
        "{} {}\n{} {}\n{} {}\n",
        &c3[..7],
        "c3",
        &c2[..7],
        "c2",
        &c1[..7],
        "c1"
    );

    // AC1: the pathspec form walks through the rename back to C1.
    assert_eq!(
        out(&["log", "--follow", "--oneline", "--", "b.txt"]),
        expected,
        "AC1"
    );
    // AC2: the bare positional pathspec behaves identically.
    assert_eq!(
        out(&["log", "--follow", "--oneline", "b.txt"]),
        expected,
        "AC2"
    );
    // AC7: the deprecated `--follow=<FILE>` spelling is unchanged.
    assert_eq!(
        out(&["log", "--follow=b.txt", "--oneline"]),
        expected,
        "AC7"
    );

    // AC3/AC4: no pathspec is a usage error with Git's wording.
    for args in [
        vec!["log", "--follow"],
        vec!["log", "--follow", "--", "a.txt", "b.txt"],
    ] {
        let result = run_libra_command(&args, &repo);
        assert!(!result.status.success(), "{args:?} must fail");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("LBR-CLI-002"), "{args:?} code: {stderr}");
        assert!(
            stderr.contains("--follow requires exactly one pathspec"),
            "{args:?} wording: {stderr}"
        );
    }
}

#[test]
fn line_history_emits_range_hunks() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: C1 creates f.txt (30 lines), C2 rewrites line 20 only.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let numbers = (1..=30)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(repo.join("f.txt"), &numbers).expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("f.txt"), numbers.replace("\n20\n", "\ntwenty\n")).expect("edit f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // The range outside the edit sees only the commit that created the file
    // (`-L` also prints that commit's hunk, so only the selected set is pinned).
    let outside = out(&["log", "-L", "1,5:f.txt", "--format=%H"]);
    let outside_commits: Vec<&str> = outside
        .lines()
        .filter(|line| line.len() == 40 && line.chars().all(|c| c.is_ascii_hexdigit()))
        .collect();
    assert_eq!(
        outside_commits,
        vec![c1.as_str()],
        "outside range: {outside}"
    );
    assert!(!outside.contains(&c2), "edit commit excluded: {outside}");

    // The range covering the edit sees the edit and its creation, each with a
    // hunk (the `-L` output is no longer header-only).
    let inside = out(&["log", "-L", "18,22:f.txt"]);
    assert!(inside.contains(&c2), "edit commit present: {inside}");
    assert!(inside.contains(&c1), "creation commit present: {inside}");
    assert!(inside.contains("@@ -"), "hunk header present: {inside}");
    assert!(inside.contains("-20"), "old line shown: {inside}");
    assert!(inside.contains("+twenty"), "new line shown: {inside}");
    // Only the tracked range's hunk is printed for the edit commit.
    // The hunk is narrowed to the tracked range with Git's header counts.
    assert!(
        inside.contains("@@ -18,5 +18,5 @@"),
        "narrowed hunk header: {inside}"
    );
    assert!(inside.contains(" 22"), "range end line kept: {inside}");
}

#[test]
fn line_history_function_name_ranges() {
    use super::{assert_cli_success, run_libra_command};

    // `-L :<funcname>:<file>` resolves the range from the definition and stops
    // at the next definition, so only the edited function's commits match.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let source = "fn alpha() {\n    one();\n}\n\nfn beta() {\n    two();\n}\n";
    std::fs::write(repo.join("f.rs"), source).expect("write f.rs");
    assert_cli_success(&run_libra_command(&["add", "f.rs"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("f.rs"), source.replace("two", "three")).expect("edit f.rs");
    assert_cli_success(&run_libra_command(&["add", "f.rs"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // `:beta:` covers the edited function and its creation.
    let beta = out(&["log", "-L", ":beta:f.rs", "--oneline"]);
    assert!(beta.contains(&c2[..7]), "beta edit commit: {beta}");
    assert!(beta.contains(&c1[..7]), "beta creation commit: {beta}");
    assert!(beta.contains("-    two();"), "beta old line: {beta}");
    assert!(beta.contains("+    three();"), "beta new line: {beta}");
    // `:alpha:` stops before the beta definition, so the edit is excluded.
    let alpha = out(&["log", "-L", ":alpha:f.rs", "--oneline"]);
    assert!(alpha.contains(&c1[..7]), "alpha creation commit: {alpha}");
    assert!(
        !alpha.contains(&c2[..7]),
        "alpha must exclude the edit: {alpha}"
    );
    // The hunk header carries Git's trailing definition context and the
    // creation hunk is narrowed to the resolved function range.
    assert!(
        beta.contains("@@ -5,3 +5,3 @@ fn alpha() {"),
        "beta hunk context: {beta}"
    );
    assert!(
        alpha.contains("@@ -0,0 +1,4 @@"),
        "alpha creation hunk narrowed: {alpha}"
    );
    // An unknown function name is a usage error.
    let missing = run_libra_command(&["log", "-L", ":nope:f.rs"], &repo);
    assert!(!missing.status.success(), "unknown function must fail");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    // Git: `-L parameter 'nope' starting at line 1: no match` (LBR-CLI-003).
    assert!(stderr.contains("LBR-CLI-003"), "stderr code: {stderr}");
    assert!(
        stderr.contains("-L parameter 'nope' starting at line 1: no match"),
        "stderr wording: {stderr}"
    );
}

#[test]
fn line_history_maps_range_through_parents() {
    use super::{assert_cli_success, run_libra_command};

    // An insertion above the tracked function must not hide the earlier
    // commits: the range is mapped back to each parent's line numbers.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let base = "a\nb\nc\nfn alpha() {\n  one();\n}\n\nfn beta() {\n  two();\n}\n";
    std::fs::write(repo.join("f.rs"), base).expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.rs"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    let inserted = base.replace("c\n", "NEW1\nNEW2\nc\n");
    std::fs::write(repo.join("f.rs"), &inserted).expect("write insert");
    assert_cli_success(&run_libra_command(&["add", "f.rs"], &repo), "add insert");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2-insert", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(
        repo.join("f.rs"),
        inserted.replace("  two();", "  three();"),
    )
    .expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.rs"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-edit", "--no-verify"], &repo),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["log", "-L", ":beta:f.rs", "--oneline"], &repo);
    assert_cli_success(&out, "log -L :beta:");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let commits: Vec<&str> = stdout
        .lines()
        .filter(|line| {
            line.len() > 8
                && line.as_bytes().get(7) == Some(&b' ')
                && line[..7].chars().all(|ch| ch.is_ascii_hexdigit())
        })
        .map(|line| &line[..7])
        .collect();
    // Same set as `git log -L :beta:f.rs`: the edit and the file creation, not
    // the unrelated insertion above the function.
    assert_eq!(commits, vec![&c3[..7], &c1[..7]], "commit set: {stdout}");
    assert!(!stdout.contains(&c2[..7]), "insertion excluded: {stdout}");
}

#[test]
fn find_object_filter() {
    use super::{assert_cli_success, run_libra_command};

    // C1 adds x.txt, C2 renames it to y.txt (same blob), C3 edits y.txt.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    let head = || {
        let result = run_libra_command(&["rev-parse", "HEAD"], &repo);
        assert_cli_success(&result, "rev-parse HEAD");
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };
    std::fs::write(repo.join("x.txt"), "hello\n").expect("write x");
    assert_cli_success(&run_libra_command(&["add", "x.txt"], &repo), "add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = head();
    let tree = {
        let result = run_libra_command(&["rev-parse", "HEAD^{tree}"], &repo);
        assert_cli_success(&result, "rev-parse tree");
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };
    let blob = {
        let result = run_libra_command(&["rev-parse", "HEAD:x.txt"], &repo);
        assert_cli_success(&result, "rev-parse blob");
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["mv", "x.txt", "y.txt"], &repo),
        "mv x -> y",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = head();
    std::fs::write(repo.join("y.txt"), "hello\nmore\n").expect("edit y");
    assert_cli_success(&run_libra_command(&["add", "y.txt"], &repo), "add y");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo),
        "commit c3",
    );
    let c3 = head();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: the unchanged blob still matches the rename commit (path move with
    // the same object id).
    let blob_spec = format!("--find-object={blob}");
    let blob_hits = out(&["log", &blob_spec, "--format=%H"]);
    assert_eq!(
        blob_hits,
        format!("{c3}\n{c2}\n{c1}\n"),
        "AC1 blob matches creation, rename and edit"
    );
    // AC2: a tree id matches the commits around it.
    let tree_spec = format!("--find-object={tree}");
    let tree_hits = out(&["log", &tree_spec, "--format=%H"]);
    assert!(tree_hits.contains(&c1), "AC2 tree matches c1: {tree_hits}");
    assert!(
        !tree_hits.contains(&c3),
        "AC2 tree does not match c3: {tree_hits}"
    );
    // AC3: multiple values form a union.
    let union = out(&[
        "log",
        &blob_spec,
        &format!("--find-object={tree}"),
        "--format=%H",
    ]);
    let mut union_lines: Vec<&str> = union.lines().collect();
    let mut expected: Vec<&str> = vec![c1.as_str(), c2.as_str(), c3.as_str()];
    union_lines.sort();
    expected.sort();
    assert_eq!(union_lines, expected, "AC3 union");
    // AC4: an unresolvable object is a target error.
    let bad = run_libra_command(&["log", "--find-object=bogus"], &repo);
    assert!(!bad.status.success(), "AC4 must fail");
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("LBR-CLI-003"), "AC4 code: {stderr}");
}

#[test]
fn line_range_argument_diagnostics() {
    use super::{assert_cli_success, run_libra_command};

    // `-L` refuses the combinations Git refuses, before walking history.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "one\ntwo\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit",
    );

    let run = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        (
            result.status.code(),
            String::from_utf8_lossy(&result.stderr).to_string(),
        )
    };

    // AC1: pathspec plus `-L` fails with Git's exit 128 pathspec diagnostic (LSD-16).
    let (code, stderr) = run(&["log", "-L", "1,1:f.txt", "--", "f.txt"]);
    assert_eq!(code, Some(128), "AC1 exit: {stderr}");
    assert!(stderr.contains("LBR-CLI-002"), "AC1 code: {stderr}");
    assert!(
        stderr.contains("-L<range>:<file> cannot be used with pathspec"),
        "AC1 wording: {stderr}"
    );
    // AC2: `--follow` plus `-L` fails with Git's exit 128 pathspec diagnostic (LSD-17).
    let (code, stderr) = run(&["log", "-L", "1,1:f.txt", "--follow"]);
    assert_eq!(code, Some(128), "AC2 exit: {stderr}");
    assert!(stderr.contains("LBR-CLI-002"), "AC2 code: {stderr}");
    assert!(
        stderr.contains("--follow requires exactly one pathspec"),
        "AC2 wording: {stderr}"
    );
    // AC3: malformed range syntax is a usage error.
    let (code, stderr) = run(&["log", "-L", "foo"]);
    assert_eq!(code, Some(129), "AC3 exit: {stderr}");
    assert!(stderr.contains("LBR-CLI-002"), "AC3 code: {stderr}");
    // AC4: a tracked file that does not exist in the commit tree fails with exit 128 (LSD-16).
    let (code, stderr) = run(&["log", "-L", "1,1:nofile"]);
    assert_eq!(code, Some(128), "AC4 exit: {stderr}");
    assert!(stderr.contains("LBR-CLI-003"), "AC4 code: {stderr}");
    assert!(
        stderr.contains("There is no path nofile in the commit"),
        "AC4 wording: {stderr}"
    );
}

#[test]
fn decorate_replaced_and_env_base() {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    // C1 is replaced by C2; the decoration must show `(replaced)` on C1's own
    // oid, honouring `GIT_REPLACE_REF_BASE`.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("f.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &c1, &c2], &repo),
        "replace c1",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    // AC1: the default `refs/replace/` namespace marks the original commit.
    let default_base = out(&["log", "--oneline", "--decorate=short"]);
    let c1_line = default_base
        .lines()
        .find(|line| line.starts_with(&c1[..7]))
        .unwrap_or_default()
        .to_string();
    assert!(c1_line.contains("(replaced)"), "AC1 marker: {default_base}");
    // AC2: only the custom namespace carries the replacement.
    std::fs::remove_file(repo.join(format!(".libra/refs/replace/{c1}"))).expect("drop replace ref");
    std::fs::create_dir_all(repo.join(".libra/refs/custom-replace")).expect("mkdir custom base");
    std::fs::write(
        repo.join(format!(".libra/refs/custom-replace/{c1}")),
        format!("{c2}\n"),
    )
    .expect("custom replace ref");
    let custom = run_libra_command_with_env(
        &["log", "--oneline", "--decorate=short"],
        &repo,
        &[("GIT_REPLACE_REF_BASE", "refs/custom-replace/")],
    );
    assert_cli_success(&custom, "AC2 run");
    let custom_stdout = String::from_utf8_lossy(&custom.stdout).to_string();
    let custom_line = custom_stdout
        .lines()
        .find(|line| line.starts_with(&c1[..7]))
        .unwrap_or_default()
        .to_string();
    assert!(
        custom_line.contains("(replaced)"),
        "AC2 marker: {custom_stdout}"
    );
}

#[test]
fn tty_output_no_stray_escape_sequences() {
    use super::{assert_cli_success, run_libra_command};

    // Non-TTY output must stay free of carriage returns and erase-line
    // sequences; only a real PTY adds `\r` (the kernel's ONLCR).
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    for index in 0..3 {
        let name = format!("f{index}.txt");
        std::fs::write(repo.join(&name), format!("line{index}\n")).expect("write");
        assert_cli_success(&run_libra_command(&["add", &name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }

    let piped = run_libra_command(&["log", "--no-pager"], &repo);
    assert_cli_success(&piped, "piped log");
    assert!(
        !piped.stdout.contains(&b'\r'),
        "non-TTY output must not contain CR"
    );
    assert!(
        !piped.stdout.windows(3).any(|window| window == b"\x1b[K"),
        "non-TTY output must not contain an erase-line sequence"
    );

    let coloured = run_libra_command(&["log", "--no-pager", "--color=always"], &repo);
    assert_cli_success(&coloured, "coloured log");
    assert!(
        coloured.stdout.windows(2).any(|window| window == b"\x1b["),
        "explicit colour keeps SGR sequences"
    );
    assert!(
        !coloured.stdout.windows(3).any(|window| window == b"\x1b[K"),
        "explicit colour must not add erase-line sequences"
    );

    // AC2: under a real PTY the bytes are the piped bytes plus ONLCR only.
    let piped_pinned = run_libra_command(
        &["log", "--no-pager", "--color=always", "--decorate=short"],
        &repo,
    );
    assert_cli_success(&piped_pinned, "pinned piped log");
    let script_available = std::process::Command::new("script")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if script_available {
        let binary = env!("CARGO_BIN_EXE_libra");
        let pty = std::process::Command::new("script")
            .arg("-qec")
            .arg(format!(
                "{binary} log --no-pager --color=always --decorate=short"
            ))
            .arg("/dev/null")
            .current_dir(&repo)
            .output()
            .expect("run log under a PTY");
        assert_cli_success(&pty, "pty log");
        let mut expected = Vec::new();
        for byte in &piped_pinned.stdout {
            if *byte == b'\n' {
                expected.push(b'\r');
            }
            expected.push(*byte);
        }
        assert_eq!(pty.stdout, expected, "AC2 PTY output differs beyond ONLCR");
        assert!(
            !pty.stdout.windows(3).any(|window| window == b"\x1b[K"),
            "AC2 PTY output must not contain an erase-line sequence"
        );
    }
}

#[test]
fn log_cc_merge_combined_diff() {
    use super::{assert_cli_success, run_libra_command};

    // Conflicting edits on both sides; the merge resolution is what `--cc`
    // must report (dense: only paths that differ from every parent).
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("c.txt"), "base\n").expect("write base c");
    std::fs::write(repo.join("one.txt"), "one\n").expect("write one");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &repo),
        "branch side",
    );
    std::fs::write(repo.join("c.txt"), "side\n").expect("write side c");
    assert_cli_success(&run_libra_command(&["add", "c.txt"], &repo), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side-edit", "--no-verify"], &repo),
        "commit side",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &repo),
        "switch main",
    );
    std::fs::write(repo.join("c.txt"), "main\n").expect("write main c");
    assert_cli_success(&run_libra_command(&["add", "c.txt"], &repo), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-edit", "--no-verify"], &repo),
        "commit main",
    );
    let _ = run_libra_command(&["merge", "side", "-m", "M", "--no-verify"], &repo);
    std::fs::write(repo.join("c.txt"), "resolved\n").expect("resolve");
    assert_cli_success(
        &run_libra_command(&["add", "c.txt"], &repo),
        "add resolution",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "M", "--no-verify"], &repo),
        "commit merge",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    // The multi-region shape (two conflicts in one file) is pinned below with
    // `--cc` LCS alignment; the single-conflict bytes are asserted after AC2.
    // AC2: only the file that differs from every parent is listed.
    let combined = out(&["log", "--cc", "-1"]);
    assert!(
        combined.contains("diff --cc c.txt"),
        "AC2 c.txt: {combined}"
    );
    assert!(
        !combined.contains("diff --cc one.txt"),
        "AC2 one.txt: {combined}"
    );
    assert!(
        !combined.contains("diff --git "),
        "AC2 dense combined headers: {combined}"
    );
    // AC1: the combined hunk matches Git's bytes for this conflict — one
    // column per parent, both parents' replaced lines, then the resolution.
    let expected = concat!(
        "diff --cc c.txt\n",
        "index ba2906d,2299c37..2ab19ae\n",
        "--- a/c.txt\n",
        "+++ b/c.txt\n",
        "@@@ -1,1 -1,1 +1,1 @@@\n",
        "- main\n",
        " -side\n",
        "++resolved\n",
    );
    let combined_diff = combined
        .split_once("diff --cc ")
        .map(|(_, rest)| format!("diff --cc {rest}"))
        .expect("combined diff body");
    assert_eq!(combined_diff, expected, "AC1 dense combined bytes");
    // AC3: a non-merge commit keeps the ordinary patch bytes.
    let non_merge = out(&["log", "--cc", "-1", "HEAD~1"]);
    let plain = out(&["log", "-p", "-1", "HEAD~1"]);
    assert_eq!(non_merge, plain, "AC3 non-merge passthrough");
}

#[test]
fn raw_numstat_dirstat_formats() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: c1 adds a.txt (a/b), c2 appends c.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("a.txt"), "a\nb\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("a.txt"), "a\nb\nc\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: `--raw` prints Git's `:<oldmode> <newmode> <old> <new> <status>\t<path>`.
    let raw = out(&["log", "--raw", "-1"]);
    assert!(
        raw.contains(":100644 100644 422c2b7 de98044 M\ta.txt"),
        "AC1 raw line: {raw}"
    );
    // AC2: `--numstat` prints `<ins>\t<del>\t<path>`.
    let numstat = out(&["log", "--numstat", "-1"]);
    assert!(numstat.contains("1\t0\ta.txt"), "AC2 numstat: {numstat}");
    // AC4/AC5: a later `-s` clears `--raw` / `--numstat`.
    assert_eq!(
        out(&["log", "-1", "--raw", "-s"]),
        out(&["log", "-1", "-s"]),
        "AC4"
    );
    assert_eq!(
        out(&["log", "-1", "--numstat", "-s"]),
        out(&["log", "-1", "-s"]),
        "AC5"
    );
    // AC6: `--no-patch` clears `--dirstat`.
    assert_eq!(
        out(&["log", "-1", "--dirstat", "--no-patch"]),
        out(&["log", "-1", "--no-patch"]),
        "AC6"
    );

    // AC3: `--dirstat` matches Git's directory breakdown.
    let wide = work.path().join("wide");
    std::fs::create_dir_all(&wide).expect("mkdir wide");
    assert_cli_success(&run_libra_command(&["init"], &wide), "init wide");
    run_libra_command(&["config", "set", "user.name", "t"], &wide);
    run_libra_command(&["config", "set", "user.email", "t@t"], &wide);
    let numbers: String = (1..=100).map(|n| format!("{n}\n")).collect();
    std::fs::write(wide.join("a.txt"), &numbers).expect("write wide a");
    std::fs::create_dir_all(wide.join("sub")).expect("mkdir sub");
    std::fs::write(wide.join("sub/b.txt"), &numbers).expect("write wide b");
    assert_cli_success(&run_libra_command(&["add", "."], &wide), "add wide");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &wide),
        "commit wide c1",
    );
    let mut edited: String = (1..=100)
        .map(|n| {
            if n <= 10 {
                "x\n".to_string()
            } else {
                format!("{n}\n")
            }
        })
        .collect();
    std::fs::write(wide.join("a.txt"), &edited).expect("edit wide a");
    edited = (1..=100)
        .map(|n| {
            if n <= 5 {
                "y\n".to_string()
            } else {
                format!("{n}\n")
            }
        })
        .collect();
    std::fs::write(wide.join("sub/b.txt"), &edited).expect("edit wide b");
    assert_cli_success(&run_libra_command(&["add", "."], &wide), "add wide 2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &wide),
        "commit wide c2",
    );
    let dirstat = {
        let result = run_libra_command(&["log", "--dirstat", "-1"], &wide);
        assert_cli_success(&result, "log --dirstat");
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    assert!(dirstat.contains("  32.7% sub/"), "AC3 dirstat: {dirstat}");
}

#[test]
fn diff_ignore_whitespace_passthrough() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: c1 adds f.txt, c2 only changes indentation, c3 makes a real edit.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "a\nb\nc\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "a\n  b\nc\n").expect("write indent");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add indent");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    std::fs::write(repo.join("f.txt"), "a\n  b\nc\nd\n").expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo),
        "commit c3",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let patch_body = |text: &str| match text.split_once("diff --git ") {
        Some((_, rest)) => format!("diff --git {rest}"),
        None => String::new(),
    };

    // AC1: `-w` and `--ignore-all-space` both drop the whitespace-only commit.
    for flag in ["-w", "--ignore-all-space"] {
        let text = out(&["log", "-p", flag, "-1", "HEAD~1"]);
        assert!(
            patch_body(&text).is_empty(),
            "{flag} must omit a whitespace-only diff: {text}"
        );
    }
    // AC2: `-b` and `--ignore-space-change` keep Git's indentation hunk and match
    // the diff engine's own rendering for the same commit.
    let parent = {
        let resolved = run_libra_command(&["rev-parse", "HEAD~2"], &repo);
        assert_cli_success(&resolved, "rev-parse parent");
        String::from_utf8_lossy(&resolved.stdout).trim().to_string()
    };
    let target = {
        let resolved = run_libra_command(&["rev-parse", "HEAD~1"], &repo);
        assert_cli_success(&resolved, "rev-parse target");
        String::from_utf8_lossy(&resolved.stdout).trim().to_string()
    };
    for flag in ["-b", "--ignore-space-change"] {
        let logged = out(&["log", "-p", flag, "-1", "HEAD~1"]);
        let engine = run_libra_command(&["diff", flag, &parent, &target], &repo);
        assert_cli_success(&engine, "diff engine");
        let engine_body = patch_body(&String::from_utf8_lossy(&engine.stdout));
        assert_eq!(
            patch_body(&logged),
            engine_body,
            "{flag} must reuse the diff engine rendering"
        );
        assert!(
            engine_body.contains("@@"),
            "{flag} keeps the indentation hunk"
        );
    }

    // AC3: without the new flags `log -p` output is unchanged (default engine path).
    let default_patch = out(&["log", "-p", "-1", "HEAD~1"]);
    let default_engine = run_libra_command(&["diff", &parent, &target], &repo);
    assert_cli_success(&default_engine, "default diff engine");
    assert_eq!(
        patch_body(&default_patch),
        patch_body(&String::from_utf8_lossy(&default_engine.stdout)),
        "AC3 default rendering unchanged"
    );
}

#[test]
fn diff_prefix_options_passthrough() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: c1 adds a.txt, c2 appends a line.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("a.txt"), "a\nb\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("a.txt"), "a\nb\nc\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1/AC2/AC3: `--no-prefix` drops both sides of the path labels.
    let plain = out(&["log", "-p", "-1", "--no-prefix"]);
    assert!(
        plain.contains("diff --git a.txt a.txt"),
        "AC1 no-prefix header: {plain}"
    );
    assert!(plain.contains("\n--- a.txt\n"), "AC2 old path: {plain}");
    assert!(plain.contains("\n+++ a.txt\n"), "AC3 new path: {plain}");
    // AC4: `--src-prefix=x/` only rewrites the old side.
    let src = out(&["log", "-p", "-1", "--src-prefix=x/"]);
    assert!(src.contains("\n--- x/a.txt\n"), "AC4 src prefix: {src}");
    assert!(
        src.contains("\n+++ b/a.txt\n"),
        "AC4 new side unchanged: {src}"
    );
    // AC5: `--dst-prefix=y/` only rewrites the new side.
    let dst = out(&["log", "-p", "-1", "--dst-prefix=y/"]);
    assert!(dst.contains("\n+++ y/a.txt\n"), "AC5 dst prefix: {dst}");
    assert!(
        dst.contains("\n--- a/a.txt\n"),
        "AC5 old side unchanged: {dst}"
    );
}

#[test]
fn diff_full_index_passthrough() {
    use super::{assert_cli_success, run_libra_command};

    let build = |object_format: Option<&str>| {
        let work = tempfile::tempdir().expect("work dir");
        let repo = work.path().join("r");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        let mut init = vec!["init"];
        if let Some(format) = object_format {
            init.push("--object-format");
            init.push(format);
        }
        assert_cli_success(&run_libra_command(&init, &repo), "init");
        run_libra_command(&["config", "set", "user.name", "t"], &repo);
        run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
        std::fs::write(repo.join("a.txt"), "a\nb\n").expect("write a");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
            "commit c1",
        );
        std::fs::write(repo.join("a.txt"), "a\nb\nc\n").expect("write b");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add b");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
            "commit c2",
        );
        (work, repo)
    };
    let resolve = |repo: &std::path::Path, spec: &str| {
        let result = run_libra_command(&["rev-parse", spec], repo);
        assert_cli_success(&result, spec);
        String::from_utf8_lossy(&result.stdout).trim().to_string()
    };

    // AC1: SHA-1 full 40-character ids on the index line.
    let (_w1, sha1) = build(None);
    let old = resolve(&sha1, "HEAD~1:a.txt");
    let new = resolve(&sha1, "HEAD:a.txt");
    assert_eq!(old.len(), 40, "SHA-1 old id: {old}");
    let logged = run_libra_command(&["log", "-p", "-1", "--full-index"], &sha1);
    assert_cli_success(&logged, "log --full-index");
    let text = String::from_utf8_lossy(&logged.stdout).to_string();
    let index_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("index "))
        .collect();
    assert_eq!(
        index_lines,
        vec![format!("index {old}..{new} 100644").as_str()],
        "AC1 index line: {text}"
    );

    // AC2: SHA-256 repositories use the full 64-character ids.
    let (_w2, sha256) = build(Some("sha256"));
    let old = resolve(&sha256, "HEAD~1:a.txt");
    let new = resolve(&sha256, "HEAD:a.txt");
    assert_eq!(old.len(), 64, "SHA-256 old id: {old}");
    let logged = run_libra_command(&["log", "-p", "-1", "--full-index"], &sha256);
    assert_cli_success(&logged, "log --full-index sha256");
    let text = String::from_utf8_lossy(&logged.stdout).to_string();
    let index_lines: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("index "))
        .collect();
    assert_eq!(
        index_lines,
        vec![format!("index {old}..{new} 100644").as_str()],
        "AC2 index line: {text}"
    );
}

#[test]
fn diff_unified_context_passthrough() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: c1 adds five lines, c2 appends one.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "1\n2\n3\n4\n5\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "1\n2\n3\n4\n5\n6\n").expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let engine = |args: &[&str]| {
        let mut argv = vec!["diff"];
        argv.extend_from_slice(args);
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("diff {argv:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let patch_body = |text: &str| match text.split_once("diff --git ") {
        Some((_, rest)) => format!("diff --git {rest}"),
        None => String::new(),
    };

    // AC1: one line of context matches the engine (and Git's `-U1` fixture).
    let logged = out(&["log", "-p", "-1", "-U1"]);
    let engine_u1 = engine(&["-U1", "HEAD~1", "HEAD"]);
    assert_eq!(patch_body(&logged), patch_body(&engine_u1), "AC1 body");
    // `-U1` keeps exactly one context line around the appended line.
    let body = patch_body(&logged);
    let context_lines = body
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .skip(1)
        .take_while(|line| !line.starts_with("+") && !line.starts_with("-"))
        .filter(|line| line.starts_with(' '))
        .count();
    assert_eq!(context_lines, 1, "AC1 exactly one context line: {body}");

    // AC2: `--unified=0` drops all context.
    let logged = out(&["log", "-p", "-1", "--unified=0"]);
    let engine_u0 = engine(&["--unified=0", "HEAD~1", "HEAD"]);
    assert_eq!(patch_body(&logged), patch_body(&engine_u0), "AC2 body");
    let body = patch_body(&logged);
    let has_context = body
        .lines()
        .skip_while(|line| !line.starts_with("@@"))
        .skip(1)
        .any(|line| line.starts_with(' '));
    assert!(!has_context, "AC2 no context lines: {body}");

    // AC3: a non-numeric value is a usage error.
    let bad = run_libra_command(&["log", "-p", "-1", "-Ux"], &repo);
    assert!(!bad.status.success(), "AC3 must fail");
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "AC3 code: {stderr}");
}

#[test]
fn color_moved_ws_modes_parse_and_clear() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: a move candidate (a line deleted above, re-added below).
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "keep\nmoved\nkeep2\nkeep3\nkeep4\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "keep\nkeep2\nkeep3\nkeep4\nmoved\n").expect("write move");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add move");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let out = |args: &[&str]| {
        let mut argv = vec!["diff", "--color=always", "--color-moved"];
        argv.extend_from_slice(args);
        argv.push("HEAD~1");
        argv.push("HEAD");
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("diff {argv:?}"));
        result.stdout
    };

    // AC1: without the option the output stays the plain coloured diff.
    let plain = out(&[]);
    assert!(!plain.is_empty(), "AC1 coloured diff");
    // AC5: `=no` equals the option-less output byte for byte.
    assert_eq!(out(&["--color-moved-ws=no"]), plain, "AC5 =no");
    // AC6: a later `no` clears earlier modes.
    assert_eq!(
        out(&["--color-moved-ws=ignore-all-space,no"]),
        plain,
        "AC6 trailing no"
    );
    // Unknown mode is a usage error.
    let bad = run_libra_command(&["diff", "--color-moved-ws=bogus", "HEAD~1", "HEAD"], &repo);
    assert!(!bad.status.success(), "unknown mode must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "unknown mode code"
    );
}

#[test]
fn color_moved_ws_allow_indentation_change() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: a 20+-alnum line moves down and gains four spaces of indentation
    // (Git 2.56.0's default `--color-moved` is `zebra`, which requires >= 20 alnum
    // chars per moved block).
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(
        repo.join("f.txt"),
        "keep\nmoved_line_for_indentation_test_0123456789\nkeep2\nkeep3\n",
    )
    .expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(
        repo.join("f.txt"),
        "keep\nkeep2\nkeep3\n    moved_line_for_indentation_test_0123456789\n",
    )
    .expect("write move");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add move");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let out = |args: &[&str]| {
        let mut argv = vec!["diff", "--color=always", "--color-moved"];
        argv.extend_from_slice(args);
        argv.push("HEAD~1");
        argv.push("HEAD");
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("diff {argv:?}"));
        result.stdout
    };

    // AC1: the re-indented block is recognised as a move (bold magenta).
    let plain = out(&[]);
    assert!(
        !plain.windows(5).any(|window| window == b"\x1b[1;3"),
        "AC1 default must not mark the block moved"
    );
    let indented = out(&["--color-moved-ws=allow-indentation-change"]);
    assert!(
        indented.windows(5).any(|window| window == b"\x1b[1;3"),
        "AC1 allow-indentation-change marks the move"
    );

    // AC2: combining with an `ignore-*` mode is rejected.
    let bad = run_libra_command(
        &[
            "diff",
            "--color-moved-ws=allow-indentation-change,ignore-all-space",
            "HEAD~1",
            "HEAD",
        ],
        &repo,
    );
    assert!(!bad.status.success(), "AC2 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "AC2 code"
    );

    // AC3: an earlier `no` clears the ignore mode, so the trailing
    // allow-indentation-change applies alone.
    assert_eq!(
        out(&["--color-moved-ws=ignore-all-space,no,allow-indentation-change"]),
        indented,
        "AC3 no clears earlier modes"
    );
    // AC4: a trailing `no` clears allow-indentation-change.
    assert_eq!(
        out(&["--color-moved-ws=allow-indentation-change,no"]),
        plain,
        "AC4 trailing no"
    );
}

#[test]
fn log_color_moved_reuses_diff_engine() {
    use super::{assert_cli_success, run_libra_command};

    // Fixture: a >=20-alnum line moves from the top to the bottom unchanged
    // so Git 2.56.0's default `zebra` mode colors it as moved.
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(
        repo.join("f.txt"),
        "moved_line_for_zebra_parity_0123456789\nkeep\nkeep2\nkeep3\nkeep4\n",
    )
    .expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(
        repo.join("f.txt"),
        "keep\nkeep2\nkeep3\nkeep4\nmoved_line_for_zebra_parity_0123456789\n",
    )
    .expect("write move");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add move");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let moved_lines = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.contains("\u{1b}[1;35m") || line.contains("\u{1b}[1;36m"))
            .map(str::to_string)
            .collect()
    };
    let log_out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let diff_out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("diff {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: the moved-line colouring matches `libra diff` for the same change.
    let logged = log_out(&["log", "-p", "-1", "--color=always", "--color-moved"]);
    let engine = diff_out(&["diff", "--color=always", "--color-moved", "HEAD~1", "HEAD"]);
    assert!(!moved_lines(&logged).is_empty(), "AC1 moved lines colored");
    assert_eq!(
        moved_lines(&logged),
        moved_lines(&engine),
        "AC1 colouring parity with diff"
    );
    // AC2: a later `--no-color-moved` wins.
    assert_eq!(
        log_out(&[
            "log",
            "-p",
            "-1",
            "--color=always",
            "--color-moved",
            "--no-color-moved"
        ]),
        log_out(&["log", "-p", "-1", "--color=always"]),
        "AC2 last one wins"
    );
    // AC3: the whitespace mode also reaches the engine.
    let logged_ws = log_out(&[
        "log",
        "-p",
        "-1",
        "--color=always",
        "--color-moved",
        "--color-moved-ws=ignore-all-space",
    ]);
    let engine_ws = diff_out(&[
        "diff",
        "--color=always",
        "--color-moved",
        "--color-moved-ws=ignore-all-space",
        "HEAD~1",
        "HEAD",
    ]);
    assert_eq!(
        moved_lines(&logged_ws),
        moved_lines(&engine_ws),
        "AC3 whitespace-mode parity"
    );
    // AC4/AC5: invalid mode values are usage errors.
    for args in [
        ["log", "-p", "-1", "--color-moved=bogus"],
        ["log", "-p", "-1", "--color-moved-ws=bogus"],
    ] {
        let bad = run_libra_command(&args, &repo);
        assert!(!bad.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
            "{args:?} code"
        );
    }
}

#[test]
fn show_patience_and_anchored_reuse_diff_engine() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "aaa\nkeep\nkeep2\nkeep3\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "keep\nkeep2\nkeep3\naaa\n").expect("write move");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add move");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let patch_body = |text: &str| match text.split_once("diff --git ") {
        Some((_, rest)) => format!("diff --git {rest}"),
        None => String::new(),
    };
    let show_out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("show {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let diff_out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("diff {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: `show --patience` patch body equals `diff --patience`.
    let shown = show_out(&["show", "--patience"]);
    let engine = diff_out(&["diff", "--patience", "HEAD~1", "HEAD"]);
    assert_eq!(
        patch_body(&shown),
        patch_body(&engine),
        "AC1 patience parity"
    );
    // AC2: `show --anchored=<text>` patch body equals `diff --anchored=<text>`.
    let shown = show_out(&["show", "--anchored=keep"]);
    let engine = diff_out(&["diff", "--anchored=keep", "HEAD~1", "HEAD"]);
    assert_eq!(
        patch_body(&shown),
        patch_body(&engine),
        "AC2 anchored parity"
    );
}

#[test]
fn word_diff_and_color_words() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "foo_bar baz qux\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "foo_BAR baz QUX\n").expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let patch_body = |args: &[&str]| {
        let mut argv = vec!["log", "-p", "-1"];
        argv.extend_from_slice(args);
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("log {argv:?}"));
        let text = String::from_utf8_lossy(&result.stdout).to_string();
        match text.split_once("@@") {
            Some((_, rest)) => match rest.split_once('\n') {
                Some((_, body)) => body.to_string(),
                None => String::new(),
            },
            None => String::new(),
        }
    };

    // AC1: bare `--word-diff` is `plain`.
    assert_eq!(
        patch_body(&["--word-diff"]),
        "[-foo_bar-]{+foo_BAR+} baz [-qux-]{+QUX+}\n",
        "AC1"
    );
    // AC2: porcelain mode.
    assert_eq!(
        patch_body(&["--word-diff=porcelain"]),
        "-foo_bar\n+foo_BAR\n  baz \n-qux\n+QUX\n~\n",
        "AC2"
    );
    // AC3: `--color-words` colours the changed tokens.
    assert_eq!(
        patch_body(&["--color=always", "--color-words"]),
        "\u{1b}[31mfoo_bar\u{1b}[m\u{1b}[32mfoo_BAR\u{1b}[m baz \u{1b}[31mqux\u{1b}[m\u{1b}[32mQUX\u{1b}[m\n",
        "AC3"
    );
    // AC4: an explicit word regex changes the token boundaries.
    assert_eq!(
        patch_body(&["--word-diff-regex=[A-Za-z]+"]),
        "foo_[-bar-]{+BAR+} baz [-qux-]{+QUX+}\n",
        "AC4"
    );
    // AC5: the regex also applies to `--color-words=<regex>`.
    assert_eq!(
        patch_body(&["--color=always", "--color-words=[A-Za-z]+"]),
        "foo_\u{1b}[31mbar\u{1b}[m\u{1b}[32mBAR\u{1b}[m baz \u{1b}[31mqux\u{1b}[m\u{1b}[32mQUX\u{1b}[m\n",
        "AC5"
    );
    // AC6: `--color-words` wins over `--word-diff=plain`.
    assert_eq!(
        patch_body(&["--color=always", "--color-words", "--word-diff=plain"]),
        patch_body(&["--color=always", "--color-words"]),
        "AC6"
    );
    // AC7/AC8: invalid mode and regex are usage errors.
    for args in [
        vec!["log", "-p", "-1", "--word-diff=bogus"],
        vec!["log", "-p", "-1", "--word-diff-regex=["],
    ] {
        let bad = run_libra_command(&args, &repo);
        assert!(!bad.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
            "{args:?} code"
        );
    }
}

#[test]
fn show_word_diff_and_color_words() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("f.txt"), "foo_bar baz qux\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "foo_BAR baz QUX\n").expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let body = |args: &[&str]| {
        let mut argv = vec!["show", "HEAD"];
        argv.extend_from_slice(args);
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("show {argv:?}"));
        let text = String::from_utf8_lossy(&result.stdout).to_string();
        match text.split_once("@@") {
            Some((_, rest)) => match rest.split_once('\n') {
                Some((_, body)) => body.to_string(),
                None => String::new(),
            },
            None => String::new(),
        }
    };

    // AC1: bare `--word-diff` is `plain`.
    assert_eq!(
        body(&["--word-diff"]),
        "[-foo_bar-]{+foo_BAR+} baz [-qux-]{+QUX+}\n",
        "AC1"
    );
    // AC2: porcelain.
    assert_eq!(
        body(&["--word-diff=porcelain"]),
        "-foo_bar\n+foo_BAR\n  baz \n-qux\n+QUX\n~\n",
        "AC2"
    );
    // AC3: colour-words.
    assert_eq!(
        body(&["--color=always", "--color-words"]),
        "\u{1b}[31mfoo_bar\u{1b}[m\u{1b}[32mfoo_BAR\u{1b}[m baz \u{1b}[31mqux\u{1b}[m\u{1b}[32mQUX\u{1b}[m\n",
        "AC3"
    );
    // AC4: explicit regex.
    assert_eq!(
        body(&["--word-diff-regex=[A-Za-z]+"]),
        "foo_[-bar-]{+BAR+} baz [-qux-]{+QUX+}\n",
        "AC4"
    );
    // AC5: regex colour-words.
    assert_eq!(
        body(&["--color=always", "--color-words=[A-Za-z]+"]),
        "foo_\u{1b}[31mbar\u{1b}[m\u{1b}[32mBAR\u{1b}[m baz \u{1b}[31mqux\u{1b}[m\u{1b}[32mQUX\u{1b}[m\n",
        "AC5"
    );
    // AC6: `--color-words` wins over `--word-diff=plain`.
    assert_eq!(
        body(&["--color=always", "--color-words", "--word-diff=plain"]),
        body(&["--color=always", "--color-words"]),
        "AC6"
    );
    // AC7: invalid mode rejected.
    let bad = run_libra_command(&["show", "HEAD", "--word-diff=bogus"], &repo);
    assert!(!bad.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "AC7 code"
    );
}

#[test]
fn show_color_moved_composes_with_word_diff() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(
        repo.join("f.txt"),
        "moved_line_for_show_word_diff_0123456789\nkeep\nkeep2\nkeep3\nkeep4\n",
    )
    .expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(
        repo.join("f.txt"),
        "keep\nkeep2\nkeep3\nkeep4\nmoved_line_for_show_word_diff_0123456789\n",
    )
    .expect("write move");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add move");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let section = |text: &str| -> String {
        match text.find("diff --git") {
            Some(index) => text[index..].to_string(),
            None => String::new(),
        }
    };
    let show_out = |args: &[&str]| {
        let mut argv = vec!["show", "HEAD"];
        argv.extend_from_slice(args);
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("show {argv:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let diff_out = |args: &[&str]| {
        let mut argv = vec!["diff"];
        argv.extend_from_slice(args);
        argv.push("HEAD~1");
        argv.push("HEAD");
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("diff {argv:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1/AC2: the combination is accepted and matches `libra diff` byte for byte.
    let combined = show_out(&["--color=always", "--color-moved", "--word-diff"]);
    let engine = diff_out(&["--color=always", "--color-moved", "--word-diff"]);
    assert_eq!(
        section(&combined),
        section(&engine),
        "AC2 color-moved + word-diff parity"
    );
    // AC3: color-moved alone matches the engine.
    assert_eq!(
        section(&show_out(&["--color=always", "--color-moved"])),
        section(&diff_out(&["--color=always", "--color-moved"])),
        "AC3 color-moved parity"
    );
    // AC4: a later `--no-color-moved` wins.
    assert_eq!(
        show_out(&["--color=always", "--color-moved", "--no-color-moved"]),
        show_out(&["--color=always"]),
        "AC4 last one wins"
    );
    // AC5: whitespace mode reaches the engine.
    assert_eq!(
        section(&show_out(&[
            "--color=always",
            "--color-moved",
            "--color-moved-ws=ignore-all-space",
        ])),
        section(&diff_out(&[
            "--color=always",
            "--color-moved",
            "--color-moved-ws=ignore-all-space",
        ])),
        "AC5 moved-ws parity"
    );
}

#[test]
fn show_textconv_and_no_textconv() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    // A textconv driver rewrites `abc` to `XYZ` for `*.txt`.
    std::fs::write(repo.join(".gitattributes"), "*.txt diff=myconv\n").expect("write attributes");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes"], &repo),
        "add attributes",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.myconv.textconv", "sed s/abc/XYZ/g"],
            &repo,
        ),
        "config textconv",
    );
    std::fs::write(repo.join("f.txt"), "abc\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("f.txt"), "abc\nabc\n").expect("write edit");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    let section = |text: &str| -> String {
        match text.find("@@") {
            Some(index) => text[index..].to_string(),
            None => String::new(),
        }
    };
    let show_out = |args: &[&str]| {
        let mut argv = vec!["show"];
        argv.extend_from_slice(args);
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("show {argv:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };
    let diff_out = |args: &[&str]| {
        let mut argv = vec!["diff"];
        argv.extend_from_slice(args);
        argv.push("HEAD~1");
        argv.push("HEAD");
        let result = run_libra_command(&argv, &repo);
        assert_cli_success(&result, &format!("diff {argv:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: `--textconv` matches `libra diff --textconv`.
    let converted = show_out(&["--textconv"]);
    assert_eq!(
        section(&converted),
        section(&diff_out(&["--textconv"])),
        "AC1 textconv parity"
    );
    // AC2: textconv is on by default.
    assert_eq!(converted, show_out(&[]), "AC2 default enables textconv");
    // AC3: `--no-textconv` matches `libra diff --no-textconv`.
    let raw = show_out(&["--no-textconv"]);
    assert_eq!(
        section(&raw),
        section(&diff_out(&["--no-textconv"])),
        "AC3 no-textconv parity"
    );
    // AC4/AC5: the filter actually ran (and only when enabled).
    assert!(converted.contains("XYZ"), "AC4 filter output: {converted}");
    assert!(raw.contains("abc"), "AC5 raw content: {raw}");
    assert!(
        !raw.contains("XYZ"),
        "AC5 --no-textconv must not run the filter: {raw}"
    );
}

#[test]
fn log_diff_filter_selects_commits() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("a.txt"), "a\n").expect("write a");
    std::fs::write(repo.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("a.txt"), "a\na2\n").expect("write a2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    std::fs::write(repo.join("c.txt"), "c\n").expect("write c");
    assert_cli_success(&run_libra_command(&["add", "c.txt"], &repo), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    let out = |args: &[&str]| {
        let result = run_libra_command(args, &repo);
        assert_cli_success(&result, &format!("log {args:?}"));
        String::from_utf8_lossy(&result.stdout).to_string()
    };

    // AC1: only commits introducing files survive `--diff-filter=A`.
    assert_eq!(
        out(&["log", "--diff-filter=A", "--format=%H"]),
        format!("{c3}\n{c1}\n"),
        "AC1 added-only commit set"
    );
    // AC2: `--name-status` lists only the matching records.
    assert_eq!(
        out(&["log", "--diff-filter=A", "--name-status", "--format=%H"]),
        format!("{c3}\n\nA\tc.txt\n{c1}\n\nA\ta.txt\nA\tb.txt\n"),
        "AC2 name-status records"
    );
    // AC3: a lowercase letter excludes that status.
    assert_eq!(
        out(&["log", "--diff-filter=a", "--format=%H"]),
        format!("{c2}\n"),
        "AC3 exclusion set"
    );
    // AC4: an unknown filter letter is a usage error.
    let bad = run_libra_command(&["log", "--diff-filter=Q"], &repo);
    assert!(!bad.status.success(), "AC4 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "AC4 code"
    );
}

#[test]
fn show_diff_filter_selects_files() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);
    std::fs::write(repo.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    std::fs::write(repo.join("a.txt"), "a\na2\n").expect("write a2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    // AC1: only the matching status letter is listed.
    let shown = run_libra_command(&["show", "--diff-filter=M", "--name-status", &c2], &repo);
    assert_cli_success(&shown, "name-status");
    let text = String::from_utf8_lossy(&shown.stdout).to_string();
    assert!(text.contains("M\ta.txt"), "AC1 record: {text}");
    // AC2: the patch lists exactly the matching file.
    let patched = run_libra_command(&["show", "--diff-filter=M", &c2], &repo);
    assert_cli_success(&patched, "patch");
    let patch_text = String::from_utf8_lossy(&patched.stdout).to_string();
    let diffs: Vec<&str> = patch_text
        .lines()
        .filter(|line| line.contains("diff --git"))
        .collect();
    assert_eq!(diffs.len(), 1, "AC2 file count: {patch_text}");
    assert!(patch_text.contains("a/a.txt"), "AC2 file: {patch_text}");
    // AC3: a filter that matches nothing prints nothing at all.
    let none = run_libra_command(&["show", "--diff-filter=A", &c2], &repo);
    assert_cli_success(&none, "filtered show");
    assert!(none.stdout.is_empty(), "AC3 empty output");
    // AC4: unknown filter letters are rejected.
    let bad = run_libra_command(&["show", "--diff-filter=Q", &c2], &repo);
    assert!(!bad.status.success(), "AC4 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "AC4 code"
    );
}

// ---------------------------------------------------------------------------
// I979-01 (#979): `--pretty=format:` separator vs `tformat:` terminator
// ---------------------------------------------------------------------------

fn setup_i979_log_repo(subjects: &[&str]) -> tempfile::TempDir {
    use super::{
        assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command,
    };

    let repo = tempfile::tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    for (idx, subject) in subjects.iter().enumerate() {
        let name = if idx == 0 {
            "f".to_string()
        } else {
            format!("f{idx}")
        };
        std::fs::write(repo.path().join(&name), format!("line{idx}\n")).expect("write file");
        assert_cli_success(&run_libra_command(&["add", &name], repo.path()), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", subject, "--no-verify"], repo.path()),
            "commit",
        );
    }
    repo
}

#[test]
fn format_multi_commit_separator_is_one_newline() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let out = run_libra_command(&["log", "--pretty=format:%s"], repo.path());
    assert_cli_success(&out, "log --pretty=format:%s");
    assert_eq!(out.stdout, b"two\none");
}

#[test]
fn tformat_multi_commit_terminates_each() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let out = run_libra_command(&["log", "--pretty=tformat:%s"], repo.path());
    assert_cli_success(&out, "log --pretty=tformat:%s");
    assert_eq!(out.stdout, b"two\none\n");
}

#[test]
fn medium_output_unchanged_by_terminator_work() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(&["log", "--color=never", "--pretty=medium"], repo.path());
    assert_cli_success(&out, "log --pretty=medium");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("commit "), "{text}");
    assert!(text.contains("\nAuthor: "), "{text}");
    assert!(text.contains("\nDate:   "), "{text}");
    assert!(text.ends_with("\n\n    only subject\n"), "{text}");
}

#[test]
fn format_alias_matches_pretty_format() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let via_format = run_libra_command(&["log", "--format=format:%s"], repo.path());
    let via_pretty = run_libra_command(&["log", "--pretty=format:%s"], repo.path());
    assert_cli_success(&via_format, "log --format=format:%s");
    assert_cli_success(&via_pretty, "log --pretty=format:%s");
    assert_eq!(via_format.stdout, via_pretty.stdout);
}

#[test]
fn format_name_only_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &[
            "log",
            "-1",
            "--color=never",
            "--pretty=format:%s",
            "--name-only",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "log --pretty=format:%s --name-only");
    assert_eq!(out.stdout, b"only subject\n\nf\n");
}

#[test]
fn tformat_name_only_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &[
            "log",
            "-1",
            "--color=never",
            "--pretty=tformat:%s",
            "--name-only",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "log --pretty=tformat:%s --name-only");
    assert_eq!(out.stdout, b"only subject\n\nf\n");
}

#[test]
fn format_stat_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &["log", "-1", "--color=never", "--pretty=format:%s", "--stat"],
        repo.path(),
    );
    assert_cli_success(&out, "log --pretty=format:%s --stat");
    assert_eq!(
        out.stdout,
        b"only subject\n f | 1 +\n 1 file changed, 1 insertion(+)\n"
    );
}

#[test]
fn tformat_stat_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &[
            "log",
            "-1",
            "--color=never",
            "--pretty=tformat:%s",
            "--stat",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "log --pretty=tformat:%s --stat");
    assert_eq!(
        out.stdout,
        b"only subject\n f | 1 +\n 1 file changed, 1 insertion(+)\n"
    );
}

#[test]
fn format_null_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(&["log", "-1", "--pretty=format:%s", "--null"], repo.path());
    assert_cli_success(&out, "log --pretty=format:%s --null");
    assert_eq!(out.stdout, b"only subject\0");
}

#[test]
fn tformat_null_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(&["log", "-1", "--pretty=tformat:%s", "--null"], repo.path());
    assert_cli_success(&out, "log --pretty=tformat:%s --null");
    assert_eq!(out.stdout, b"only subject\n\0");
}

#[test]
fn format_notes_does_not_append_block() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    assert_cli_success(
        &run_libra_command(
            &["notes", "add", "-m", "attached note", "HEAD"],
            repo.path(),
        ),
        "notes add",
    );
    let out = run_libra_command(&["log", "-1", "--pretty=format:%s", "--notes"], repo.path());
    assert_cli_success(&out, "log --pretty=format:%s --notes");
    assert_eq!(out.stdout, b"only subject");
}

#[test]
fn format_graph_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &["log", "--color=never", "--graph", "--pretty=format:%s"],
        repo.path(),
    );
    assert_cli_success(&out, "log --graph --pretty=format:%s");
    assert_eq!(out.stdout, b"* only subject\n");
}

#[test]
fn tformat_graph_exact_bytes() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["only subject"]);
    let out = run_libra_command(
        &["log", "--color=never", "--graph", "--pretty=tformat:%s"],
        repo.path(),
    );
    assert_cli_success(&out, "log --graph --pretty=tformat:%s");
    assert_eq!(out.stdout, b"* only subject\n");
}

#[test]
fn format_multi_commit_last_has_no_newline() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let out = run_libra_command(&["log", "--pretty=format:%s"], repo.path());
    assert_cli_success(&out, "log --pretty=format:%s");
    assert_ne!(
        out.stdout.last().copied(),
        Some(b'\n'),
        "AC31: last record must not end with newline"
    );
    assert_eq!(out.stdout, b"two\none");
}

#[test]
fn format_alias_has_no_trailing_newline() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let out = run_libra_command(&["log", "--format=format:%s"], repo.path());
    assert_cli_success(&out, "log --format=format:%s");
    assert_ne!(out.stdout.last().copied(), Some(b'\n'));
    assert_eq!(out.stdout, b"two\none");
}

#[test]
fn pretty_format_has_no_trailing_newline() {
    use super::{assert_cli_success, run_libra_command};

    let repo = setup_i979_log_repo(&["one", "two"]);
    let out = run_libra_command(&["log", "--pretty=format:%s"], repo.path());
    assert_cli_success(&out, "log --pretty=format:%s");
    assert_ne!(out.stdout.last().copied(), Some(b'\n'));
    assert_eq!(out.stdout, b"two\none");
}

// ===========================================================================
// Issue #1040 I1040-01: `log -g` / `--walk-reflogs` newest-first reflog walk
// ===========================================================================

fn i1040_setup_two_commit_repo() -> tempfile::TempDir {
    use super::{assert_cli_success, init_repo_via_cli, run_libra_command};

    let repo = tempfile::tempdir().expect("create i1040 repo");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Reflog Committer"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "reflog@example.com"], p),
        "config user.email",
    );
    std::fs::write(p.join("a.txt"), "first\n").expect("write first");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add first");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first", "--no-verify"], p),
        "commit first",
    );
    std::fs::write(p.join("a.txt"), "second\n").expect("write second");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add second");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    repo
}

fn i1040_reflog_summaries(repo: &std::path::Path, ref_arg: Option<&str>) -> Vec<String> {
    use super::{assert_cli_success, run_libra_command};

    let mut argv = vec!["reflog"];
    if let Some(r) = ref_arg {
        argv.push(r);
    }
    let out = run_libra_command(&argv, repo);
    assert_cli_success(&out, &format!("libra {argv:?}"));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            // `libra reflog` lines have format: `<oid> <ref>@{<n>}: <action>: <message>`
            line.split_once("}: ")
                .map(|(_, rest)| rest.to_string())
                .unwrap_or_else(|| panic!("unexpected reflog line format: {line}"))
        })
        .collect()
}

#[test]
fn log_issue1040_reflog_subject_newest() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let summaries = i1040_reflog_summaries(repo.path(), None);
    let out = run_libra_command(&["log", "-g", "--format=%gs", "-1"], repo.path());
    assert_cli_success(&out, "log -g --format=%gs -1");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'),
        summaries[0]
    );
}

#[test]
fn log_issue1040_reflog_order() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let summaries = i1040_reflog_summaries(repo.path(), None);
    assert!(summaries.len() >= 2, "expected at least 2 reflog entries");
    let out = run_libra_command(&["log", "-g", "--format=%gs", "-2"], repo.path());
    assert_cli_success(&out, "log -g --format=%gs -2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let out_lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(out_lines.len(), 2, "expected 2 lines, got: {out_lines:?}");
    assert_eq!(out_lines[0], summaries[0]);
    assert_eq!(out_lines[1], summaries[1]);
    assert_ne!(out_lines[0], out_lines[1]);
}

#[test]
fn log_issue1040_reflog_branch_selector() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "-c", "B"], p), "switch -c B");
    std::fs::write(p.join("b.txt"), "branch-b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "on-branch-B", "--no-verify"], p),
        "commit on B",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    let b_summaries = i1040_reflog_summaries(p, Some("refs/heads/B"));
    assert!(!b_summaries.is_empty(), "refs/heads/B must have reflog");
    let out = run_libra_command(&["log", "-g", "--format=%gs", "-1", "B"], p);
    assert_cli_success(&out, "log -g --format=%gs -1 B");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'),
        b_summaries[0]
    );
}

#[test]
fn log_walk_reflogs_omits_zero_new_oid_deletions_without_renumbering() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let p = repo.path();
    let head_output = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head_output, "rev-parse HEAD");
    let head = String::from_utf8(head_output.stdout)
        .expect("HEAD object id is UTF-8")
        .trim()
        .to_owned();

    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/recreated", &head], p),
        "create tag",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "-d", "refs/tags/recreated"], p),
        "delete tag",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/recreated", &head], p),
        "recreate tag",
    );

    let out = run_libra_command(&["log", "-g", "refs/tags/recreated"], p);
    assert_cli_success(&out, "log -g with a hidden deletion row");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let commits = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("commit "))
        .collect::<Vec<_>>();
    assert_eq!(commits, vec![head.as_str(), head.as_str()]);
    let selectors = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("Reflog: "))
        .map(|line| line.split(" (").next().unwrap_or(line))
        .collect::<Vec<_>>();
    assert_eq!(
        selectors,
        vec!["refs/tags/recreated@{0}", "refs/tags/recreated@{2}"]
    );
}

#[test]
fn log_issue1040_reflog_header_line() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "-1"], repo.path());
    assert_cli_success(&out, "log -g -1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines.len() >= 2 && lines[0].starts_with("commit "),
        "unexpected log -g output:\n{stdout}"
    );
    assert!(
        lines[1].starts_with("Reflog: HEAD@{0} ("),
        "expected Reflog header right after commit line, got:\n{stdout}"
    );
}

#[test]
fn log_issue1040_reflog_message_line() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let summaries = i1040_reflog_summaries(repo.path(), None);
    let out = run_libra_command(&["log", "-g", "-1"], repo.path());
    assert_cli_success(&out, "log -g -1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 3, "unexpected log -g output:\n{stdout}");
    assert_eq!(lines[2], format!("Reflog message: {}", summaries[0]));
}

#[test]
fn log_issue1040_reflog_committer_identity() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let p = repo.path();
    std::fs::write(p.join("a.txt"), "third-diff-author\n").expect("write third");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add third");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "third",
                "--author",
                "Different Author <author@example.com>",
                "--no-verify",
            ],
            p,
        ),
        "commit with distinct author",
    );

    let out = run_libra_command(&["log", "-g", "-1"], p);
    assert_cli_success(&out, "log -g -1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let reflog_line = stdout
        .lines()
        .nth(1)
        .unwrap_or_else(|| panic!("missing Reflog line in:\n{stdout}"));
    assert_eq!(
        reflog_line, "Reflog: HEAD@{0} (Reflog Committer <reflog@example.com>)",
        "Reflog header must carry reflog committer identity, not commit author"
    );
}

#[test]
fn log_issue1040_reflog_same_timestamp_id_order() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let p = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Insert two reflog entries with the exact same timestamp via GitStore
    // (works identically on both SQLite and Redb backends without cwd mutation).
    let storage = p.join(".libra");
    let same_ts = 1_900_000_000_i64;
    let oid_clone = head_oid.clone();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    rt.block_on(async move {
        let store = libra::storage::runtime::open_git_store_read_write(&storage)
            .await
            .expect("open git_store");
        let key = libra::storage::RefKey::LocalBranch {
            name: "main".to_string(),
        };
        let current = store
            .get_ref(&key)
            .await
            .expect("get main ref")
            .expect("main ref exists");
        let older_entry = libra::storage::ReflogWrite {
            ref_name: "HEAD".to_string(),
            old_oid: oid_clone.clone(),
            new_oid: oid_clone.clone(),
            timestamp: same_ts,
            committer_name: "Reflog Committer".to_string(),
            committer_email: "reflog@example.com".to_string(),
            action: "commit".to_string(),
            message: "same-ts-smaller-id".to_string(),
            worktree_id: None,
        };
        let newer_entry = libra::storage::ReflogWrite {
            ref_name: "HEAD".to_string(),
            old_oid: oid_clone.clone(),
            new_oid: oid_clone,
            timestamp: same_ts,
            committer_name: "Reflog Committer".to_string(),
            committer_email: "reflog@example.com".to_string(),
            action: "commit".to_string(),
            message: "same-ts-larger-id".to_string(),
            worktree_id: None,
        };
        store
            .update_ref_cas(
                &key,
                Some(&current),
                Some(&current),
                &[older_entry, newer_entry],
            )
            .await
            .expect("append same-timestamp reflog entries");
    });

    let out = run_libra_command(&["log", "-g", "--format=%gs", "-2"], p);
    assert_cli_success(&out, "log -g --format=%gs -2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec!["commit: same-ts-larger-id", "commit: same-ts-smaller-id"],
        "larger id must precede smaller id when timestamps match"
    );
}

#[test]
fn log_issue1040_reflog_unsupported_guard() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let p = repo.path();
    let guarded: &[&[&str]] = &[
        &["log", "-g", "--graph"],
        &["log", "-g", "--reverse"],
        &["log", "-g", "HEAD~1..HEAD"],
        &["--json", "log", "-g"],
        &["--machine", "log", "-g"],
        &["log", "-g", "--oneline"],
    ];

    for argv in guarded {
        let out = run_libra_command(argv, p);
        assert!(
            !out.status.success(),
            "expected non-zero exit for guarded {argv:?}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            out.stdout.is_empty(),
            "expected empty stdout for guarded {argv:?}, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn log_issue1040_reflog_zero_count_emits_empty() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "-n", "0"], repo.path());
    assert_cli_success(&out, "log -g -n 0");
    assert!(
        out.stdout.is_empty(),
        "log -g -n 0 must emit empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

// ===========================================================================
// Issue #1040 I1040-04: `log -g` 128-class mutual exclusions
// ===========================================================================

#[test]
fn log_issue1040_reflog_graph_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "--graph"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn log_issue1040_reflog_graph_stderr() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "--graph"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("options '--graph' and '--walk-reflogs' cannot be used together"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn log_issue1040_reflog_reverse_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "--reverse"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn log_issue1040_reflog_reverse_stderr() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "--reverse"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("options '--reverse' and '--walk-reflogs' cannot be used together"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn log_issue1040_reflog_range_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "HEAD~1..HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn log_issue1040_reflog_range_stderr() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "HEAD~1..HEAD"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot combine --walk-reflogs with history-limiting options"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn log_issue1040_reflog_range_symmetric_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "HEAD~1...HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn log_issue1040_reflog_range_negative_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "^HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

// ===========================================================================
// Issue #1040 I1040-05: `log -g` rejects --oneline, --json, and --machine
// ===========================================================================

#[test]
fn log_issue1040_reflog_oneline_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["log", "-g", "--oneline"], repo.path());
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn log_issue1040_reflog_json_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--json", "log", "-g"], repo.path());
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn log_issue1040_reflog_json_stderr() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--json", "log", "-g"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--walk-reflogs is not supported with --json"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn log_issue1040_reflog_json_stdout() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--json", "log", "-g"], repo.path());
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn log_issue1040_reflog_machine_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--machine", "log", "-g"], repo.path());
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn log_issue1040_reflog_machine_stderr() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--machine", "log", "-g"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--walk-reflogs is not supported with --machine"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn log_issue1040_reflog_machine_stdout() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--machine", "log", "-g"], repo.path());
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn log_issue1040_reflog_json_graph_exit() {
    use super::run_libra_command;

    let repo = i1040_setup_two_commit_repo();
    let out = run_libra_command(&["--json", "log", "-g", "--graph"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

// ===========================================================================
// Issue #1040 I1040-02: `--graph` Git layout & t6016 full history
// ===========================================================================

fn i1040_commit_at(
    repo: &std::path::Path,
    file: &str,
    content: &str,
    message: &str,
    epoch_secs: u64,
    tag_name: Option<&str>,
) {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    std::fs::write(repo.join(file), content).expect("write commit file");
    assert_cli_success(&run_libra_command(&["add", file], repo), "add file");
    let ts = format!("{epoch_secs} +0000");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", message, "--no-verify"],
            repo,
            &[("GIT_AUTHOR_DATE", &ts), ("GIT_COMMITTER_DATE", &ts)],
        ),
        &format!("commit {message}"),
    );
    if let Some(tag) = tag_name {
        assert_cli_success(&run_libra_command(&["tag", tag], repo), "tag commit");
    }
}

fn i1040_init_repo_with_branch(initial_branch: &str) -> tempfile::TempDir {
    use super::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("create i1040 graph repo");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", initial_branch], p),
        "init initial branch",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Graph Tester"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "graph@example.com"], p),
        "config user.email",
    );
    repo
}

fn i1040_setup_t6016_repo() -> tempfile::TempDir {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let repo = i1040_init_repo_with_branch("A");
    let p = repo.path();
    let base: u64 = 1_700_000_000;

    // 3 commits on branch A
    i1040_commit_at(p, "foo.txt", "A1\n", "A1", base + 60, Some("A1"));
    i1040_commit_at(p, "bar.txt", "A2\n", "A2", base + 120, Some("A2"));
    i1040_commit_at(p, "bar.txt", "A3\n", "A3", base + 180, Some("A3"));

    // 2 commits on branch B, started from A1
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "B", "A1"], p),
        "checkout B",
    );
    i1040_commit_at(p, "foo.txt", "B1\n", "B1", base + 240, Some("B1"));
    i1040_commit_at(p, "abc.txt", "B2\n", "B2", base + 300, Some("B2"));

    // 2 commits on branch C, started from A2
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "C", "A2"], p),
        "checkout C",
    );
    i1040_commit_at(p, "xyz.txt", "C1\n", "C1", base + 360, Some("C1"));
    i1040_commit_at(p, "xyz.txt", "C2\n", "C2", base + 420, Some("C2"));

    // Octopus merge B and C into branch A
    assert_cli_success(&run_libra_command(&["checkout", "A"], p), "checkout A");
    let ts_a4 = format!("{} +0000", base + 480);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "B", "C", "-m", "A4", "--no-verify"],
            p,
            &[("GIT_AUTHOR_DATE", &ts_a4), ("GIT_COMMITTER_DATE", &ts_a4)],
        ),
        "octopus merge A4",
    );
    assert_cli_success(&run_libra_command(&["tag", "A4"], p), "tag A4");

    i1040_commit_at(p, "bar.txt", "A5\n", "A5", base + 540, Some("A5"));

    // More commits on C, then merge -s ours C into A
    assert_cli_success(
        &run_libra_command(&["checkout", "C"], p),
        "checkout C again",
    );
    i1040_commit_at(p, "foo.txt", "C3\n", "C3", base + 600, Some("C3"));
    i1040_commit_at(p, "bar.txt", "C4\n", "C4", base + 660, Some("C4"));
    assert_cli_success(
        &run_libra_command(&["checkout", "A"], p),
        "checkout A again",
    );
    let ts_a6 = format!("{} +0000", base + 720);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "-s", "ours", "C", "-m", "A6", "--no-verify"],
            p,
            &[("GIT_AUTHOR_DATE", &ts_a6), ("GIT_COMMITTER_DATE", &ts_a6)],
        ),
        "merge -s ours A6",
    );
    assert_cli_success(&run_libra_command(&["tag", "A6"], p), "tag A6");

    i1040_commit_at(p, "bar.txt", "A7\n", "A7", base + 780, Some("A7"));
    repo
}

#[test]
fn log_issue1040_graph_t6016_all() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_t6016_repo();
    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], repo.path());
    assert_cli_success(&out, "log --graph --format=%s --all");
    let actual: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    let expected: Vec<&str> = vec![
        "* A7", "*   A6", "|\\", "| * C4", "| * C3", "* | A5", "| |", "|  \\", "*-. | A4",
        "|\\ \\|", "| | * C2", "| | * C1", "| * | B2", "| * | B1", "* | | A3", "| |/", "|/|",
        "* | A2", "|/", "* A1",
    ];
    assert_eq!(actual, expected);
}

#[test]
fn log_issue1040_graph_linear() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    let base: u64 = 1_700_000_000;
    i1040_commit_at(p, "a.txt", "1\n", "one", base + 60, None);
    i1040_commit_at(p, "a.txt", "2\n", "two", base + 120, None);
    i1040_commit_at(p, "a.txt", "3\n", "three", base + 180, None);

    let out = run_libra_command(&["log", "--graph", "--format=%s"], p);
    assert_cli_success(&out, "log --graph --format=%s linear");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["* three", "* two", "* one"]);
}

fn i1040_setup_two_parent_merge_repo() -> tempfile::TempDir {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    let base: u64 = 1_700_000_000;
    i1040_commit_at(p, "base.txt", "base\n", "base", base + 60, None);
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], p),
        "checkout side",
    );
    i1040_commit_at(
        p,
        "side.txt",
        "side\n",
        "side1\n\nside body",
        base + 120,
        None,
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    i1040_commit_at(
        p,
        "main.txt",
        "main\n",
        "main1\n\nmain body",
        base + 180,
        None,
    );
    let ts_merge = format!("{} +0000", base + 240);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "--no-ff", "side", "-m", "merge2", "--no-verify"],
            p,
            &[
                ("GIT_AUTHOR_DATE", &ts_merge),
                ("GIT_COMMITTER_DATE", &ts_merge),
            ],
        ),
        "merge side",
    );
    repo
}

#[test]
fn log_issue1040_graph_merge_commit_row() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_parent_merge_repo();
    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], repo.path());
    assert_cli_success(&out, "log --graph merge commit row");
    let first_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    assert!(
        first_line.starts_with("*   "),
        "two-parent merge row must start with '*   ', got: {first_line:?}"
    );
}

#[test]
fn log_issue1040_graph_merge_post_row() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_parent_merge_repo();
    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], repo.path());
    assert_cli_success(&out, "log --graph merge post row");
    let second_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .unwrap_or("")
        .trim_end()
        .to_string();
    assert_eq!(second_line, "|\\");
}

#[test]
fn log_issue1040_graph_octopus_row() {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    let base: u64 = 1_700_000_000;
    i1040_commit_at(p, "base.txt", "base\n", "base", base + 60, None);
    assert_cli_success(&run_libra_command(&["checkout", "-b", "b1"], p), "b1");
    i1040_commit_at(p, "b1.txt", "1\n", "b1", base + 120, None);
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    assert_cli_success(&run_libra_command(&["checkout", "-b", "b2"], p), "b2");
    i1040_commit_at(p, "b2.txt", "2\n", "b2", base + 180, None);
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main2");
    i1040_commit_at(p, "m.txt", "m\n", "m1", base + 240, None);
    let ts = format!("{} +0000", base + 300);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "--no-ff", "b1", "b2", "-m", "octo", "--no-verify"],
            p,
            &[("GIT_AUTHOR_DATE", &ts), ("GIT_COMMITTER_DATE", &ts)],
        ),
        "octopus merge",
    );

    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], p);
    assert_cli_success(&out, "log --graph octopus");
    let first_line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    assert!(
        first_line.starts_with("*-."),
        "octopus merge row must start with '*-.', got: {first_line:?}"
    );
}

#[test]
fn log_issue1040_graph_body_padding() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_two_parent_merge_repo();
    let out = run_libra_command(&["log", "--graph", "--format=%s%n%b", "--all"], repo.path());
    assert_cli_success(&out, "log --graph --format=%s%n%b");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let body_line = stdout
        .lines()
        .find(|line| line.contains("side body"))
        .unwrap_or_else(|| panic!("missing side body line in output:\n{stdout}"));
    assert!(
        body_line.starts_with("| "),
        "parallel-column body line must start with '| ', got: {body_line:?}\nfull output:\n{stdout}"
    );
}

#[test]
fn log_issue1040_graph_render_prefix() {
    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            commit::Commit,
            signature::{Signature, SignatureType},
        },
    };
    use libra::command::log::GraphState;

    let tree_id = ObjectHash::from_bytes(&[1u8; 20]).expect("valid tree hash");
    let author = Signature::new(
        SignatureType::Author,
        "Graph Tester".to_string(),
        "graph@example.com".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Graph Tester".to_string(),
        "graph@example.com".to_string(),
    );
    let parent = Commit::new(author.clone(), committer.clone(), tree_id, vec![], "parent");
    let child = Commit::new(author, committer, tree_id, vec![parent.id], "child");

    let mut state = GraphState::new();
    let rendered = state.render(&child);
    assert!(
        rendered.prefix.starts_with("* "),
        "GraphState::render prefix on linear history must start with '* ', got: {:?}",
        rendered.prefix
    );
}

#[test]
fn log_issue1040_graph_parent_after_child() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    // Parent timestamp is strictly LATER than child timestamp.
    i1040_commit_at(
        p,
        "a.txt",
        "parent\n",
        "parent-newer-ts",
        1_700_010_000,
        None,
    );
    i1040_commit_at(p, "a.txt", "child\n", "child-older-ts", 1_700_000_000, None);

    let out = run_libra_command(&["log", "--graph", "--format=%s"], p);
    assert_cli_success(&out, "log --graph parent after child");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["* child-older-ts", "* parent-newer-ts"]);
}

/// I1040-07 shared fixture: Root -> A1 -> A2 (on `main`) and Root -> B1 -> B2
/// (on `side`), with interleaved committer dates (`A1 < B1 < B2 < A2 < M`),
/// then `main` merges `side` to form `M`. Date order is `M, A2, B2, B1, A1, Root`,
/// whereas topological (`--graph`) order is `M, B2, B1, A2, A1, Root`.
fn i1040_setup_interleaved_merge_repo() -> tempfile::TempDir {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    let base: u64 = 1_700_000_000;

    i1040_commit_at(p, "root.txt", "root\n", "Root", base + 60, Some("Root"));
    i1040_commit_at(p, "a.txt", "a1\n", "A1", base + 120, Some("A1"));

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", "Root"], p),
        "checkout side from Root",
    );
    i1040_commit_at(p, "b.txt", "b1\n", "B1", base + 180, Some("B1"));
    i1040_commit_at(p, "b.txt", "b2\n", "B2", base + 240, Some("B2"));

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    i1040_commit_at(p, "a.txt", "a2\n", "A2", base + 300, Some("A2"));

    let ts_merge = format!("{} +0000", base + 360);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "--no-ff", "side", "-m", "M", "--no-verify"],
            p,
            &[
                ("GIT_AUTHOR_DATE", &ts_merge),
                ("GIT_COMMITTER_DATE", &ts_merge),
            ],
        ),
        "merge side into main as M",
    );
    assert_cli_success(&run_libra_command(&["tag", "M"], p), "tag M");
    repo
}

/// Extract commit subjects from `log --graph --format=%s` output (skipping
/// pure connector rows that carry no `*` commit marker).
fn i1040_extract_graph_subjects(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| {
            let star = line.find('*')?;
            let after_star = &line[star + 1..];
            // Skip octopus edge marker `-.` if any, then take trimmed subject.
            let subject = after_star
                .trim_start_matches([' ', '-', '.', '|', '/', '\\'])
                .trim();
            (!subject.is_empty()).then(|| subject.to_string())
        })
        .collect()
}

#[test]
fn log_issue1040_graph_interleaved_dates() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_interleaved_merge_repo();
    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], repo.path());
    assert_cli_success(&out, "log --graph --format=%s --all interleaved");
    let subjects = i1040_extract_graph_subjects(&out.stdout);
    assert_eq!(subjects, vec!["M", "B2", "B1", "A2", "A1", "Root"]);
}

#[test]
fn log_issue1040_graph_multi_tip_lifo() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_interleaved_merge_repo();
    let p = repo.path();

    let out_ab = run_libra_command(&["log", "--graph", "--format=%s", "A2", "B2"], p);
    assert_cli_success(&out_ab, "log --graph A2 B2");
    let subjects_ab = i1040_extract_graph_subjects(&out_ab.stdout);
    assert_eq!(subjects_ab.first().map(String::as_str), Some("B2"));

    let out_ba = run_libra_command(&["log", "--graph", "--format=%s", "B2", "A2"], p);
    assert_cli_success(&out_ba, "log --graph B2 A2");
    let subjects_ba = i1040_extract_graph_subjects(&out_ba.stdout);
    assert_eq!(subjects_ba.first().map(String::as_str), Some("A2"));
}

#[test]
fn log_issue1040_graph_skip() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_interleaved_merge_repo();
    let out = run_libra_command(
        &["log", "--graph", "--format=%s", "--skip", "1", "--all"],
        repo.path(),
    );
    assert_cli_success(&out, "log --graph --skip 1 --all");
    let subjects = i1040_extract_graph_subjects(&out.stdout);
    assert_eq!(subjects.first().map(String::as_str), Some("B2"));
}

#[test]
fn log_issue1040_graph_limit() {
    use super::{assert_cli_success, run_libra_command};

    let repo = i1040_setup_interleaved_merge_repo();
    let out = run_libra_command(
        &["log", "--graph", "--format=%s", "-n", "2", "--all"],
        repo.path(),
    );
    assert_cli_success(&out, "log --graph -n 2 --all");
    let subjects = i1040_extract_graph_subjects(&out.stdout);
    assert_eq!(subjects, vec!["M", "B2"]);
}

/// DIFF-11 (V3 / AC3–AC4; #913): `libra show HEAD` and `libra log -p -1` emit
/// Git-compatible hunk-header function context (`@@ -4,3 +4,6 @@ C`).
#[test]
fn log_p_and_show_emit_hunk_function_context() {
    use std::process::Command;

    use super::{
        assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command,
    };

    let extract_hunk_lines = |output: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(output)
            .lines()
            .filter(|line| line.starts_with("@@ "))
            .map(str::to_string)
            .collect()
    };

    let libra_repo = tempfile::tempdir().expect("libra F11 tempdir");
    let lp = libra_repo.path();
    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    std::fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write libra C1");
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C1", "--no-verify"], lp),
        "libra commit C1",
    );
    std::fs::write(lp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write libra C2");
    assert_cli_success(&run_libra_command(&["add", "file"], lp), "libra add C2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C2", "--no-verify"], lp),
        "libra commit C2",
    );

    let git_repo = tempfile::tempdir().expect("git F11 tempdir");
    let gp = git_repo.path();
    let run_git = |args: &[&str]| -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(gp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    assert!(run_git(&["config", "user.name", "T"]).status.success());
    assert!(run_git(&["config", "user.email", "t@e"]).status.success());
    std::fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\n").expect("write git C1");
    assert!(run_git(&["add", "file"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "C1"]).status.success());
    std::fs::write(gp.join("file"), "A\nB\nC\nD\nE\nF\nG\nH\nI\n").expect("write git C2");
    assert!(run_git(&["add", "file"]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "C2"]).status.success());

    // AC3: `libra show HEAD`
    let g_show = run_git(&["show", "HEAD"]);
    assert!(g_show.status.success(), "git show HEAD");
    let l_show = run_libra_command(&["show", "HEAD"], lp);
    assert_cli_success(&l_show, "DIFF-11 AC3 libra show HEAD");
    let l_show_hunks = extract_hunk_lines(&l_show.stdout);
    let g_show_hunks = extract_hunk_lines(&g_show.stdout);
    assert_eq!(l_show_hunks, vec!["@@ -4,3 +4,6 @@ C".to_string()]);
    assert_eq!(
        l_show_hunks, g_show_hunks,
        "DIFF-11 AC3 show HEAD hunk header must match Git"
    );

    // AC4: `libra log -p -1`
    let g_log = run_git(&["log", "-p", "-1"]);
    assert!(g_log.status.success(), "git log -p -1");
    let l_log = run_libra_command(&["log", "-p", "-1"], lp);
    assert_cli_success(&l_log, "DIFF-11 AC4 libra log -p -1");
    let l_log_hunks = extract_hunk_lines(&l_log.stdout);
    let g_log_hunks = extract_hunk_lines(&g_log.stdout);
    assert_eq!(l_log_hunks, vec!["@@ -4,3 +4,6 @@ C".to_string()]);
    assert_eq!(
        l_log_hunks, g_log_hunks,
        "DIFF-11 AC4 log -p -1 hunk header must match Git"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 (CO-05): Root `-c` compatibility with `log` dual clap parse
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn cfg05_patch_then_no_patch() {
    let repo = lo_f1_repo();
    let baseline = run_libra_command(
        &["log", "-n", "1", "--format=%s", "-p", "--no-patch"],
        repo.path(),
    );
    assert_cli_success(&baseline, "baseline log -p --no-patch");

    let output = run_libra_command(
        &[
            "-c",
            "test.order=1",
            "log",
            "-n",
            "1",
            "--format=%s",
            "-p",
            "--no-patch",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "root -c + log -p --no-patch");
    assert_eq!(output.stdout, baseline.stdout);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "fourth");
    assert!(
        !stdout.contains("diff --git") && !stdout.contains("@@"),
        "trailing --no-patch must clear earlier -p: {stdout}"
    );
}

#[test]
fn cfg05_no_patch_then_patch() {
    let repo = lo_f1_repo();
    let baseline = run_libra_command(&["log", "-n", "1", "--format=%s", "-s", "-p"], repo.path());
    assert_cli_success(&baseline, "baseline log -s -p");

    let output = run_libra_command(
        &[
            "-ctest.order=1",
            "log",
            "-n",
            "1",
            "--format=%s",
            "-s",
            "-p",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "joined root -c + log -s -p");
    assert_eq!(output.stdout, baseline.stdout);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("fourth\n"),
        "expected commit subject first, got: {stdout}"
    );
    assert!(
        stdout.contains("diff --git") && stdout.contains("@@"),
        "trailing -p after -s must render patch: {stdout}"
    );
}

#[test]
fn cfg05_override_log_conflict() {
    let repo = lo_f1_repo();
    let output = run_libra_command(
        &[
            "-c",
            "test.order=1",
            "log",
            "-n",
            "1",
            "--format=%s",
            "-s",
            "--name-only",
        ],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(129));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("fatal: {LO01_REFUSAL_MESSAGE}");
    assert_eq!(
        stderr.lines().next(),
        Some(expected.as_str()),
        "expected original log conflict message rather than secondary parse error: {stderr}"
    );
    assert_eq!(stderr.lines().nth(1), Some("Error-Code: LBR-CLI-002"));
    assert!(
        !stderr.contains("failed to recover log option order"),
        "must not fail secondary clap parse: {stderr}"
    );
}

// ============================================================================
// LSD-12 (#956 / TC-1731, TC-1732): --do-walk and --no-tags last-one-wins
// ============================================================================

#[test]
fn log_do_walk_and_no_tags_precedence_tc1731_tc1732() {
    use std::process::Command;

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir libra repo");
    std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
    std::fs::create_dir_all(&home).expect("mkdir home");

    assert_cli_success(&run_libra_command(&["init"], &repo), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "a@a"], &repo),
        "user.email",
    );

    let git = |args: &[&str], ts: &str| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .env("GIT_AUTHOR_DATE", ts)
            .env("GIT_COMMITTER_DATE", ts);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    git(&["init", "-q", "-b", "main"], "1700000000 +0000");

    let mut libra_ids = Vec::new();
    let mut git_ids = Vec::new();
    for (idx, ts) in ["1700000000 +0000", "1700001000 +0000", "1700002000 +0000"]
        .iter()
        .enumerate()
    {
        let msg = format!("c{}", idx + 1);
        std::fs::write(repo.join("f.txt"), format!("{msg}\n")).expect("write libra f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "libra add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", &msg, "--no-verify"],
                &repo,
                &[("GIT_AUTHOR_DATE", ts), ("GIT_COMMITTER_DATE", ts)],
            ),
            "libra commit",
        );
        let head = run_libra_command(&["rev-parse", "HEAD"], &repo);
        assert_cli_success(&head, "libra rev-parse HEAD");
        libra_ids.push(String::from_utf8_lossy(&head.stdout).trim().to_string());

        std::fs::write(git_repo.join("f.txt"), format!("{msg}\n")).expect("write git f");
        git(&["add", "f.txt"], ts);
        git(&["commit", "-q", "-m", &msg], ts);
        let ghead = git(&["rev-parse", "HEAD"], ts);
        git_ids.push(String::from_utf8_lossy(&ghead.stdout).trim().to_string());
    }
    let (c1, c2, c3) = (
        libra_ids[0].clone(),
        libra_ids[1].clone(),
        libra_ids[2].clone(),
    );

    // Nested annotated tag chain: tag2 -> tag1 -> c1, plus lightweight v2 -> c2.
    assert_cli_success(
        &run_libra_command_with_env(
            &["tag", "-a", "tag1", &c1, "-m", "t1"],
            &repo,
            &[
                ("GIT_AUTHOR_DATE", "1700003000 +0000"),
                ("GIT_COMMITTER_DATE", "1700003000 +0000"),
            ],
        ),
        "libra tag1",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["tag", "-a", "tag2", "tag1", "-m", "t2"],
            &repo,
            &[
                ("GIT_AUTHOR_DATE", "1700004000 +0000"),
                ("GIT_COMMITTER_DATE", "1700004000 +0000"),
            ],
        ),
        "libra tag2",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v2", &c2], &repo),
        "libra tag v2",
    );

    git(
        &["tag", "-a", "-m", "t1", "tag1", &git_ids[0]],
        "1700003000 +0000",
    );
    git(
        &["tag", "-a", "-m", "t2", "tag2", "tag1"],
        "1700004000 +0000",
    );
    git(&["tag", "v2", &git_ids[1]], "1700004000 +0000");

    let run_out = |args: &[&str]| {
        let out = run_libra_command(args, &repo);
        assert_cli_success(&out, &format!("libra {args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: --no-walk --do-walk walks full ancestry; --do-walk --no-walk restricts to named commit.
    assert_eq!(
        run_out(&["log", "--no-walk", "--do-walk", "--format=%s"]),
        String::from_utf8_lossy(
            &git(
                &["log", "--no-walk", "--do-walk", "--format=%s"],
                "1700004000 +0000"
            )
            .stdout
        ),
        "AC1 --no-walk --do-walk must match Git"
    );
    assert_eq!(
        run_out(&["log", "--do-walk", "--no-walk", "--format=%s"]),
        String::from_utf8_lossy(
            &git(
                &["log", "--do-walk", "--no-walk", "--format=%s"],
                "1700004000 +0000"
            )
            .stdout
        ),
        "AC1 --do-walk --no-walk must match Git"
    );
    assert_eq!(
        run_out(&[
            "log",
            "--no-walk=unsorted",
            "--no-walk=sorted",
            "--format=%H",
            &c1,
            &c3
        ]),
        format!("{c3}\n{c1}\n"),
        "AC1 repeated --no-walk last-one-wins (sorted)"
    );
    assert_eq!(
        run_out(&[
            "log",
            "--no-walk=sorted",
            "--no-walk=unsorted",
            "--format=%H",
            &c1,
            &c3
        ]),
        format!("{c1}\n{c3}\n"),
        "AC1 repeated --no-walk last-one-wins (unsorted)"
    );

    // AC2: --tags --no-tags falls back to HEAD; --no-tags --tags=<glob> re-enables tags.
    assert_eq!(
        run_out(&["log", "--tags", "--no-tags", "--format=%s"]),
        "c3\nc2\nc1\n",
        "AC2 --tags --no-tags falls back to HEAD"
    );
    assert_eq!(
        run_out(&["log", "--no-walk", "--tags", "--no-tags", "--format=%s"]),
        "c3\n",
        "AC2 --no-walk --tags --no-tags restricts to HEAD only"
    );
    assert_eq!(
        run_out(&["log", "--no-walk", "--no-tags", "--tags=v*", "--format=%s"]),
        "c2\n",
        "AC2 --no-tags --tags=v* re-enables matching tags"
    );

    // AC3: JSON output honors --no-walk/--do-walk and --tags/--no-tags.
    let json_walk = run_libra_command(&["--json", "log", "--no-walk", "--do-walk"], &repo);
    assert_cli_success(&json_walk, "json --no-walk --do-walk");
    let json_val: serde_json::Value =
        serde_json::from_slice(&json_walk.stdout).expect("parse json");
    assert_eq!(
        json_val["data"]["commits"].as_array().map(Vec::len),
        Some(3),
        "AC3 json --no-walk --do-walk walks full ancestry"
    );

    let json_no_tags = run_libra_command(
        &["--json", "log", "--no-walk", "--tags", "--no-tags"],
        &repo,
    );
    assert_cli_success(&json_no_tags, "json --no-walk --tags --no-tags");
    let json_no_tags_val: serde_json::Value =
        serde_json::from_slice(&json_no_tags.stdout).expect("parse json");
    assert_eq!(
        json_no_tags_val["data"]["commits"].as_array().map(Vec::len),
        Some(1),
        "AC3 json --no-walk --tags --no-tags returns HEAD only"
    );

    // AC3: nested annotated tag chain with --no-walk --tags --pretty='%H %d' --decorate=full.
    let libra_nested = run_out(&[
        "log",
        "--no-walk",
        "--tags",
        "--pretty=%H %d",
        "--decorate=full",
    ]);
    let git_nested = String::from_utf8_lossy(
        &git(
            &[
                "log",
                "--no-walk",
                "--tags",
                "--pretty=%H %d",
                "--decorate=full",
            ],
            "1700004000 +0000",
        )
        .stdout,
    )
    .to_string();
    // Normalize object IDs to logical labels so hashes compare cleanly.
    let normalize = |text: &str, ids: &[String]| {
        text.replace(&ids[0], "<C1>")
            .replace(&ids[1], "<C2>")
            .replace(&ids[2], "<C3>")
    };
    assert_eq!(
        normalize(&libra_nested, &libra_ids),
        normalize(&git_nested, &git_ids),
        "AC3 nested annotated tag chain --no-walk --tags --pretty='%H %d' --decorate=full must match Git"
    );
}

// ============================================================================
// LSD-13 (#957 / TC-1733): full Git human/relative date branches for %ah/%ch/--date=human
// ============================================================================

#[test]
fn log_pretty_date_placeholders_and_human_date_tc1733() {
    use std::process::Command;

    use chrono::Timelike;

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir libra repo");
    std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
    std::fs::create_dir_all(&home).expect("mkdir home");

    // Pick a TZ whose local wall clock is safely between 04:00 and 22:59 so
    // same-day offsets (-13m, -2h, +120s) never straddle local midnight.
    let now_utc = chrono::Utc::now();
    let tz_env = if (4..=22).contains(&now_utc.hour()) {
        "UTC"
    } else {
        "CST-8"
    };
    let now = now_utc.timestamp();

    assert_cli_success(&run_libra_command(&["init"], &repo), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "a@a"], &repo),
        "user.email",
    );

    let run_git = |args: &[&str], author_date: &str, committer_date: &str| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("TZ", tz_env)
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .env("GIT_AUTHOR_DATE", author_date)
            .env("GIT_COMMITTER_DATE", committer_date);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    run_git(
        &["init", "-q", "-b", "main"],
        "1700000000 +0000",
        "1700000000 +0000",
    );

    // Timestamps spaced cleanly away from rounding thresholds:
    // 1. Multi-year old with single-digit day & non-UTC offset
    // 2. Same year, outside 5-day window (6 days ago if day-of-year >= 10, else +6 days)
    // 3. Recent 2 days ago in non-UTC offset (-0500)
    // 4. Recent 2 hours ago (110m -> "2 hours ago", 20m margin to next threshold)
    // 5. Recent 13 minutes ago (760s sampled right before the commit -> "13 minutes ago", ~49s margin)
    // 6. Future same-day (+120s sampled right before the commit -> "in the future")
    let local_tz = if tz_env == "UTC" { "+0000" } else { "+0800" };
    let same_year_other_day = if chrono::Datelike::ordinal(&now_utc) >= 10 {
        now - 6 * 86_400
    } else {
        now + 6 * 86_400
    };
    let mut cases = vec![
        (
            "old-year",
            "1599134400 +0200".to_string(),
            "1700000000 -0330".to_string(),
        ),
        (
            "same-year-far",
            format!("{same_year_other_day} {local_tz}"),
            format!("{same_year_other_day} +0500"),
        ),
        (
            "two-days-diff-tz",
            format!("{} -0500", now - 2 * 86_400),
            format!("{} {local_tz}", now - 2 * 86_400),
        ),
        (
            "two-hours-ago",
            format!("{} {local_tz}", now - 110 * 60),
            format!("{} {local_tz}", now - 110 * 60),
        ),
    ];

    let commit_pair = |label: &str, author_date: &str, committer_date: &str| {
        std::fs::write(repo.join("f.txt"), format!("{label}\n")).expect("write libra f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "libra add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", label, "--no-verify"],
                &repo,
                &[
                    ("TZ", tz_env),
                    ("GIT_AUTHOR_DATE", author_date),
                    ("GIT_COMMITTER_DATE", committer_date),
                ],
            ),
            "libra commit",
        );

        std::fs::write(git_repo.join("f.txt"), format!("{label}\n")).expect("write git f");
        run_git(&["add", "f.txt"], author_date, committer_date);
        run_git(&["commit", "-q", "-m", label], author_date, committer_date);
    };

    for (label, author_date, committer_date) in &cases {
        commit_pair(label, author_date, committer_date);
    }
    // Sample wall clock after earlier commits so slow CI subprocess startup does
    // not push "13 minutes ago" (threshold 810s) to "14 minutes ago".
    let now_recent = chrono::Utc::now().timestamp();
    cases.push((
        "thirteen-min-ago",
        format!("{} {local_tz}", now_recent - 13 * 60 + 20),
        format!("{} {local_tz}", now_recent - 13 * 60 + 20),
    ));
    cases.push((
        "future-same-day",
        format!("{} {local_tz}", now_recent + 120),
        format!("{} {local_tz}", now_recent + 120),
    ));
    for (label, author_date, committer_date) in &cases[4..] {
        commit_pair(label, author_date, committer_date);
    }

    let libra_log = |args: &[&str]| {
        let out = run_libra_command_with_env(args, &repo, &[("TZ", tz_env)]);
        assert_cli_success(&out, &format!("libra {args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1 & AC2: fixed placeholders %as/%cs/%ai/%ci/%ah/%ch ignore --date=raw and match Git byte-for-byte.
    let fixed_fmt = "--format=%s|%as|%cs|%ai|%ci|%ah|%ch";
    let libra_fixed = libra_log(&["log", "--date=raw", fixed_fmt]);
    let git_fixed = run_git(
        &["log", "--date=raw", fixed_fmt],
        "1700000000 +0000",
        "1700000000 +0000",
    );
    assert_eq!(
        libra_fixed, git_fixed,
        "AC1/AC2 fixed date tokens under --date=raw must match Git"
    );
    assert!(
        libra_fixed.contains("thirteen-min-ago|") && libra_fixed.contains("|13 minutes ago|"),
        "expected relative '13 minutes ago' branch in %ah/%ch: {libra_fixed}"
    );
    assert!(
        libra_fixed.contains("two-hours-ago|") && libra_fixed.contains("|2 hours ago|"),
        "expected relative '2 hours ago' branch in %ah/%ch: {libra_fixed}"
    );
    assert!(
        libra_fixed.contains("future-same-day|") && libra_fixed.contains("|in the future|"),
        "expected 'in the future' branch in %ah/%ch: {libra_fixed}"
    );
    assert!(
        libra_fixed.contains("Sep 3 2020"),
        "expected unpadded single-digit day 'Sep 3 2020': {libra_fixed}"
    );

    // AC2: %ad/%cd honor --date=short|iso|human and match Git byte-for-byte.
    for mode in ["short", "iso", "human"] {
        let date_flag = format!("--date={mode}");
        let libra_out = libra_log(&["log", &date_flag, "--format=%s|%ad|%cd"]);
        let git_out = run_git(
            &["log", &date_flag, "--format=%s|%ad|%cd"],
            "1700000000 +0000",
            "1700000000 +0000",
        );
        assert_eq!(
            libra_out, git_out,
            "AC2 %ad/%cd with {date_flag} must match Git"
        );
    }

    // AC2: --pretty=reference matches tformat:%h (%s, %as) (t4205#106).
    let ref_out = libra_log(&["log", "--pretty=reference"]);
    let tfmt_out = libra_log(&["log", "--pretty=tformat:%h (%s, %as)"]);
    assert_eq!(ref_out, tfmt_out, "AC2 --pretty=reference parity");
}

// ============================================================================
// LSD-17 (#962 / TC-1737): --follow/--no-follow last-one-wins & exit-128
// ============================================================================

#[test]
fn log_follow_no_follow_last_wins_and_exit_128_tc1737() {
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "t"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], &repo),
        "user.email",
    );

    std::fs::write(repo.join("a.c"), "int main() {\n  return 0;\n}\n").expect("write a.c");
    assert_cli_success(&run_libra_command(&["add", "a.c"], &repo), "add a.c");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["mv", "a.c", "b.c"], &repo),
        "mv a.c b.c",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    std::fs::write(repo.join("b.c"), "int main() {\n  return 1;\n}\n").expect("edit b.c");
    assert_cli_success(&run_libra_command(&["add", "b.c"], &repo), "add b.c");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &repo),
        "commit c3",
    );

    let out = |args: &[&str]| {
        let res = run_libra_command(args, &repo);
        assert_cli_success(&res, &format!("libra {args:?}"));
        String::from_utf8_lossy(&res.stdout).to_string()
    };

    // AC1: --follow --no-follow cancels --follow (stops at rename commit c2).
    assert_eq!(
        out(&["log", "--follow", "--no-follow", "--format=%s", "--", "b.c"]),
        "c3\nc2\n",
        "AC1 --follow --no-follow must stop at rename"
    );
    // AC1: --follow --no-follow with zero pathspecs succeeds (no clap conflict, no pathspec error).
    assert_eq!(
        out(&["log", "--follow", "--no-follow", "--format=%s"]),
        "c3\nc2\nc1\n",
        "AC1 --follow --no-follow with no pathspec must succeed"
    );
    // AC1: --no-follow --follow re-enables rename following across c1.
    assert_eq!(
        out(&["log", "--no-follow", "--follow", "--format=%s", "--", "b.c"]),
        "c3\nc2\nc1\n",
        "AC1 --no-follow --follow must follow across rename"
    );

    // AC2: --follow with 0 paths, 2 paths, or -L exits 128 with Git wording.
    for bad in [
        vec!["log", "--follow"],
        vec!["log", "--follow", "--", "a.c", "b.c"],
        vec!["log", "-L1,1:b.c", "--follow"],
        vec!["log", "--follow", "-L1,1:b.c"],
        vec!["log", "--no-follow", "--follow"],
    ] {
        let res = run_libra_command(&bad, &repo);
        assert_eq!(
            res.status.code(),
            Some(128),
            "AC2 {bad:?} must exit 128: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("fatal: --follow requires exactly one pathspec"),
            "AC2 {bad:?} stderr: {stderr}"
        );
    }

    // AC3: log.follow=true enables following, overridden by --no-follow; deprecated --follow=<FILE> works.
    assert_cli_success(
        &run_libra_command(&["config", "set", "log.follow", "true"], &repo),
        "set log.follow=true",
    );
    assert_eq!(
        out(&["log", "--format=%s", "--", "b.c"]),
        "c3\nc2\nc1\n",
        "AC3 log.follow=true follows renames"
    );
    assert_eq!(
        out(&["log", "--no-follow", "--format=%s", "--", "b.c"]),
        "c3\nc2\n",
        "AC3 --no-follow overrides log.follow=true"
    );
    assert_eq!(
        out(&["log", "--follow=b.c", "--format=%s"]),
        "c3\nc2\nc1\n",
        "AC3 deprecated --follow=<FILE> still works"
    );
}

// ============================================================================
// LSD-18 (#963 / TC-1745): --output=<file> interaction with -q/--quiet
// ============================================================================

#[test]
fn log_output_with_quiet_matches_git_tc1745() {
    use std::process::Command;

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir libra repo");
    std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
    std::fs::create_dir_all(&home).expect("mkdir home");

    assert_cli_success(&run_libra_command(&["init"], &repo), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "a@a"], &repo),
        "user.email",
    );

    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    git(&["init", "-q", "-b", "main"]);

    let v1 = "int main() {\n    return 0;\n}\n";
    let v2 = "int main() {\n    return 1;\n}\n";
    for (content, msg) in [(v1, "init"), (v2, "edit")] {
        std::fs::write(repo.join("b.c"), content).expect("write libra b.c");
        assert_cli_success(&run_libra_command(&["add", "b.c"], &repo), "libra add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                &repo,
                &[
                    ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                    ("GIT_COMMITTER_DATE", "1700000000 +0000"),
                ],
            ),
            "libra commit",
        );

        std::fs::write(git_repo.join("b.c"), content).expect("write git b.c");
        git(&["add", "b.c"]);
        git(&["commit", "-q", "-m", msg]);
    }

    // AC1: -q --output=out.txt and --quiet --output=out.txt write headers only and empty stdout.
    std::fs::write(repo.join("out.txt"), "stale content\n").expect("seed out.txt");
    let q_out = run_libra_command(&["log", "-q", "--format=%s", "--output=out.txt"], &repo);
    assert_cli_success(&q_out, "libra log -q --output=out.txt");
    assert!(q_out.stdout.is_empty(), "AC1 stdout must be empty");

    let git_q = git(&["log", "-q", "--format=%s", "--output=out.txt"]);
    assert!(git_q.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(repo.join("out.txt")).expect("read libra out.txt"),
        std::fs::read_to_string(git_repo.join("out.txt")).expect("read git out.txt"),
        "AC1 log -q --output must match Git"
    );

    let quiet_out = run_libra_command(
        &["log", "--quiet", "--format=%s", "--output=out_quiet.txt"],
        &repo,
    );
    assert_cli_success(&quiet_out, "libra log --quiet --output=out_quiet.txt");
    assert!(quiet_out.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(repo.join("out_quiet.txt")).expect("read out_quiet.txt"),
        "edit\ninit\n"
    );

    // AC1: -p -q --output=out_pq.txt suppresses patch output and writes commit headers only.
    let pq_out = run_libra_command(
        &["log", "-p", "-q", "--format=%s", "--output=out_pq.txt"],
        &repo,
    );
    assert_cli_success(&pq_out, "libra log -p -q --output=out_pq.txt");
    assert!(pq_out.stdout.is_empty());
    let pq_content = std::fs::read_to_string(repo.join("out_pq.txt")).expect("read out_pq.txt");
    assert_eq!(pq_content, "edit\ninit\n", "AC1 -p -q must suppress patch");

    // Step 2: -q -p --output=out_qp.txt allows later -p to re-enable patch.
    let qp_out = run_libra_command(
        &["log", "-q", "-p", "--format=%s", "--output=out_qp.txt"],
        &repo,
    );
    assert_cli_success(&qp_out, "libra log -q -p --output=out_qp.txt");
    assert!(qp_out.stdout.is_empty());
    let qp_content = std::fs::read_to_string(repo.join("out_qp.txt")).expect("read out_qp.txt");
    assert!(
        qp_content.contains("diff --git a/b.c b/b.c"),
        "later -p after -q should emit patch: {qp_content}"
    );

    // AC2: invalid targets fail with the same LBR-IO-002 diagnostic under -q.
    let bad_dir = run_libra_command(&["log", "-q", "--output=nonexistent/dir/out.txt"], &repo);
    assert!(!bad_dir.status.success(), "AC2 unwritable parent must fail");
    assert!(
        String::from_utf8_lossy(&bad_dir.stderr).contains("LBR-IO-002"),
        "AC2 unwritable parent code: {}",
        String::from_utf8_lossy(&bad_dir.stderr)
    );

    let bad_meta = run_libra_command(&["log", "-q", "--output=.libra/out.txt"], &repo);
    assert!(!bad_meta.status.success(), "AC2 .libra target must fail");
    assert!(
        String::from_utf8_lossy(&bad_meta.stderr).contains("LBR-IO-002"),
        "AC2 .libra target code: {}",
        String::from_utf8_lossy(&bad_meta.stderr)
    );

    std::fs::create_dir_all(repo.join("sub_dir")).expect("mkdir sub_dir");
    let bad_is_dir = run_libra_command(&["log", "-q", "--output=sub_dir"], &repo);
    assert!(
        !bad_is_dir.status.success(),
        "AC2 directory target must fail"
    );
    assert!(
        String::from_utf8_lossy(&bad_is_dir.stderr).contains("LBR-IO-002"),
        "AC2 directory target code: {}",
        String::from_utf8_lossy(&bad_is_dir.stderr)
    );

    // AC3: root global `libra --quiet log` without --output remains silent.
    let global_quiet = run_libra_command(&["--quiet", "log", "--format=%s"], &repo);
    assert_cli_success(&global_quiet, "libra --quiet log");
    assert!(
        global_quiet.stdout.is_empty(),
        "AC3 root --quiet log without --output must keep stdout empty"
    );

    // AC4: log --output=line.log -L :main:b.c writes line-log output with empty stdout.
    let line_out = run_libra_command(
        &["log", "--output=line.log", "-L", ":main:b.c", "--format=%s"],
        &repo,
    );
    assert_cli_success(&line_out, "libra log --output=line.log -L :main:b.c");
    assert!(line_out.stdout.is_empty(), "AC4 stdout must be empty");
    let line_content = std::fs::read_to_string(repo.join("line.log")).expect("read line.log");
    assert!(
        line_content.contains("edit")
            && line_content.contains("diff --git a/b.c b/b.c")
            && line_content.contains("+    return 1;"),
        "AC4 line-log file contents: {line_content}"
    );
}

// ============================================================================
// LSD-20 (#965 / TC-1760): --since/--after & --until/--before last-one-wins + -L
// ============================================================================

#[test]
fn log_since_after_until_before_last_wins_and_line_log_tc1760() {
    use std::process::Command;

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    std::fs::create_dir_all(&repo).expect("mkdir libra repo");
    std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
    std::fs::create_dir_all(&home).expect("mkdir home");

    assert_cli_success(&run_libra_command(&["init"], &repo), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "a@a"], &repo),
        "user.email",
    );

    let git = |args: &[&str], ts: &str| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .env("GIT_AUTHOR_DATE", ts)
            .env("GIT_COMMITTER_DATE", ts);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    git(&["init", "-q", "-b", "main"], "1700000000 +0000");

    let commits = [
        (
            "c1",
            "1700000000 +0000",
            "int func1() {\n    return 1;\n}\n\nint func2() {\n    return 10;\n}\n",
        ),
        (
            "c2",
            "1700003600 +0000",
            "int func1() {\n    return 1;\n}\n\nint func2() {\n    return 20;\n}\n",
        ),
        (
            "c3",
            "1700007200 +0000",
            "int func1() {\n    return 2;\n}\n\nint func2() {\n    return 30;\n}\n",
        ),
    ];

    for (msg, ts, body) in commits {
        std::fs::write(repo.join("file.c"), body).expect("write libra file.c");
        assert_cli_success(&run_libra_command(&["add", "file.c"], &repo), "libra add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                &repo,
                &[("GIT_AUTHOR_DATE", ts), ("GIT_COMMITTER_DATE", ts)],
            ),
            "libra commit",
        );

        std::fs::write(git_repo.join("file.c"), body).expect("write git file.c");
        git(&["add", "file.c"], ts);
        git(&["commit", "-q", "-m", msg], ts);
    }

    let libra_out = |args: &[&str]| {
        let out = run_libra_command(args, &repo);
        assert_cli_success(&out, &format!("libra {args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // AC1: combining --since/--after and --until/--before resolves last-one-wins matching Git.
    for args in [
        vec![
            "log",
            "--format=%s",
            "--since=1700003600",
            "--after=1700000000",
        ],
        vec![
            "log",
            "--format=%s",
            "--after=1700000000",
            "--since=1700003600",
        ],
        vec![
            "log",
            "--format=%s",
            "--until=1700000000",
            "--before=1700003600",
        ],
        vec![
            "log",
            "--format=%s",
            "--before=1700003600",
            "--until=1700000000",
        ],
        vec!["log", "--format=%s", "--before=1700003600 +0500"],
        vec!["log", "--format=%s", "--before=@1700003600"],
        vec![
            "log",
            "--format=%s",
            "--before=Tue, 14 Nov 2023 23:13:20 +0000",
        ],
    ] {
        assert_eq!(
            libra_out(&args),
            git(&args, "1700007200 +0000"),
            "AC1 {args:?} must match Git"
        );
    }

    // AC2: invalid dates on all four spellings fail with 'invalid date format'.
    for flag in [
        "--since=not-a-date",
        "--after=not-a-date",
        "--until=not-a-date",
        "--before=not-a-date",
    ] {
        let res = run_libra_command(&["log", flag], &repo);
        assert_eq!(res.status.code(), Some(129), "AC2 {flag} exit code");
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(
            stderr.contains("invalid date format"),
            "AC2 {flag} stderr must contain 'invalid date format': {stderr}"
        );
    }

    // AC3: -L:func2:file.c --before=<ts> --no-patch --format=%h (TC-1760 / t4211#54).
    let libra_line_before = libra_out(&[
        "log",
        "--format=%s",
        "--no-patch",
        "-L:func2:file.c",
        "--before=1700003600",
    ]);
    let git_line_before = git(
        &[
            "log",
            "--format=%s",
            "--no-patch",
            "-L:func2:file.c",
            "--before=1700003600",
        ],
        "1700007200 +0000",
    );
    assert_eq!(
        libra_line_before, git_line_before,
        "AC3 -L:func2:file.c --before=<ts> must match Git"
    );
    let libra_short_hashes = libra_out(&[
        "log",
        "--format=%h",
        "--no-patch",
        "-L:func2:file.c",
        "--before=1700003600",
    ]);
    assert_eq!(
        libra_short_hashes.lines().count(),
        2,
        "AC3 expected 2 abbreviated hashes for c2 and c1: {libra_short_hashes}"
    );
}

/// Wave AB Codex Round 1 P1: a symlinked parent pointing into `.libra/` must
/// not bypass the metadata-directory guard in `log --output=<path>`.
#[cfg(unix)]
#[test]
fn log_output_rejects_symlinked_parent_pointing_into_metadata_dir() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Log Guard"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "log@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    std::os::unix::fs::symlink(".libra", p.join("alias")).expect("symlink alias -> .libra");
    let index_path = p.join(".libra/index");
    let index_before = fs::read(&index_path).expect("read .libra/index before");

    // 1. Existing single-link metadata file via symlinked parent must fail without truncation.
    let existing = run_libra_command(&["log", "-q", "--output=alias/index"], p);
    assert!(
        !existing.status.success(),
        "log --output=alias/index must fail closed"
    );
    let existing_err = String::from_utf8_lossy(&existing.stderr);
    assert!(
        existing_err.contains("LBR-IO-002") && existing_err.contains("metadata directory"),
        "expected metadata guard error for alias/index: {existing_err}"
    );
    assert_eq!(
        fs::read(&index_path).expect("read .libra/index after"),
        index_before,
        ".libra/index must not be truncated"
    );

    // 2. Non-existent file beneath symlinked parent must fail without creating it.
    let created = run_libra_command(&["log", "--output=alias/new-file.log"], p);
    assert!(
        !created.status.success(),
        "log --output=alias/new-file.log must fail closed"
    );
    let created_err = String::from_utf8_lossy(&created.stderr);
    assert!(
        created_err.contains("LBR-IO-002") && created_err.contains("metadata directory"),
        "expected metadata guard error for alias/new-file.log: {created_err}"
    );
    assert!(
        !p.join(".libra/new-file.log").exists(),
        ".libra/new-file.log must not be created"
    );
}

/// Wave AB Codex Round 2 P1: `inode_reachable_from` must follow symlinked
/// directories inside `.libra/` (with cycle safety) and fail closed whenever
/// metadata directory traversal encounters an unreadable entry.
#[cfg(unix)]
#[test]
fn log_output_inode_guard_follows_symlinked_metadata_dirs_and_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Log Guard"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "log@example.com"], p),
        "user.email",
    );
    fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    // 1. Symlinked directory inside `.libra/` (plus a self-cycle to verify
    //    termination) pointing to an external directory containing a file
    //    hard-linked to the `--output` target must refuse without truncation.
    let ext_dir = tempdir().expect("external dir");
    let protected_file = ext_dir.path().join("protected.dat");
    fs::write(&protected_file, "keep-me-intact\n").expect("write protected.dat");
    let hardlink_out = p.join("outside-hardlink.log");
    fs::hard_link(&protected_file, &hardlink_out).expect("hard_link protected.dat");
    std::os::unix::fs::symlink(ext_dir.path(), p.join(".libra/ext-link"))
        .expect("symlink .libra/ext-link");
    std::os::unix::fs::symlink(p.join(".libra"), p.join(".libra/self-cycle"))
        .expect("symlink .libra/self-cycle");

    let symdir_res = run_libra_command(&["log", "-q", "--output=outside-hardlink.log"], p);
    assert!(
        !symdir_res.status.success(),
        "log --output targeting hardlink reachable through symlinked dir in .libra must fail"
    );
    assert_eq!(
        fs::read_to_string(&protected_file).expect("read protected.dat after"),
        "keep-me-intact\n",
        "protected file must not be truncated"
    );

    // Remove the symlinked dir so a clean normal output works when metadata is readable.
    fs::remove_file(p.join(".libra/ext-link")).expect("remove ext-link");
    fs::remove_file(p.join(".libra/self-cycle")).expect("remove self-cycle");

    // 2. Unreadable directory inside `.libra/`:
    //    - A normal single-link `--output` file does not need a `.libra/` scan
    //      and succeeds cleanly in O(1).
    //    - A hard-linked (`nlink > 1`) `--output` file triggers the bounded
    //      metadata scan and fails closed without truncating.
    let single_link_file = p.join("single-link-out.log");
    fs::write(&single_link_file, "stale-single\n").expect("write single-link-out.log");
    let hardlinked_file = p.join("existing-out.log");
    fs::write(&hardlinked_file, "original-bytes\n").expect("write existing-out.log");
    fs::hard_link(&hardlinked_file, p.join("existing-out-twin.log"))
        .expect("hard_link existing-out.log");
    let unreadable = p.join(".libra/unreadable-subdir");
    fs::create_dir(&unreadable).expect("mkdir unreadable-subdir");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    // Only enforce when the OS actually denies reads (e.g. non-root user).
    let read_blocked = fs::read_dir(&unreadable).is_err();
    if read_blocked {
        let single_res =
            run_libra_command(&["log", "--oneline", "--output=single-link-out.log"], p);
        let unreadable_res = run_libra_command(&["log", "-q", "--output=existing-out.log"], p);
        // Restore permissions before assertions so TempDir cleanup always succeeds.
        let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755));
        assert_cli_success(
            &single_res,
            "single-link --output must not scan .libra/ or fail on unrelated unreadable dirs",
        );
        assert!(
            fs::read_to_string(&single_link_file)
                .expect("read single-link-out.log")
                .contains("initial"),
            "single-link --output should have written commit log"
        );
        assert!(
            !unreadable_res.status.success(),
            "incomplete metadata inode scan for hard-linked target must fail closed"
        );
        let stderr = String::from_utf8_lossy(&unreadable_res.stderr);
        assert!(
            stderr.contains("LBR-IO-002") && stderr.contains("aliases repository metadata"),
            "expected fail-closed inode scan diagnostic: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(&hardlinked_file).expect("read existing-out.log after"),
            "original-bytes\n",
            "existing hard-linked output file must not be truncated when inode scan fails"
        );
    } else {
        let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755));
    }
}

#[cfg(unix)]
#[test]
fn log_tty_pty_matches_piped_without_no_pager_tc1730() {
    use std::{
        io::Read,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    let home = work.path().join("iso-home");
    let config_home = home.join(".config");
    let libra_home = home.join(".libra");
    let fake_bin = work.path().join("fake-bin");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&config_home).expect("mkdir config_home");
    fs::create_dir_all(&libra_home).expect("mkdir libra_home");
    fs::create_dir_all(&fake_bin).expect("mkdir fake-bin");

    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);
    for index in 0..3 {
        let name = format!("f{index}.txt");
        fs::write(repo.join(&name), format!("line{index}\n")).expect("write");
        assert_cli_success(&run_libra_command(&["add", &name], &repo), "add");
        let message = format!("c{index}");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &message, "--no-verify"], &repo),
            "commit",
        );
    }

    let run_pty = |args: &[&str], extra_env: &[(&str, &str)], path_env: &str| -> Vec<u8> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_libra"));
        for arg in args {
            cmd.arg(arg);
        }
        cmd.cwd(&repo);
        cmd.env_clear();
        cmd.env("PATH", path_env);
        cmd.env("HOME", &home);
        cmd.env("USERPROFILE", &home);
        cmd.env("XDG_CONFIG_HOME", &config_home);
        cmd.env("LIBRA_CONFIG_GLOBAL_DB", libra_home.join("config.db"));
        cmd.env(
            "LIBRA_CONFIG_SYSTEM_DB",
            libra_home.join("system-config.db"),
        );
        cmd.env("LANG", "C");
        cmd.env("LC_ALL", "C");
        cmd.env("TERM", "vt100");
        if let Ok(backend) = std::env::var("LIBRA_STORAGE_BACKEND") {
            cmd.env("LIBRA_STORAGE_BACKEND", backend);
        }
        // Explicitly do NOT set LIBRA_TEST and do NOT pass --no-pager.
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).expect("spawn under pty");
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
        let reader_thread = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "PTY command timed out for args {args:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            status.success(),
            "PTY command failed for args {args:?}: {status:?}"
        );
        drop(pair.master);
        reader_thread.join().expect("join pty reader")
    };

    let to_onlcr = |bytes: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len() + 16);
        for &b in bytes {
            if b == b'\n' {
                out.push(b'\r');
            }
            out.push(b);
        }
        out
    };

    let piped_colored = run_libra_command(&["log", "--color", "--oneline", "--decorate"], &repo);
    assert_cli_success(&piped_colored, "piped --color --oneline --decorate");
    let expected_colored_pty = to_onlcr(&piped_colored.stdout);

    let default_path = "/usr/bin:/bin:/usr/sbin:/sbin";

    // AC1: Real PTY (TERM=vt100, without --no-pager, without LIBRA_TEST) with GIT_PAGER=cat
    // and PAGER=cat matches piped `log --color --oneline --decorate` modulo ONLCR,
    // with zero stray CR, ESC[m, or ESC[K.
    for (label, env_vars) in [
        ("GIT_PAGER=cat", vec![("GIT_PAGER", "cat")]),
        ("PAGER=cat", vec![("PAGER", "cat")]),
    ] {
        let pty_out = run_pty(&["log", "--oneline"], &env_vars, default_path);
        assert_eq!(
            pty_out, expected_colored_pty,
            "{label}: PTY bytes must match piped colored decorated output modulo ONLCR"
        );
        assert!(
            !pty_out.windows(3).any(|w| w == b"\x1b[K"),
            "{label}: PTY output must not contain ESC[K"
        );
    }

    // AC3: `-c core.pager=cat` and persisted `core.pager=""` honor config on both SQLite & Redb.
    let cli_cfg_pty = run_pty(
        &["-c", "core.pager=cat", "log", "--oneline"],
        &[],
        default_path,
    );
    assert_eq!(
        cli_cfg_pty, expected_colored_pty,
        "-c core.pager=cat must disable less and match piped output modulo ONLCR"
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.pager", ""], &repo),
        "set core.pager empty",
    );
    let empty_cfg_pty = run_pty(&["log", "--oneline"], &[], default_path);
    assert_eq!(
        empty_cfg_pty, expected_colored_pty,
        "core.pager='' must disable pager and match piped output modulo ONLCR"
    );

    // AC2: `--no-color` and `--color=never` on a real PTY emit zero ESC (0x1b) bytes.
    for color_args in [
        &["log", "--oneline", "--no-color"][..],
        &["log", "--oneline", "--color=never"][..],
    ] {
        let pty_plain = run_pty(color_args, &[], default_path);
        assert!(
            !pty_plain.contains(&0x1b),
            "{color_args:?} on PTY must emit zero ESC bytes, got: {:?}",
            String::from_utf8_lossy(&pty_plain)
        );
        assert!(
            !pty_plain.starts_with(b"\r"),
            "{color_args:?} on PTY must not emit leading stray CR"
        );
    }

    // Remove core.pager so default `less` is resolved, and verify via a fake `less`
    // in PATH that LESS=FRX and LV=-c are injected when unset.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "core.pager"], &repo),
        "unset core.pager",
    );
    let less_env_record = work.path().join("less-env.txt");
    let fake_less = fake_bin.join("less");
    fs::write(
        &fake_less,
        format!(
            "#!/bin/sh\nprintf 'LESS=%s LV=%s' \"$LESS\" \"$LV\" > \"{}\"\nexec cat\n",
            less_env_record.display()
        ),
    )
    .expect("write fake less");
    fs::set_permissions(&fake_less, fs::Permissions::from_mode(0o755)).expect("chmod fake less");
    let fake_path = format!("{}:{default_path}", fake_bin.display());
    let default_less_pty = run_pty(&["log", "--oneline"], &[], &fake_path);
    assert_eq!(
        default_less_pty, expected_colored_pty,
        "default pager path must pass exact colored decorated output through less"
    );
    assert_eq!(
        fs::read_to_string(&less_env_record).expect("read captured LESS/LV"),
        "LESS=FRX LV=-c",
        "default less pager must receive LESS=FRX and LV=-c"
    );
}

/// CSN-10 (#783): `log --show-signature`, `--no-show-signature` last-flag-wins,
/// `log.showSignature` config (including invalid bool `LBR-CLI-002`), `--oneline`,
/// and `--json` signature metadata.
#[cfg(unix)]
#[test]
fn log_show_signature_and_config_toggle() {
    use std::os::unix::fs::PermissionsExt;

    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    super::init_repo_via_cli(&repo);
    super::configure_identity_via_cli(&repo);

    let fake_gpg = work.path().join("fake-gpg");
    fs::write(
        &fake_gpg,
        "#!/bin/sh\n\
         case \"$*\" in\n\
         *--verify*)\n\
             echo '[GNUPG:] NEWSIG'\n\
             echo '[GNUPG:] GOODSIG 13B6F51ECDDE430D C O Mitter <committer@example.com>'\n\
             echo '[GNUPG:] TRUST_ULTIMATE 0 pgp'\n\
             echo 'gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]' >&2\n\
             exit 0\n\
             ;;\n\
         *)\n\
             echo '[GNUPG:] SIG_CREATED D 1 2 00 1234567890 13B6F51ECDDE430D' >&2\n\
             echo '-----BEGIN PGP SIGNATURE-----'\n\
             echo ''\n\
             echo 'fake-sig'\n\
             echo '-----END PGP SIGNATURE-----'\n\
             exit 0\n\
             ;;\n\
         esac\n",
    )
    .expect("write fake-gpg");
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).expect("chmod fake-gpg");
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "gpg.program",
                fake_gpg.to_str().expect("utf8"),
            ],
            &repo,
        ),
        "set gpg.program",
    );

    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "--no-verify", "-m", "unsigned-1"],
            &repo,
        ),
        "commit unsigned",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-S",
                "--allow-empty",
                "--no-verify",
                "-m",
                "signed-2",
            ],
            &repo,
        ),
        "commit signed",
    );

    let shown = run_libra_command(&["log", "--show-signature"], &repo);
    assert_cli_success(&shown, "log --show-signature");
    let shown_str = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown_str
            .contains("gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]"),
        "log --show-signature must display GPG output:\n{shown_str}"
    );
    // Unsigned parent commit must still appear cleanly without spurious signature lines.
    assert!(shown_str.contains("unsigned-1"), "{shown_str}");

    // Last flag wins: `--show-signature --no-show-signature` hides; `--no-show-signature --show-signature` shows.
    let hidden = run_libra_command(&["log", "--show-signature", "--no-show-signature"], &repo);
    assert_cli_success(&hidden, "log --show-signature --no-show-signature");
    assert!(
        !String::from_utf8_lossy(&hidden.stdout).contains("gpg: Good signature"),
        "--no-show-signature must suppress signature output"
    );

    let reenabled = run_libra_command(&["log", "--no-show-signature", "--show-signature"], &repo);
    assert_cli_success(&reenabled, "log --no-show-signature --show-signature");
    assert!(
        String::from_utf8_lossy(&reenabled.stdout).contains("gpg: Good signature"),
        "later --show-signature must re-enable signature output"
    );

    // `log.showSignature=true` config (SQLite + Redb + `-c`).
    assert_cli_success(
        &run_libra_command(&["config", "set", "log.showSignature", "true"], &repo),
        "set log.showSignature=true",
    );
    let via_cfg = run_libra_command(&["log", "-1"], &repo);
    assert_cli_success(&via_cfg, "log with log.showSignature=true");
    assert!(
        String::from_utf8_lossy(&via_cfg.stdout).contains("gpg: Good signature"),
        "log.showSignature=true must enable signature verification"
    );

    let override_cfg = run_libra_command(&["log", "-1", "--no-show-signature"], &repo);
    assert_cli_success(&override_cfg, "log --no-show-signature overrides config");
    assert!(
        !String::from_utf8_lossy(&override_cfg.stdout).contains("gpg: Good signature"),
        "--no-show-signature must override log.showSignature=true"
    );

    // `--oneline --decorate --show-signature`.
    let oneline = run_libra_command(
        &[
            "log",
            "-1",
            "--oneline",
            "--decorate=short",
            "--show-signature",
        ],
        &repo,
    );
    assert_cli_success(&oneline, "log --oneline --decorate --show-signature");
    let oneline_str = String::from_utf8_lossy(&oneline.stdout);
    assert!(
        oneline_str.contains("gpg: Good signature") && oneline_str.contains("signed-2"),
        "oneline --show-signature output: {oneline_str}"
    );

    // `--json --show-signature`.
    let json_out = run_libra_command(&["--json", "log", "-2", "--show-signature"], &repo);
    assert_cli_success(&json_out, "log --json --show-signature");
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON");
    assert_eq!(json["data"]["commits"][0]["signature"]["status"], "good");
    assert_eq!(
        json["data"]["commits"][0]["signature"]["signer"],
        "C O Mitter <committer@example.com>"
    );
    assert_eq!(
        json["data"]["commits"][1]["signature"]["status"],
        "unsigned"
    );

    // Invalid `log.showSignature=bogus` fails closed with `LBR-CLI-002`.
    let bad =
        run_libra_command_with_env(&["-c", "log.showSignature=bogus", "log", "-1"], &repo, &[]);
    assert!(!bad.status.success(), "invalid log.showSignature must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-002"),
        "expected LBR-CLI-002: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

/// I1261-01: byte-exact Git controls for `%w`; decorations remain in LSD-10.
#[test]
fn log_pretty_wrap_matches_git_issue_1261() {
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );
    std::fs::write(repo.join("a.txt"), "one\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "This is the sixth commit.", "--no-verify"],
            &repo,
        ),
        "commit",
    );

    let assert_log = |format: &str, expected: &[u8]| {
        let output = run_libra_command(&["log", "-1", "--color=never", format], &repo);
        assert_eq!(output.status.code(), Some(0), "format: {format}");
        assert!(
            output.stderr.is_empty(),
            "format {format} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.as_slice(), expected, "format: {format}");
    };

    assert_log(
        "--format=%w(11,1,2)This is the sixth commit.",
        b" This is\n  the sixth\n  commit.\n",
    );
    assert_log(
        "--format=%w(11,1,2)%s",
        b" This is\n  the sixth\n  commit.\n",
    );
    assert_log("--format=%w(11,,)%s", b"This is the\nsixth\ncommit.\n");
    assert_log("--format=%w(0,1,2)%s", b" This is the sixth commit.\n");
    assert_log(
        "--format=%w(-1,1,2)%s",
        b"%w(-1,1,2)This is the sixth commit.\n",
    );
    assert_log(
        "--format=format:%w(11,1,2)%s",
        b" This is\n  the sixth\n  commit.",
    );
    assert_log(
        "--format=tformat:%w(11,1,2)%s",
        b" This is\n  the sixth\n  commit.\n",
    );
}

/// LSD-10 (TC-1727 / TC-1728 / t4202#78,#79): hidden ref namespaces via
/// `update-ref` (`refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`),
/// `--clear-decorations` CLI ordering (clearing earlier `--decorate-refs` /
/// `--decorate-refs-exclude` while keeping later filters), and fail-closed
/// `log.initialDecorationSet` validation.
#[test]
fn log_clear_decorations_and_initial_decoration_set_tc1727_tc1728() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );
    std::fs::write(repo.join("a.txt"), "one\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["tag", "v1", &c1], &repo), "tag v1");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", &c1], &repo),
        "remote ref",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/hidden/one", &c1], &repo),
        "hidden ref",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/rewritten/one", &c1], &repo),
        "rewritten ref",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/prefetch/one", &c1], &repo),
        "prefetch ref",
    );

    let line = |args: &[&str]| {
        let out = run_libra_command(args, &repo);
        assert_cli_success(&out, &format!("libra {args:?}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Default hides refs/hidden/*, refs/rewritten/*, refs/prefetch/* (never
    // misclassifying them as local branches).
    assert_eq!(
        line(&["log", "--decorate=short", "--pretty=tformat:%s%d"]),
        "c1 (HEAD -> main, tag: v1, origin/main)"
    );

    // TC-1727: `--clear-decorations` exposes all hidden namespaces in Git's
    // exact full-refname descending order.
    let expected_all_short = "c1 (HEAD -> main, tag: v1, refs/rewritten/one, origin/main, refs/prefetch/one, refs/hidden/one)";
    assert_eq!(
        line(&[
            "log",
            "--decorate=short",
            "--clear-decorations",
            "--pretty=tformat:%s%d",
        ]),
        expected_all_short
    );
    assert_eq!(
        line(&[
            "log",
            "--decorate=full",
            "--clear-decorations",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (HEAD -> refs/heads/main, tag: refs/tags/v1, refs/rewritten/one, refs/remotes/origin/main, refs/prefetch/one, refs/hidden/one)"
    );

    // `-c log.initialDecorationSet=all` and `=default` match Git.
    assert_eq!(
        line(&[
            "-c",
            "log.initialDecorationSet=all",
            "log",
            "--decorate=short",
            "--pretty=tformat:%s%d",
        ]),
        expected_all_short
    );
    assert_eq!(
        line(&[
            "-c",
            "log.initialDecorationSet=default",
            "log",
            "--decorate=short",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (HEAD -> main, tag: v1, origin/main)"
    );

    // TC-1728: `--clear-decorations` clears earlier `--decorate-refs-exclude`
    // and `--decorate-refs`, while keeping exclusions given AFTER it AND still
    // relaxing the default namespace filter.
    assert_eq!(
        line(&[
            "log",
            "--decorate=short",
            "--decorate-refs-exclude=refs/tags/*",
            "--clear-decorations",
            "--decorate-refs-exclude=refs/hidden/*",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (HEAD -> main, tag: v1, refs/rewritten/one, origin/main, refs/prefetch/one)"
    );
    assert_eq!(
        line(&[
            "log",
            "--decorate=short",
            "--decorate-refs=refs/tags/*",
            "--clear-decorations",
            "--pretty=tformat:%s%d",
        ]),
        expected_all_short
    );
    // Specifying `--decorate-refs-exclude` alone also disables the default
    // namespace whitelist (matching Git's `set_default_decoration_filter`).
    assert_eq!(
        line(&[
            "log",
            "--decorate=short",
            "--decorate-refs-exclude=refs/hidden/*",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (HEAD -> main, tag: v1, refs/rewritten/one, origin/main, refs/prefetch/one)"
    );

    // `log.excludeDecoration` persists under `--clear-decorations` unless
    // overridden by a post-clear `--decorate-refs` (verified against Git 2.56.0).
    assert_eq!(
        line(&[
            "-c",
            "log.excludeDecoration=refs/tags/*",
            "log",
            "--decorate=short",
            "--decorate-refs-exclude=refs/heads/*",
            "--clear-decorations",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (HEAD -> main, refs/rewritten/one, origin/main, refs/prefetch/one, refs/hidden/one)"
    );
    assert_eq!(
        line(&[
            "-c",
            "log.excludeDecoration=refs/tags/*",
            "log",
            "--decorate=short",
            "--clear-decorations",
            "--decorate-refs=refs/*",
            "--pretty=tformat:%s%d",
        ]),
        "c1 (tag: v1, refs/rewritten/one, origin/main, refs/prefetch/one, refs/hidden/one, main)"
    );

    // Invalid `log.initialDecorationSet=garbage` fails closed (both `-c` and
    // persisted repo config, AC3).
    let bad_cli = run_libra_command(
        &[
            "-c",
            "log.initialDecorationSet=garbage",
            "log",
            "--decorate=short",
        ],
        &repo,
    );
    assert!(
        !bad_cli.status.success(),
        "garbage initialDecorationSet must fail"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_cli.stderr);
    assert!(
        bad_stderr.contains("invalid value for 'log.initialDecorationSet'"),
        "expected invalid value message: {bad_stderr}"
    );
    assert!(
        bad_stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002: {bad_stderr}"
    );

    assert_cli_success(
        &run_libra_command(
            &["config", "set", "log.initialDecorationSet", "garbage"],
            &repo,
        ),
        "config set garbage",
    );
    let bad_cfg = run_libra_command(&["log", "--decorate=short"], &repo);
    assert!(!bad_cfg.status.success(), "persisted garbage must fail");
    assert!(
        String::from_utf8_lossy(&bad_cfg.stderr)
            .contains("invalid value for 'log.initialDecorationSet'"),
        "persisted garbage stderr: {}",
        String::from_utf8_lossy(&bad_cfg.stderr)
    );
}

/// LSD-09 (TC-1724 / t4202#72): `--simplify-by-decoration` performs iterative
/// parent rewriting (retaining undecorated merge commits connecting distinct
/// decorated branches and collapsing redundant parents), runs BEFORE `-n` /
/// `--skip`, integrates hidden ref namespaces, and shares behavior with `--json`.
#[test]
fn log_simplify_by_decoration_parent_rewriting_and_tc1724() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );

    let commit = |msg: &str, file: &str, content: &str| {
        std::fs::write(repo.join(file), content).expect("write");
        assert_cli_success(&run_libra_command(&["add", file], &repo), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], &repo),
            msg,
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
            .trim()
            .to_string()
    };

    let root = commit("root", "a", "1\n");
    let _m1 = commit("m1", "a", "2\n");
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], &repo), "side");
    let side1 = commit("side1", "s", "s1\n");
    assert_cli_success(
        &run_libra_command(&["tag", "side-tag", &side1], &repo),
        "side-tag",
    );
    let side2 = commit("side2", "s", "s2\n");
    assert_cli_success(&run_libra_command(&["switch", "main"], &repo), "main");
    let m2 = commit("m2", "a", "3\n");
    assert_cli_success(
        &run_libra_command(&["tag", "main-tag", &m2], &repo),
        "main-tag",
    );
    let _m3 = commit("m3", "a", "4\n");
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-ff", "side", "-m", "merge-undecorated"],
            &repo,
        ),
        "merge",
    );
    let merge = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], &repo),
        "del side",
    );
    let tip1 = commit("tip1", "a", "5\n");
    let tip2 = commit("tip2", "a", "6\n");

    // Seed hidden refs on undecorated commits `tip1` and `side2`.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/hidden/on-tip1", &tip1], &repo),
        "hidden tip1",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/prefetch/octopus-side2", &side2],
            &repo,
        ),
        "prefetch side2",
    );

    let run = |args: &[&str]| {
        let out = run_libra_command(args, &repo);
        assert_cli_success(&out, &format!("libra {args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // Undecorated merge connecting two decorated branches (`main-tag` and
    // `side-tag`) is retained with rewritten parents, and `--parents` / `%P`
    // show the rewritten parent OIDs.
    let full_simplified = run(&[
        "log",
        "--simplify-by-decoration",
        "--decorate=short",
        "--pretty=tformat:%H (%P) %f%d",
    ]);
    let expected_lines = [
        format!("{tip2} ({merge}) tip2 (HEAD -> main)"),
        format!("{merge} ({m2} {side1}) merge-undecorated"),
        format!("{side1} ({root}) side1 (tag: side-tag)"),
        format!("{m2} ({root}) m2 (tag: main-tag)"),
        format!("{root} () root"),
    ];
    let actual_lines: Vec<String> = full_simplified.lines().map(str::to_string).collect();
    assert_eq!(
        actual_lines.len(),
        5,
        "simplified lines:\n{full_simplified}"
    );
    assert_eq!(actual_lines[0], expected_lines[0]);
    assert_eq!(actual_lines[1], expected_lines[1]);
    assert_eq!(actual_lines[4], expected_lines[4]);
    assert!(actual_lines.contains(&expected_lines[2]));
    assert!(actual_lines.contains(&expected_lines[3]));

    // `-n` and `--skip` slice AFTER simplification (not raw commits!).
    // There are 9 raw commits, 5 simplified commits; `-n5` must return all 5!
    let limited = run(&[
        "log",
        "-n5",
        "--simplify-by-decoration",
        "--decorate=short",
        "--pretty=tformat:%f%d",
    ]);
    assert_eq!(
        limited.lines().count(),
        5,
        "-n5 must return all 5 simplified commits: {limited}"
    );
    let skipped = run(&[
        "log",
        "--skip=1",
        "-n2",
        "--simplify-by-decoration",
        "--pretty=tformat:%H",
    ]);
    let skipped_ids: Vec<&str> = skipped.lines().collect();
    assert_eq!(skipped_ids.len(), 2);
    assert_eq!(skipped_ids[0], merge);

    // Restricting decorations to HEAD/main/main-tag leaves only one decorated
    // branch (`main-tag`), so `merge-undecorated` collapses to `[m2]`
    // (redundant `root` pruned) and is omitted, rewriting `tip2`'s parent
    // directly to `m2` (verified against Git 2.56.0).
    let one_side = run(&[
        "log",
        "--simplify-by-decoration",
        "--decorate=short",
        "--decorate-refs=HEAD",
        "--decorate-refs=refs/heads/*",
        "--decorate-refs=refs/tags/main-tag",
        "--pretty=tformat:%H (%P) %f%d",
    ]);
    assert_eq!(
        one_side.lines().collect::<Vec<_>>(),
        vec![
            format!("{tip2} ({m2}) tip2 (HEAD -> main)"),
            format!("{m2} ({root}) m2 (tag: main-tag)"),
            format!("{root} () root"),
        ]
    );

    // Passing `--decorate-refs-exclude` alone disables Git's default namespace
    // whitelist, exposing `refs/hidden/on-tip1` and `refs/prefetch/octopus-side2`
    // while excluding `side-tag` (verified against Git 2.56.0).
    let exclude_side_tag = run(&[
        "log",
        "--simplify-by-decoration",
        "--decorate=short",
        "--decorate-refs-exclude=refs/tags/side-tag",
        "--pretty=tformat:%H (%P) %f%d",
    ]);
    let exclude_lines: Vec<&str> = exclude_side_tag.lines().collect();
    assert_eq!(
        exclude_lines.len(),
        6,
        "exclude_side_tag:\n{exclude_side_tag}"
    );
    assert_eq!(
        exclude_lines[0],
        format!("{tip2} ({tip1}) tip2 (HEAD -> main)")
    );
    assert_eq!(
        exclude_lines[1],
        format!("{tip1} ({merge}) tip1 (refs/hidden/on-tip1)")
    );
    assert_eq!(
        exclude_lines[2],
        format!("{merge} ({m2} {side2}) merge-undecorated")
    );
    assert_eq!(exclude_lines[5], format!("{root} () root"));
    let middle_two: std::collections::HashSet<&str> = exclude_lines[3..5].iter().copied().collect();
    assert!(
        middle_two.contains(format!("{m2} ({root}) m2 (tag: main-tag)").as_str())
            && middle_two
                .contains(format!("{side2} ({root}) side2 (refs/prefetch/octopus-side2)").as_str()),
        "unexpected middle commits: {middle_two:?}"
    );

    // Hidden refs participate when exposed via `--clear-decorations` while
    // `--decorate-refs-exclude=*octopus*` excludes `refs/prefetch/octopus-side2`
    // (TC-1724 / t4202#72 composition).
    let with_hidden = run(&[
        "log",
        "-n6",
        "--decorate=short",
        "--pretty=tformat:%f%d",
        "--clear-decorations",
        "--decorate-refs-exclude=*octopus*",
        "--simplify-by-decoration",
    ]);
    assert_eq!(
        with_hidden.lines().count(),
        6,
        "hidden tip1 adds 6th simplified commit:\n{with_hidden}"
    );
    assert!(
        with_hidden.contains("tip1 (refs/hidden/on-tip1)"),
        "expected hidden ref on tip1: {with_hidden}"
    );
    assert!(
        !with_hidden.contains("octopus-side2"),
        "octopus ref must be excluded: {with_hidden}"
    );

    // `--json` applies the exact same simplified commits and rewritten parents.
    let json_out = run_libra_command(
        &[
            "--json",
            "log",
            "-n5",
            "--simplify-by-decoration",
            "--decorate-refs=HEAD",
            "--decorate-refs=refs/heads/*",
            "--decorate-refs=refs/tags/main-tag",
        ],
        &repo,
    );
    assert_cli_success(&json_out, "json simplify-by-decoration");
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid json");
    let json_commits = json["data"]["commits"].as_array().expect("commits array");
    assert_eq!(json_commits.len(), 3);
    assert_eq!(json_commits[0]["hash"], tip2);
    assert_eq!(json_commits[0]["parents"], serde_json::json!([m2]));
    assert_eq!(json_commits[1]["hash"], m2);
    assert_eq!(json_commits[1]["parents"], serde_json::json!([root]));
    assert_eq!(json_commits[2]["hash"], root);
    assert_eq!(json_commits[2]["parents"], serde_json::json!([]));
}

/// LSD-14 (TC-1734 / t4207#2): `color.decorate.stash`, `color.decorate.grafted`,
/// `refs/stash` decoration + `--all` inclusion, `grafted` decoration on shallow
/// boundary commits, and `replaced` colored with `color.decorate.grafted`.
#[test]
fn log_decorate_colors_stash_and_grafted_tc1734() {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );

    std::fs::write(repo.join("a.txt"), "1\n").expect("write 1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add 1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    std::fs::write(repo.join("a.txt"), "2\n").expect("write 2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add 2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["tag", "v1", &c2], &repo), "tag v1");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", &c2], &repo),
        "remote ref",
    );

    // Create a stash entry (`refs/stash`) and mark `c1` as a shallow graft boundary.
    std::fs::write(repo.join("a.txt"), "3\n").expect("modify for stash");
    assert_cli_success(&run_libra_command(&["stash"], &repo), "stash push");
    std::fs::write(repo.join(".libra/shallow"), format!("{c1}\n")).expect("write shallow");

    // Default decoration colors: bold magenta (`1;35`) for `refs/stash`, bold
    // blue (`1;34`) for `grafted`, and `--all` walks the stash commit.
    let default_out = run_libra_command(
        &[
            "log",
            "--first-parent",
            "--no-abbrev",
            "--decorate=short",
            "--oneline",
            "--color=always",
            "--all",
        ],
        &repo,
    );
    assert_cli_success(&default_out, "default t4207 log");
    let default_str = String::from_utf8_lossy(&default_out.stdout);
    assert!(
        default_str.contains("\x1b[1;35mrefs/stash\x1b[m"),
        "default stash color must be 1;35: {default_str:?}"
    );
    assert!(
        default_str.contains("\x1b[1;34mgrafted\x1b[m"),
        "default grafted color must be 1;34: {default_str:?}"
    );

    // Custom `t/t4207-log-decoration-colors.sh#2` palette.
    for (k, v) in [
        ("diff.color.commit", "yellow"),
        ("color.decorate.branch", "green"),
        ("color.decorate.remoteBranch", "red"),
        ("color.decorate.tag", "reverse bold yellow"),
        ("color.decorate.stash", "magenta"),
        ("color.decorate.grafted", "black"),
        ("color.decorate.HEAD", "cyan"),
    ] {
        assert_cli_success(
            &run_libra_command(&["config", "set", k, v], &repo),
            &format!("config {k}"),
        );
    }

    let custom_out = run_libra_command(
        &[
            "log",
            "--first-parent",
            "--no-abbrev",
            "--decorate=short",
            "--oneline",
            "--color=always",
            "--all",
        ],
        &repo,
    );
    assert_cli_success(&custom_out, "custom t4207 log");
    let custom_str = String::from_utf8_lossy(&custom_out.stdout);
    let expected_c2_prefix = format!(
        "\x1b[33m{c2}\x1b[0m\x1b[33m (\x1b[m\x1b[36mHEAD\x1b[m\x1b[33m -> \x1b[m\x1b[32mmain\x1b[m\x1b[33m, \x1b[m\x1b[1;7;33mtag: \x1b[m\x1b[1;7;33mv1\x1b[m\x1b[33m, \x1b[m\x1b[31morigin/main\x1b[m\x1b[33m)\x1b[m c2"
    );
    assert!(
        custom_str.lines().any(|line| line == expected_c2_prefix),
        "c2 line mismatch:\nexpected: {expected_c2_prefix:?}\nactual:\n{custom_str:?}"
    );
    assert!(
        custom_str.contains("\x1b[33m (\x1b[m\x1b[35mrefs/stash\x1b[m\x1b[33m)\x1b[m"),
        "custom stash color must be 35: {custom_str:?}"
    );
    let expected_c1 =
        format!("\x1b[33m{c1}\x1b[0m\x1b[33m (\x1b[m\x1b[30mgrafted\x1b[m\x1b[33m)\x1b[m c1");
    assert!(
        custom_str.lines().any(|line| line == expected_c1),
        "c1 grafted line mismatch:\nexpected: {expected_c1:?}\nactual:\n{custom_str:?}"
    );

    // Replaced marker also uses `color.decorate.grafted` (`30` = black).
    assert_cli_success(
        &run_libra_command(&["replace", &c1, &c2], &repo),
        "replace c1",
    );
    let replaced_out = run_libra_command(
        &[
            "log",
            "--no-abbrev",
            "--decorate=short",
            "--oneline",
            "--color=always",
        ],
        &repo,
    );
    assert_cli_success(&replaced_out, "replaced color log");
    let replaced_str = String::from_utf8_lossy(&replaced_out.stdout);
    assert!(
        replaced_str.contains("\x1b[30mreplaced\x1b[m"),
        "replaced must use color.decorate.grafted (30): {replaced_str:?}"
    );
}

/// LSD-16 (TC-1737 / TC-1792 / t4211#93): `-L<start>,+<count>:<file>`,
/// `-L<start>,-<count>:<file>`, tree-based resolution (working when file is
/// deleted from worktree or checked against an older commit), EOF / missing
/// path / directory cannot-be-traced / function no-match exit-128 diagnostics,
/// per-commit range remapping, and `-L ... --full-diff` pre-path guard (even on
/// missing files or unborn HEAD).
#[test]
fn log_line_range_plus_count_eof_and_full_diff_guard_tc1737_tc1792() {
    use super::{assert_cli_success, run_libra_command};

    // TC-1792 on unborn HEAD: `-L ... --full-diff` fails BEFORE HEAD/path resolution.
    let unborn = tempfile::tempdir().expect("unborn dir");
    assert_cli_success(&run_libra_command(&["init"], unborn.path()), "init unborn");
    for spec in ["1,2:nonexistent", "1,+2:nonexistent", ":fn:nonexistent"] {
        let out = run_libra_command(&["log", &format!("-L{spec}"), "--full-diff"], unborn.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "unborn -L{spec} --full-diff must exit 128: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("-L does not yet support the requested diff format"),
            "unexpected stderr for unborn -L{spec} --full-diff: {stderr}"
        );
    }

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );

    std::fs::create_dir_all(repo.join("sub")).expect("mkdir sub");
    std::fs::write(repo.join("sub/keep.txt"), "k\n").expect("write keep");
    std::fs::write(repo.join("f.txt"), "l1\nl2\nl3\nl4\nl5\n").expect("write c1");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt", "sub/keep.txt"], &repo),
        "add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );

    // Edit line 2 only (`l2` -> `l2-mod`).
    std::fs::write(repo.join("f.txt"), "l1\nl2-mod\nl3\nl4\nl5\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    // `-L1,+3:f.txt` covers lines 1..=3 (matches c2 and c1 with exact narrowed hunks).
    let plus = run_libra_command(&["log", "--format=%s", "-L1,+3:f.txt"], &repo);
    assert_cli_success(&plus, "-L1,+3:f.txt");
    let plus_str = String::from_utf8_lossy(&plus.stdout);
    assert!(
        plus_str.contains("@@ -1,3 +1,3 @@\n l1\n-l2\n+l2-mod\n l3\n"),
        "plus edit hunk:\n{plus_str}"
    );
    assert!(
        plus_str.contains("@@ -0,0 +1,3 @@\n+l1\n+l2\n+l3\n"),
        "plus root hunk:\n{plus_str}"
    );

    // `-L3,-2:f.txt` covers lines 2..=3.
    let minus = run_libra_command(&["log", "--format=%s", "-L3,-2:f.txt"], &repo);
    assert_cli_success(&minus, "-L3,-2:f.txt");
    let minus_str = String::from_utf8_lossy(&minus.stdout);
    assert!(
        minus_str.contains("@@ -2,2 +2,2 @@\n-l2\n+l2-mod\n l3\n"),
        "minus edit hunk:\n{minus_str}"
    );
    assert!(
        minus_str.contains("@@ -0,0 +2,2 @@\n+l2\n+l3\n"),
        "minus root hunk:\n{minus_str}"
    );

    // `-L3,+1:f.txt` covers only line 3 -> c2 did NOT touch line 3, only c1 matches!
    let single = run_libra_command(&["log", "--format=%s", "-L3,+1:f.txt"], &repo);
    assert_cli_success(&single, "-L3,+1:f.txt");
    let single_str = String::from_utf8_lossy(&single.stdout);
    assert!(
        !single_str.contains("c2"),
        "c2 must not match line 3: {single_str}"
    );
    assert!(
        single_str.contains("@@ -0,0 +3,1 @@\n+l3\n"),
        "c1 line 3 hunk:\n{single_str}"
    );

    // EOF out-of-range fails with exit 128 (`file f.txt has only 5 lines`).
    let eof = run_libra_command(&["log", "-L10,+1:f.txt"], &repo);
    assert_eq!(eof.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&eof.stderr).contains("file f.txt has only 5 lines"),
        "expected EOF diagnostic: {}",
        String::from_utf8_lossy(&eof.stderr)
    );

    // Directory cannot be traced -> exit 128 (`cannot be traced`).
    let dir_err = run_libra_command(&["log", "-L1,1:sub"], &repo);
    assert_eq!(dir_err.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&dir_err.stderr).contains("cannot be traced"),
        "expected cannot be traced diagnostic: {}",
        String::from_utf8_lossy(&dir_err.stderr)
    );

    // TC-1792 on populated repo with missing file: `--full-diff` rejected BEFORE path lookup.
    for spec in ["1,2:missing.txt", "1,+2:missing.txt", ":fn:missing.txt"] {
        let out = run_libra_command(&["log", &format!("-L{spec}"), "--full-diff"], &repo);
        assert_eq!(out.status.code(), Some(128));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("-L does not yet support the requested diff format"),
            "expected -L --full-diff guard before path lookup: {stderr}"
        );
    }

    // Tree-based resolution: removing `f.txt` from worktree (still committed in
    // HEAD) must NOT fail `-L`!
    std::fs::remove_file(repo.join("f.txt")).expect("remove worktree f.txt");
    let deleted_wt = run_libra_command(&["log", "--format=%s", "-L1,+2:f.txt"], &repo);
    assert_cli_success(&deleted_wt, "tree-based -L with deleted worktree file");
    let deleted_wt_str = String::from_utf8_lossy(&deleted_wt.stdout);
    assert!(deleted_wt_str.contains("c2") && deleted_wt_str.contains("c1"));

    // Committing deletion of `f.txt`: HEAD lacks `f.txt` (exit 128), while
    // `HEAD~1` still traces `f.txt` cleanly from `HEAD~1`'s tree!
    assert_cli_success(
        &run_libra_command(&["rm", "-f", "f.txt"], &repo),
        "rm -f f.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-rm", "--no-verify"], &repo),
        "commit c3",
    );
    let head_missing = run_libra_command(&["log", "-L1,2:f.txt", "HEAD"], &repo);
    assert_eq!(head_missing.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&head_missing.stderr)
            .contains("There is no path f.txt in the commit"),
        "missing in HEAD tree: {}",
        String::from_utf8_lossy(&head_missing.stderr)
    );
    let prev_ok = run_libra_command(&["log", "--format=%s", "-L1,2:f.txt", "HEAD~1"], &repo);
    assert_cli_success(&prev_ok, "-L1,2:f.txt HEAD~1");
    let prev_str = String::from_utf8_lossy(&prev_ok.stdout);
    assert!(prev_str.contains("c2") && prev_str.contains("c1"));
}

/// DFP-28 (#913): `libra log -p` honors per-driver `diff.<driver>.xfuncname`
/// and `diff.<driver>.funcname` (including `-c` overrides) while keeping the
/// default `utils::funcname` heuristic when no custom driver matches.
#[test]
fn dfp28_log_patch_custom_driver_xfuncname_and_funcname() {
    let work = tempfile::tempdir().expect("tempdir");
    let repo = work.path();
    assert_cli_success(&run_libra_command(&["init", "."], repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Log Func"], repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "log@example.com"], repo),
        "user.email",
    );

    std::fs::write(repo.join(".gitattributes"), "*.custom diff=mycustom\n")
        .expect("write .gitattributes");
    std::fs::write(
        repo.join("demo.custom"),
        "top_default\n  == BLOCK One ==\nl1\nl2\nl3\nl4\nl5\n",
    )
    .expect("write base demo.custom");
    std::fs::write(repo.join("plain.txt"), "Header\n 1\n 2\n 3\n 4\n 5\n")
        .expect("write base plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "demo.custom", "plain.txt"], repo),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo),
        "commit base",
    );

    std::fs::write(
        repo.join("demo.custom"),
        "top_default\n  == BLOCK One ==\nl1\nl2\nl3\nl4\nl5_mod\n",
    )
    .expect("edit demo.custom");
    std::fs::write(repo.join("plain.txt"), "Header\n 1\n 2\n 3\n 4\n 5_mod\n")
        .expect("edit plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", "demo.custom", "plain.txt"], repo),
        "add edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "edit", "--no-verify"], repo),
        "commit edit",
    );

    // 1. Persisted `diff.mycustom.xfuncname`.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.xfuncname", "^  == .* ==$"],
            repo,
        ),
        "set xfuncname",
    );
    let log_x = run_libra_command(&["log", "-p", "-1"], repo);
    assert_cli_success(&log_x, "log -p -1 with xfuncname");
    let log_x_str = String::from_utf8_lossy(&log_x.stdout);
    assert!(
        log_x_str.contains("@@   == BLOCK One ==\n"),
        "log -p must emit custom xfuncname header:\n{log_x_str}"
    );
    assert!(
        log_x_str.contains("@@ Header\n"),
        "log -p must keep default funcname for plain.txt:\n{log_x_str}"
    );

    // 2. Fallback to `diff.mycustom.funcname`.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.xfuncname"], repo),
        "unset xfuncname",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.funcname", "^  == .* ==$"],
            repo,
        ),
        "set funcname",
    );
    let log_f = run_libra_command(&["log", "-p", "-1"], repo);
    assert_cli_success(&log_f, "log -p -1 with funcname");
    assert!(
        String::from_utf8_lossy(&log_f.stdout).contains("@@   == BLOCK One ==\n"),
        "log -p must honor funcname fallback:\n{}",
        String::from_utf8_lossy(&log_f.stdout)
    );

    // 3. `-c diff.mycustom.xfuncname=...` override.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.funcname"], repo),
        "unset funcname",
    );
    let log_cli = run_libra_command(
        &[
            "-c",
            "diff.mycustom.xfuncname=^  == .* ==$",
            "log",
            "-p",
            "-1",
        ],
        repo,
    );
    assert_cli_success(&log_cli, "log -p -1 with -c xfuncname");
    assert!(
        String::from_utf8_lossy(&log_cli.stdout).contains("@@   == BLOCK One ==\n"),
        "log -p must honor -c xfuncname:\n{}",
        String::from_utf8_lossy(&log_cli.stdout)
    );
}

fn lsd_run_git_at(dir: &std::path::Path, args: &[&str], ts: i64) -> std::process::Output {
    let date = format!("{ts} +0000");
    std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .expect("run host git")
}

fn lsd_run_git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    lsd_run_git_at(dir, args, 1700000000)
}

fn lsd_init_pair() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    use super::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let lp = work.path().join("libra");
    let gp = work.path().join("git");
    std::fs::create_dir_all(&lp).expect("mkdir lp");
    std::fs::create_dir_all(&gp).expect("mkdir gp");

    assert_cli_success(&run_libra_command(&["init"], &lp), "libra init");
    run_libra_command(&["config", "set", "user.name", "Tester"], &lp);
    run_libra_command(&["config", "set", "user.email", "tester@example.com"], &lp);
    assert!(
        lsd_run_git(&gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    (work, lp, gp)
}

/// Before Git 2.54 (86e986f166), -L bypassed the diff pipeline. Use
/// the exact stdout captured with Git 2.56.0.windows.1 on those Windows
/// hosts. Recheck the fixture against live Git on current Windows hosts.
fn line_log_expected(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let git = lsd_run_git(dir, args);
    let legacy = super::windows_git_before(2, 54);
    if legacy
        && args.iter().any(|arg| {
            matches!(
                *arg,
                "--raw" | "--name-only" | "--name-status" | "--summary"
            )
        })
    {
        assert_eq!(git.status.code(), Some(128), "git {args:?}: {git:?}");
        assert!(git.stdout.is_empty());
        assert_eq!(
            git.stderr,
            b"fatal: -L does not yet support diff formats besides -p and -s\n"
        );
    } else {
        assert!(git.status.success(), "git {args:?}: {git:?}");
    }
    if cfg!(windows) {
        let cases: std::collections::BTreeMap<String, String> =
            serde_json::from_str(include_str!("../fixtures/git-2.56/line-log.json")).unwrap();
        let expected = cases[&args.join(" ")].as_bytes();
        if legacy {
            return expected.to_vec();
        }
        assert_eq!(git.stdout, expected, "Git fixture drift for {args:?}");
    }
    git.stdout
}

#[test]
fn log_diff_format_options_and_summary_with_line_log_tc1749_tc1794() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 1;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    let v2 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 10;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v1).expect("write file.c v1");
        std::fs::write(dir.join("other.txt"), "other1\n").expect("write other v1");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], &lp),
        "commit v1",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "root"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v2).expect("write file.c v2");
        std::fs::write(dir.join("other.txt"), "other2\n").expect("write other v2");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "mod func2", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "mod func2"])
            .status
            .success()
    );

    // AC1 (TC-1752..TC-1755): `-L` combined with unsupported diff formats fails
    // BEFORE path resolution with exit 128 and Git's exact diagnostic.
    for bad_flag in [
        "--stat",
        "--numstat",
        "--shortstat",
        "--dirstat",
        "--dirstat-by-file",
        "--patch-with-stat",
    ] {
        let res = run_libra_command(&["log", "-L1,2:nonexistent.c", bad_flag], &lp);
        assert_eq!(res.status.code(), Some(128), "{bad_flag} must exit 128");
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(stderr.contains("LBR-CLI-002"), "{bad_flag}: {stderr}");
        assert!(
            stderr.contains("-L does not yet support the requested diff format"),
            "{bad_flag} wording: {stderr}"
        );
    }
    // `-s` clears an earlier `--stat` so `-L --stat -s` succeeds.
    let cancelled = run_libra_command(
        &["log", "-L:func2:file.c", "--stat", "-s", "--format=%s"],
        &lp,
    );
    assert_cli_success(&cancelled, "-L --stat -s");
    assert_eq!(
        String::from_utf8_lossy(&cancelled.stdout),
        "mod func2\nroot\n"
    );

    // AC2 (TC-1749..TC-1751): `-L` scopes `--raw`, `--raw --no-abbrev`,
    // `--name-only`, `--name-status`, and `--summary` to `file.c` (including root
    // commit, with no spurious leading blank line and no `diff --git`/`@@` lines).
    for (label, args) in [
        (
            "TC-1749 -L --raw --format=",
            vec!["log", "-L:func2:file.c", "--raw", "--format="],
        ),
        (
            "TC-1749 -L --raw --no-abbrev --format=",
            vec![
                "log",
                "-L:func2:file.c",
                "--raw",
                "--no-abbrev",
                "--format=",
            ],
        ),
        (
            "TC-1750 -L --name-only --format=",
            vec!["log", "-L:func2:file.c", "--name-only", "--format="],
        ),
        (
            "TC-1751 -L --name-status --format=",
            vec!["log", "-L:func2:file.c", "--name-status", "--format="],
        ),
        (
            "TC-1794 -L --summary --format=",
            vec!["log", "-L:func2:file.c", "--summary", "--format="],
        ),
    ] {
        let l = run_libra_command(&args, &lp);
        let g = line_log_expected(&gp, &args);
        assert_cli_success(&l, label);
        let l_out = String::from_utf8_lossy(&l.stdout);
        assert_eq!(l.stdout, g, "{label} must match Git byte-for-byte");
        assert!(
            !l_out.contains("other.txt"),
            "{label} leaked other.txt:\n{l_out}"
        );
        assert!(
            !l_out.contains("diff --git"),
            "{label} must not emit patch:\n{l_out}"
        );
    }

    // AC3: `log -1 --summary` on modify-only commit emits no summary lines,
    // while `log --summary --format=` emits ` create mode 100644 ...` for root.
    let mod_sum = run_libra_command(&["log", "-1", "--summary", "--format="], &lp);
    assert_cli_success(&mod_sum, "modify-only --summary");
    assert!(
        mod_sum.stdout.is_empty(),
        "modify-only commit summary must be empty, got:\n{}",
        String::from_utf8_lossy(&mod_sum.stdout)
    );
    let root_sum = run_libra_command(&["log", "--summary", "--format="], &lp);
    assert_cli_success(&root_sum, "root --summary");
    let g_root_sum = lsd_run_git(&gp, &["log", "--summary", "--format="]);
    assert_eq!(
        String::from_utf8_lossy(&root_sum.stdout),
        String::from_utf8_lossy(&g_root_sum.stdout),
        "log --summary must match Git byte-for-byte"
    );
}

#[test]
fn log_word_diff_with_line_log_no_prefix_and_root_tc1765_tc1776() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 1;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    let v2 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 10;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v1).expect("write v1");
        std::fs::write(dir.join("other.txt"), "old_word\n").expect("write other v1");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], &lp),
        "commit v1",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "root"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v2).expect("write v2");
        std::fs::write(dir.join("other.txt"), "new_word\n").expect("write other v2");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "edit func2", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "edit func2"])
            .status
            .success()
    );

    // TC-1765 & TC-1776: `-L` composes with `--word-diff`, `--word-diff-regex`,
    // and root commits, matching Git byte-for-byte with `{+`/`+}` markers and
    // zero line-level `+`/`-` lines.
    for (label, args) in [
        (
            "TC-1765 -L --word-diff",
            vec!["log", "-L:func2:file.c", "--word-diff", "--format="],
        ),
        (
            "TC-1776 -L --word-diff --word-diff-regex",
            vec![
                "log",
                "-L:func2:file.c",
                "--word-diff",
                "--word-diff-regex=[a-zA-Z0-9_]+",
                "--format=",
            ],
        ),
        (
            "-L --word-diff --no-prefix",
            vec![
                "log",
                "-L:func2:file.c",
                "--word-diff",
                "--no-prefix",
                "--format=",
            ],
        ),
    ] {
        let l = run_libra_command(&args, &lp);
        let g = line_log_expected(&gp, &args);
        assert_cli_success(&l, label);
        let l_out = String::from_utf8_lossy(&l.stdout);
        assert_eq!(l.stdout, g, "{label} must match Git byte-for-byte");
        assert!(
            l_out.contains("{+") && l_out.contains("+}"),
            "{label} markers:\n{l_out}"
        );
        assert!(
            !l_out.contains("other.txt"),
            "{label} leaked other.txt:\n{l_out}"
        );
        for line in l_out.lines() {
            if line.starts_with("+++ ") || line.starts_with("--- ") {
                continue;
            }
            assert!(
                !line.starts_with('+') && !line.starts_with('-'),
                "{label} must not emit line-level +/- line: {line:?}\nfull:\n{l_out}"
            );
        }
    }

    // Root commit `--word-diff` and `--no-prefix` without `-L`.
    let root_wd = run_libra_command(
        &[
            "log",
            "-p",
            "--word-diff",
            "--no-prefix",
            "--format=",
            "HEAD~1",
        ],
        &lp,
    );
    assert_cli_success(&root_wd, "root --word-diff --no-prefix");
    let root_wd_out = String::from_utf8_lossy(&root_wd.stdout);
    assert!(
        root_wd_out.contains("diff --git file.c file.c"),
        "{root_wd_out}"
    );
    assert!(root_wd_out.contains("{+old_word+}"), "{root_wd_out}");

    // `--color-words` with `-L` and `--color=always` emits ANSI word colors.
    let cw = run_libra_command(
        &[
            "log",
            "-L:func2:file.c",
            "--color-words",
            "--color=always",
            "--format=",
            "-1",
        ],
        &lp,
    );
    assert_cli_success(&cw, "-L --color-words");
    let cw_out = String::from_utf8_lossy(&cw.stdout);
    assert!(
        cw_out.contains("\x1b[31m") && cw_out.contains("\x1b[32m"),
        "expected ANSI word colors:\n{cw_out:?}"
    );
}

#[test]
fn log_diff_output_options_indicators_full_diff_and_line_log_tc1766_tc3475() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 1;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    let v2 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 10;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    let v3_ws = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int   a  =  10;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v1).expect("write v1");
        std::fs::write(dir.join("extra.txt"), "e1\n").expect("write extra1");
        std::fs::write(dir.join("multi.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n")
            .expect("write multi1");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &lp),
        "commit c1",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v2).expect("write v2");
        std::fs::write(dir.join("extra.txt"), "e2\n").expect("write extra2");
        std::fs::write(dir.join("multi.txt"), "1x\n2\n3\n4\n5\n6\n7\n8\n9\n10x\n")
            .expect("write multi2");
        std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02hello\x00").expect("write bin");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &lp),
        "commit c2",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v3_ws).expect("write v3_ws");
    }
    assert_cli_success(&run_libra_command(&["add", "file.c"], &lp), "add v3_ws");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-ws", "--no-verify"], &lp),
        "commit c3",
    );
    assert!(lsd_run_git(&gp, &["add", "file.c"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c3-ws"])
            .status
            .success()
    );

    // TC-1766 (`-L --no-prefix`), TC-1767 (`-L --full-index`), TC-1768 (`-L -w`),
    // TC-1780 (`-L --output-indicator-*`), and `--line-prefix` all match Git.
    for (label, args) in [
        (
            "TC-1766 -L --no-prefix",
            vec!["log", "-L:func2:file.c", "--no-prefix", "--format="],
        ),
        (
            "TC-1767 -L --full-index",
            vec!["log", "-L:func2:file.c", "--full-index", "--format="],
        ),
        (
            "TC-1780 -L --output-indicator-*",
            vec![
                "log",
                "-L:func2:file.c",
                "--output-indicator-new=>",
                "--output-indicator-old=<",
                "--output-indicator-context=.",
                "--format=",
            ],
        ),
    ] {
        let l = run_libra_command(&args, &lp);
        let g = line_log_expected(&gp, &args);
        assert_cli_success(&l, label);
        assert_eq!(l.stdout, g, "{label} must match Git byte-for-byte");
    }

    // `--line-prefix` prepends the prefix to every output line (both `-L` and `-p --oneline`).
    let l_lp = run_libra_command(
        &["log", "-L:func2:file.c", "--line-prefix=> ", "--format="],
        &lp,
    );
    assert_cli_success(&l_lp, "-L --line-prefix");
    let g_base = line_log_expected(&gp, &["log", "-L:func2:file.c", "--format="]);
    let expected_lp: String = String::from_utf8_lossy(&g_base)
        .split_inclusive('\n')
        .map(|line| format!("> {line}"))
        .collect();
    assert_eq!(
        String::from_utf8_lossy(&l_lp.stdout),
        expected_lp,
        "-L --line-prefix must prepend '> ' to every line of the -L patch"
    );
    let l_oneline_lp =
        run_libra_command(&["log", "-1", "--oneline", "-p", "--line-prefix=> "], &lp);
    assert_cli_success(&l_oneline_lp, "log --oneline -p --line-prefix");
    let l_oneline_str = String::from_utf8_lossy(&l_oneline_lp.stdout);
    assert!(
        !l_oneline_str.is_empty() && l_oneline_str.lines().all(|line| line.starts_with("> ")),
        "every line of log --oneline -p --line-prefix must start with '> ':\n{l_oneline_str}"
    );

    // TC-1768: `-L -w` suppresses the whitespace-only hunk from `c3-ws`.
    let l_w = run_libra_command(&["log", "-L:func2:file.c", "-w", "--format=", "-1"], &lp);
    assert_cli_success(&l_w, "TC-1768 -L -w");
    assert!(
        l_w.stdout.is_empty(),
        "TC-1768 -w must suppress whitespace-only hunk, got:\n{}",
        String::from_utf8_lossy(&l_w.stdout)
    );

    // `--binary` emits `GIT binary patch` for `bin.dat`.
    let l_bin = run_libra_command(&["log", "-p", "--binary", "-1", "HEAD~1"], &lp);
    assert_cli_success(&l_bin, "log --binary");
    let l_bin_out = String::from_utf8_lossy(&l_bin.stdout);
    assert!(
        l_bin_out.contains("GIT binary patch\n"),
        "log --binary must emit GIT binary patch:\n{l_bin_out}"
    );

    // `--inter-hunk-context=5` fuses the two hunks of `multi.txt` into one.
    let l_ihc = run_libra_command(
        &[
            "log",
            "-p",
            "-U1",
            "--inter-hunk-context=8",
            "--format=",
            "-1",
            "HEAD~1",
            "--",
            "multi.txt",
        ],
        &lp,
    );
    let g_ihc = lsd_run_git(
        &gp,
        &[
            "log",
            "-p",
            "-U1",
            "--inter-hunk-context=8",
            "--format=",
            "-1",
            "HEAD~1",
            "--",
            "multi.txt",
        ],
    );
    assert_cli_success(&l_ihc, "log --inter-hunk-context");
    assert!(g_ihc.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_ihc.stdout),
        String::from_utf8_lossy(&g_ihc.stdout),
        "log --inter-hunk-context must match Git byte-for-byte"
    );

    // TC-3475 (`t6012#28`): `--full-diff` selects commits touching `extra.txt`
    // (skipping `c3-ws`) while printing the full commit diff (including `file.c`).
    let l_fd = run_libra_command(
        &["log", "-p", "--format=%s", "--full-diff", "--", "extra.txt"],
        &lp,
    );
    assert_cli_success(&l_fd, "TC-3475 log --full-diff");
    let l_fd_out = String::from_utf8_lossy(&l_fd.stdout);
    assert!(
        !l_fd_out.contains("c3-ws"),
        "c3-ws must be excluded:\n{l_fd_out}"
    );
    assert!(
        l_fd_out.contains("diff --git a/extra.txt b/extra.txt")
            && l_fd_out.contains("diff --git a/file.c b/file.c"),
        "--full-diff must render all files in selected commits:\n{l_fd_out}"
    );

    // TC-1792: `-L --full-diff` stays rejected pre-path with exit 128.
    let fd_err = run_libra_command(&["log", "-L1,1:nonexistent.c", "--full-diff"], &lp);
    assert_eq!(fd_err.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&fd_err.stderr)
            .contains("-L does not yet support the requested diff format")
    );
}

#[test]
fn log_find_object_abbrev_existence_type_and_line_log_tc1772() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("a.txt"), "line1\nline2\n").expect("write a");
    }
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &lp), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1-add", "--no-verify"], &lp),
        "commit c1",
    );
    assert!(lsd_run_git(&gp, &["add", "a.txt"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c1-add"])
            .status
            .success()
    );

    let c1_commit = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &lp).stdout)
        .trim()
        .to_string();
    let blob1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a.txt"], &lp).stdout)
            .trim()
            .to_string();
    let tree1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], &lp).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "annotated tag"], &lp),
        "create annotated tag",
    );
    let tag_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "v1"], &lp).stdout)
        .trim()
        .to_string();

    // Rename a.txt -> b.txt (exact rename), then edit on side branch and merge.
    assert_cli_success(&run_libra_command(&["mv", "a.txt", "b.txt"], &lp), "mv");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2-rename", "--no-verify"], &lp),
        "commit c2",
    );
    assert!(lsd_run_git(&gp, &["mv", "a.txt", "b.txt"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c2-rename"])
            .status
            .success()
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &lp),
        "switch side",
    );
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "-b", "side"])
            .status
            .success()
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("b.txt"), "line1-side\nline2\n").expect("write b side");
    }
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &lp), "add b side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-side", "--no-verify"], &lp),
        "commit c3",
    );
    assert!(lsd_run_git(&gp, &["add", "b.txt"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c3-side"])
            .status
            .success()
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], &lp), "switch main");
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "main"])
            .status
            .success()
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("other.txt"), "main-only\n").expect("write other");
    }
    assert_cli_success(&run_libra_command(&["add", "other.txt"], &lp), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-main", "--no-verify"], &lp),
        "commit c3-main",
    );
    assert!(lsd_run_git(&gp, &["add", "other.txt"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c3-main"])
            .status
            .success()
    );

    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge-side", "--no-verify"], &lp),
        "merge side",
    );
    assert!(
        lsd_run_git(&gp, &["merge", "-q", "--no-ff", "side", "-m", "merge-side"])
            .status
            .success()
    );

    // AC1: abbreviated blob OID, abbreviated tree OID, and `HEAD:b.txt` spec work.
    let abbrev_blob = &blob1[..7];
    let abbrev_out = run_libra_command(
        &[
            "log",
            "--format=%s",
            &format!("--find-object={abbrev_blob}"),
        ],
        &lp,
    );
    assert_cli_success(&abbrev_out, "abbreviated blob --find-object");
    let abbrev_str = String::from_utf8_lossy(&abbrev_out.stdout);
    assert!(
        abbrev_str.contains("c1-add")
            && abbrev_str.contains("c2-rename")
            && abbrev_str.contains("c3-side"),
        "abbreviated blob hits:\n{abbrev_str}"
    );
    assert!(
        !abbrev_str.contains("merge-side"),
        "clean merge must not match unchanged side blob:\n{abbrev_str}"
    );

    let abbrev_tree = &tree1[..7];
    let tree_out = run_libra_command(
        &[
            "log",
            "--format=%s",
            &format!("--find-object={abbrev_tree}"),
        ],
        &lp,
    );
    assert_cli_success(&tree_out, "abbreviated tree --find-object");
    assert!(
        String::from_utf8_lossy(&tree_out.stdout).contains("c1-add"),
        "tree hit: {}",
        String::from_utf8_lossy(&tree_out.stdout)
    );

    let spec_out = run_libra_command(&["log", "--format=%s", "--find-object=HEAD:b.txt"], &lp);
    assert_cli_success(&spec_out, "HEAD:b.txt --find-object");
    assert_eq!(String::from_utf8_lossy(&spec_out.stdout), "c3-side\n");

    // AC2: nonexistent full OID, nonexistent spec, commit OID, and tag OID all fail
    // with exit 128, LBR-CLI-003, and `unable to resolve`.
    let missing_oid = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    for bad_spec in [missing_oid, "HEAD:missing.txt", &c1_commit, &tag_oid] {
        let res = run_libra_command(
            &["log", "--format=%s", &format!("--find-object={bad_spec}")],
            &lp,
        );
        assert_eq!(res.status.code(), Some(128), "{bad_spec} must exit 128");
        let stderr = String::from_utf8_lossy(&res.stderr);
        assert!(stderr.contains("LBR-CLI-003"), "{bad_spec}: {stderr}");
        assert!(
            stderr.contains(&format!("unable to resolve '{bad_spec}'")),
            "{bad_spec} wording: {stderr}"
        );
    }

    // AC3 (TC-1772 / t4211#70,#73): `-L 1,1:b.txt --find-object=<oid>` across
    // merges and renames matches host Git byte-for-byte.
    let g_blob1 = String::from_utf8_lossy(&lsd_run_git(&gp, &["rev-parse", "HEAD~3:a.txt"]).stdout)
        .trim()
        .to_string();
    let l_line_obj = run_libra_command(
        &[
            "log",
            "--format=%s",
            "--no-patch",
            "-L",
            "1,1:b.txt",
            &format!("--find-object={blob1}"),
        ],
        &lp,
    );
    let g_line_obj = lsd_run_git(
        &gp,
        &[
            "log",
            "--format=%s",
            "--no-patch",
            "-L",
            "1,1:b.txt",
            &format!("--find-object={g_blob1}"),
        ],
    );
    assert_cli_success(&l_line_obj, "TC-1772 -L --find-object");
    assert!(g_line_obj.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_line_obj.stdout),
        String::from_utf8_lossy(&g_line_obj.stdout),
        "TC-1772 -L --find-object across rename & merge must match Git"
    );
}

#[test]
fn log_diff_reverse_modified_add_delete_and_line_log_tc1781() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 1;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    let v2 = concat!(
        "int func1(void) {\n",
        "    return 1;\n",
        "}\n",
        "\n",
        "int func2(void) {\n",
        "    int a = 10;\n",
        "    int b = 2;\n",
        "    return a + b;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v1).expect("write file.c v1");
        std::fs::write(dir.join("del.txt"), "gone\n").expect("write del.txt");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], &lp),
        "commit root",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "root"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v2).expect("write file.c v2");
        std::fs::write(dir.join("added.txt"), "fresh\n").expect("write added.txt");
    }
    assert_cli_success(&run_libra_command(&["rm", "del.txt"], &lp), "rm del");
    assert_cli_success(
        &run_libra_command(&["add", "file.c", "added.txt"], &lp),
        "add v2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "mod-add-del", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(lsd_run_git(&gp, &["rm", "-q", "del.txt"]).status.success());
    assert!(
        lsd_run_git(&gp, &["add", "file.c", "added.txt"])
            .status
            .success()
    );
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "mod-add-del"])
            .status
            .success()
    );

    // AC1: `-R -p` swaps diff inputs so modified hunks emit `-new` BEFORE `+old`,
    // added files become `deleted file mode` (`+++ /dev/null`), and deleted files
    // become `new file mode` (`--- /dev/null`) — matching Git byte-for-byte.
    let l_rev = run_libra_command(&["log", "-R", "-p", "-1", "--format="], &lp);
    let g_rev = lsd_run_git(&gp, &["log", "-R", "-p", "-1", "--format="]);
    assert_cli_success(&l_rev, "log -R -p -1");
    assert!(g_rev.status.success());
    let l_rev_out = String::from_utf8_lossy(&l_rev.stdout);
    let g_rev_out = String::from_utf8_lossy(&g_rev.stdout);
    assert_eq!(
        l_rev_out, g_rev_out,
        "log -R -p -1 must match Git byte-for-byte"
    );
    assert!(
        l_rev_out.contains("-    int a = 10;\n+    int a = 1;\n"),
        "modified hunk must emit -new before +old:\n{l_rev_out}"
    );
    assert!(
        l_rev_out.contains("diff --git b/added.txt a/added.txt\ndeleted file mode 100644")
            && l_rev_out.contains("+++ /dev/null"),
        "added file reversed must be deleted file mode:\n{l_rev_out}"
    );
    assert!(
        l_rev_out.contains("diff --git b/del.txt a/del.txt\nnew file mode 100644")
            && l_rev_out.contains("--- /dev/null"),
        "deleted file reversed must be new file mode:\n{l_rev_out}"
    );

    // Root commit with `-R -p` reverses additions into deletions matching Git.
    let l_root_rev = run_libra_command(&["log", "-R", "-p", "-1", "--format=", "HEAD~1"], &lp);
    let g_root_rev = lsd_run_git(&gp, &["log", "-R", "-p", "-1", "--format=", "HEAD~1"]);
    assert_cli_success(&l_root_rev, "log -R -p root");
    assert!(g_root_rev.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_root_rev.stdout),
        String::from_utf8_lossy(&g_root_rev.stdout),
        "log -R -p root must match Git byte-for-byte"
    );

    // AC2 (TC-1781 / t4211#79): `-L:func2:file.c -R --format= -1` matches Git byte-for-byte.
    let l_lr = run_libra_command(&["log", "-L:func2:file.c", "-R", "--format=", "-1"], &lp);
    let g_lr = line_log_expected(&gp, &["log", "-L:func2:file.c", "-R", "--format=", "-1"]);
    assert_cli_success(&l_lr, "TC-1781 -L -R");
    assert_eq!(
        l_lr.stdout, g_lr,
        "TC-1781 -L -R must match Git byte-for-byte"
    );
}

#[test]
fn log_color_moved_zebra_blocks_dimmed_and_no_ws_tc1782() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int bigfunc(void) {\n",
        "    int alpha_moved_statement_0123456789 = 1;\n",
        "    int alpha_moved_second_0123456789 = 2;\n",
        "    int bravo_moved_statement_9876543210 = 3;\n",
        "    int bravo_moved_second_9876543210 = 4;\n",
        "    int keep_one = 10;\n",
        "    int keep_two = 20;\n",
        "    return keep_one + keep_two;\n",
        "}\n",
    );
    // Move alpha & bravo blocks below keep lines with altered spacing.
    let v2 = concat!(
        "int bigfunc(void) {\n",
        "    int keep_one = 10;\n",
        "    int keep_two = 20;\n",
        "        int bravo_moved_statement_9876543210 = 3;\n",
        "        int bravo_moved_second_9876543210 = 4;\n",
        "        int alpha_moved_statement_0123456789 = 1;\n",
        "        int alpha_moved_second_0123456789 = 2;\n",
        "    return keep_one + keep_two;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("big.c"), v1).expect("write big.c v1");
    }
    assert_cli_success(&run_libra_command(&["add", "big.c"], &lp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], &lp),
        "commit v1",
    );
    assert!(lsd_run_git(&gp, &["add", "big.c"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "v1"])
            .status
            .success()
    );

    for dir in [&lp, &gp] {
        std::fs::write(dir.join("big.c"), v2).expect("write big.c v2");
    }
    assert_cli_success(&run_libra_command(&["add", "big.c"], &lp), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], &lp),
        "commit v2",
    );
    assert!(lsd_run_git(&gp, &["add", "big.c"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "v2"])
            .status
            .success()
    );

    // TC-1782 (t4211#81): `-L:bigfunc:big.c --color-moved=zebra
    // --color-moved-ws=ignore-all-space --color=always --format= -1` emits
    // BOLD;MAGENTA (`\x1b[1;35m`) and BOLD;CYAN (`\x1b[1;36m`) matching Git.
    let tc1782_args = [
        "log",
        "-L:bigfunc:big.c",
        "--color-moved=zebra",
        "--color-moved-ws=ignore-all-space",
        "--color=always",
        "--format=",
        "-1",
    ];
    let l_zebra = run_libra_command(&tc1782_args, &lp);
    let g_zebra = line_log_expected(&gp, &tc1782_args);
    assert_cli_success(&l_zebra, "TC-1782 -L --color-moved=zebra");
    let l_zebra_out = String::from_utf8_lossy(&l_zebra.stdout);
    assert!(
        l_zebra_out.contains("\x1b[1;35m") && l_zebra_out.contains("\x1b[1;36m"),
        "expected BOLD;MAGENTA and BOLD;CYAN:\n{l_zebra_out:?}"
    );
    assert_eq!(
        l_zebra.stdout, g_zebra,
        "TC-1782 -L --color-moved=zebra must match Git byte-for-byte"
    );

    // `blocks` vs `dimmed-zebra` produce distinct ANSI colors matching Git.
    for mode in ["blocks", "dimmed-zebra"] {
        let flag = format!("--color-moved={mode}");
        let args = [
            "log",
            "-L:bigfunc:big.c",
            &flag,
            "--color-moved-ws=ignore-all-space",
            "--color=always",
            "--format=",
            "-1",
        ];
        let l = run_libra_command(&args, &lp);
        let g = line_log_expected(&gp, &args);
        assert_cli_success(&l, &format!("-L {flag}"));
        assert_eq!(l.stdout, g, "log -L {flag} must match Git byte-for-byte");
    }

    // `--no-color-moved-ws` cancels earlier `--color-moved-ws=ignore-all-space`,
    // and a later `--color-moved-ws=ignore-all-space` re-enables it.
    let no_ws = run_libra_command(
        &[
            "log",
            "-L:bigfunc:big.c",
            "--color-moved=zebra",
            "--color-moved-ws=ignore-all-space",
            "--no-color-moved-ws",
            "--color=always",
            "--format=",
            "-1",
        ],
        &lp,
    );
    assert_cli_success(&no_ws, "log --no-color-moved-ws");
    let no_ws_out = String::from_utf8_lossy(&no_ws.stdout);
    assert!(
        !no_ws_out.contains("\x1b[1;35m") && !no_ws_out.contains("\x1b[1;36m"),
        "--no-color-moved-ws must disable ignore-all-space:\n{no_ws_out:?}"
    );
    let reenabled = run_libra_command(
        &[
            "log",
            "-L:bigfunc:big.c",
            "--color-moved=zebra",
            "--no-color-moved-ws",
            "--color-moved-ws=ignore-all-space",
            "--color=always",
            "--format=",
            "-1",
        ],
        &lp,
    );
    assert_cli_success(&reenabled, "log --no-color-moved-ws then --color-moved-ws");
    assert_eq!(
        String::from_utf8_lossy(&reenabled.stdout),
        l_zebra_out,
        "later --color-moved-ws must override earlier --no-color-moved-ws"
    );
}

#[test]
fn log_diff_filter_per_file_line_log_and_diagnostics_tc1789_tc1790() {
    use super::{assert_cli_success, run_libra_command};

    let (_work, lp, gp) = lsd_init_pair();
    let v1 = concat!(
        "int func2(void) {\n",
        "    int a = 1;\n",
        "    return a;\n",
        "}\n",
    );
    let v2 = concat!(
        "int func2(void) {\n",
        "    int a = 2;\n",
        "    return a;\n",
        "}\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("other.txt"), "o1\n").expect("write other1");
        std::fs::write(dir.join("b.txt"), "b1\n").expect("write b1");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1-base", "--no-verify"], &lp),
        "commit c1",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c1-base"])
            .status
            .success()
    );

    // c2 adds `file.c` AND modifies `other.txt`: `-L:func2:file.c --diff-filter=M`
    // MUST exclude c2 because `file.c` itself was Added (`A`), NOT Modified!
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v1).expect("write file.c v1");
        std::fs::write(dir.join("other.txt"), "o2\n").expect("write other2");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2-add-filec", "--no-verify"], &lp),
        "commit c2",
    );
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c2-add-filec"])
            .status
            .success()
    );

    // c3 modifies `file.c` AND deletes `b.txt`: per-file filtering with
    // `--diff-filter=M` must show ONLY `file.c` and omit `b.txt` across ALL formats.
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file.c"), v2).expect("write file.c v2");
    }
    assert_cli_success(&run_libra_command(&["rm", "b.txt"], &lp), "rm b");
    assert_cli_success(&run_libra_command(&["add", "file.c"], &lp), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3-mod-filec-del-b", "--no-verify"], &lp),
        "commit c3",
    );
    assert!(lsd_run_git(&gp, &["rm", "-q", "b.txt"]).status.success());
    assert!(lsd_run_git(&gp, &["add", "file.c"]).status.success());
    assert!(
        lsd_run_git(&gp, &["commit", "-q", "-m", "c3-mod-filec-del-b"])
            .status
            .success()
    );

    // AC2: per-file filtering across `--name-status`, `--name-only`, `-p`,
    // `--stat`, `--shortstat`, `--raw`, `--numstat`, and `--summary`.
    for flag in [
        "--name-status",
        "--name-only",
        "-p",
        "--stat",
        "--raw",
        "--numstat",
    ] {
        let out = run_libra_command(&["log", "-1", "--diff-filter=M", flag], &lp);
        assert_cli_success(&out, &format!("log --diff-filter=M {flag}"));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("file.c"), "{flag} missing file.c:\n{text}");
        assert!(
            !text.contains("b.txt"),
            "{flag} leaked deleted b.txt:\n{text}"
        );
    }
    let ns_m = run_libra_command(
        &["log", "-1", "--diff-filter=M", "--name-status", "--format="],
        &lp,
    );
    assert_cli_success(&ns_m, "log --diff-filter=M --name-status");
    assert_eq!(String::from_utf8_lossy(&ns_m.stdout), "M\tfile.c\n");

    let sum_m = run_libra_command(
        &["log", "-1", "--diff-filter=M", "--summary", "--format="],
        &lp,
    );
    assert_cli_success(&sum_m, "log --diff-filter=M --summary");
    assert!(
        sum_m.stdout.is_empty(),
        "deleted b.txt must be filtered out of --summary:\n{}",
        String::from_utf8_lossy(&sum_m.stdout)
    );

    // AC3 (TC-1789 / TC-1790 / t4211#90,#91): `-L` + `--diff-filter=M` / `=A`
    // filters against the `-L`-traced file (NOT the full commit diff), matching Git.
    for filter_flag in ["--diff-filter=M", "--diff-filter=A"] {
        let args = [
            "log",
            "-L:func2:file.c",
            filter_flag,
            "--format=%s",
            "--no-patch",
        ];
        let l = run_libra_command(&args, &lp);
        let g = line_log_expected(&gp, &args);
        assert_cli_success(&l, &format!("-L {filter_flag}"));
        assert_eq!(
            l.stdout, g,
            "TC-1789/1790 -L {filter_flag} must match Git byte-for-byte"
        );
    }

    // AC1: exact Git diagnostics for unknown change classes and hyphen values.
    let bogus = run_libra_command(&["log", "--diff-filter=bogus"], &lp);
    assert_eq!(bogus.status.code(), Some(129));
    let bogus_err = String::from_utf8_lossy(&bogus.stderr);
    assert!(bogus_err.contains("LBR-CLI-002"), "{bogus_err}");
    assert!(
        bogus_err.contains("unknown change class 'o' in --diff-filter=bogus"),
        "expected Git diagnostic, got: {bogus_err}"
    );

    let hyphen = run_libra_command(&["log", "--diff-filter", "--format=%s"], &lp);
    assert_eq!(hyphen.status.code(), Some(129));
    let hyphen_err = String::from_utf8_lossy(&hyphen.stderr);
    assert!(hyphen_err.contains("LBR-CLI-002"), "{hyphen_err}");
    assert!(
        hyphen_err.contains("unknown change class '-' in --diff-filter=--format=%s"),
        "expected Git hyphen diagnostic, got: {hyphen_err}"
    );
}

#[test]
fn log_cc_patch_stat_color_moved_matches_git_tc1169() {
    use super::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let (_work, lp, gp) = lsd_init_pair();
    let tick = std::cell::Cell::new(1700000000i64);
    let commit_both = |msg: &str| {
        let ts = tick.get() + 60;
        tick.set(ts);
        let date = format!("{ts} +0000");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                &lp,
                &[
                    ("GIT_AUTHOR_DATE", date.as_str()),
                    ("GIT_COMMITTER_DATE", date.as_str()),
                ],
            ),
            &format!("libra commit {msg}"),
        );
        assert!(
            lsd_run_git_at(&gp, &["commit", "-q", "-m", msg], ts)
                .status
                .success(),
            "git commit {msg}"
        );
    };

    let base_content = concat!(
        "alpha_moved_line_for_t4066_0123456789\n",
        "beta_moved_line_for_t4066_0123456789\n",
        "gamma_anchor_line_one\n",
        "delta_anchor_line_two\n",
        "epsilon_anchor_line_three\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file"), base_content).expect("write base");
    }
    assert_cli_success(&run_libra_command(&["add", "file"], &lp), "add base");
    assert!(lsd_run_git(&gp, &["add", "file"]).status.success());
    commit_both("base");

    // Side branch moves lines inside `file` and adds `side.txt`.
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], &lp), "side");
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "-b", "side"])
            .status
            .success()
    );
    let moved_content = concat!(
        "gamma_anchor_line_one\n",
        "delta_anchor_line_two\n",
        "epsilon_anchor_line_three\n",
        "alpha_moved_line_for_t4066_0123456789\n",
        "beta_moved_line_for_t4066_0123456789\n",
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("file"), moved_content).expect("write moved");
        std::fs::write(dir.join("side.txt"), "side\n").expect("write side.txt");
    }
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "add side");
    assert!(lsd_run_git(&gp, &["add", "."]).status.success());
    commit_both("side-move");

    // Main branch adds `main.txt` and merges `side` cleanly (no combined hunks).
    assert_cli_success(&run_libra_command(&["switch", "main"], &lp), "main");
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "main"])
            .status
            .success()
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("main.txt"), "main\n").expect("write main.txt");
    }
    assert_cli_success(&run_libra_command(&["add", "main.txt"], &lp), "add main");
    assert!(lsd_run_git(&gp, &["add", "main.txt"]).status.success());
    commit_both("main-add");

    let clean_ts = tick.get() + 60;
    tick.set(clean_ts);
    let clean_merge_date = format!("{clean_ts} +0000");
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "side", "-m", "clean-merge", "--no-verify"],
            &lp,
            &[
                ("GIT_AUTHOR_DATE", clean_merge_date.as_str()),
                ("GIT_COMMITTER_DATE", clean_merge_date.as_str()),
            ],
        ),
        "clean merge",
    );
    assert!(
        lsd_run_git_at(
            &gp,
            &["merge", "-q", "--no-ff", "side", "-m", "clean-merge"],
            clean_ts
        )
        .status
        .success()
    );

    // Non-trivial conflicting merge producing a `diff --cc` hunk on `conflict.txt`.
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("conflict.txt"), "orig\n").expect("write orig");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], &lp),
        "add orig",
    );
    assert!(lsd_run_git(&gp, &["add", "conflict.txt"]).status.success());
    commit_both("pre-conflict");

    assert_cli_success(&run_libra_command(&["switch", "-c", "side2"], &lp), "side2");
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "-b", "side2"])
            .status
            .success()
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("conflict.txt"), "side2-val\n").expect("write side2");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], &lp),
        "add side2",
    );
    assert!(lsd_run_git(&gp, &["add", "conflict.txt"]).status.success());
    commit_both("side2-edit");

    assert_cli_success(&run_libra_command(&["switch", "main"], &lp), "main2");
    assert!(
        lsd_run_git(&gp, &["checkout", "-q", "main"])
            .status
            .success()
    );
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("conflict.txt"), "main2-val\n").expect("write main2");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], &lp),
        "add main2",
    );
    assert!(lsd_run_git(&gp, &["add", "conflict.txt"]).status.success());
    commit_both("main2-edit");

    let _ = run_libra_command(&["merge", "side2", "-m", "evil-merge", "--no-verify"], &lp);
    let _ = lsd_run_git(&gp, &["merge", "-q", "--no-commit", "side2"]);
    for dir in [&lp, &gp] {
        std::fs::write(dir.join("conflict.txt"), "resolved-val\n").expect("write resolved");
    }
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], &lp),
        "add resolved",
    );
    assert!(lsd_run_git(&gp, &["add", "conflict.txt"]).status.success());
    commit_both("evil-merge");

    // TC-1169 (`t/t4066-diff-emit-delay.sh#2`): compare both `--color=never` and
    // `--color=always` against host Git 2.56.0 byte-for-byte.
    for color_arg in ["--color=never", "--color=always"] {
        let args = [
            "log",
            "--format=commit %s",
            "--cc",
            "-p",
            "--stat",
            "--color-moved",
            color_arg,
        ];
        let l = run_libra_command(&args, &lp);
        let g = lsd_run_git(&gp, &args);
        assert_cli_success(&l, &format!("TC-1169 {color_arg}"));
        assert!(g.status.success(), "git TC-1169 {color_arg}");
        let l_out = String::from_utf8_lossy(&l.stdout);
        let g_out = String::from_utf8_lossy(&g.stdout);
        assert_eq!(
            l_out, g_out,
            "TC-1169 log --format=\"commit %s\" --cc -p --stat --color-moved {color_arg} must match Git byte-for-byte"
        );
        // Clean merge must not emit a dangling blank line after its diffstat.
        assert!(
            !l_out.contains("1 deletion(-)\n\ncommit "),
            "clean merge must not emit dangling blank line:\n{l_out}"
        );
    }
}

/// LSD-07 (`#950`, TC-1715 / `t/t4202-log.sh#62`): valueless `log.decorate`
/// (via `-c log.decorate` and persisted SQLite/Redb config row) maps to
/// `short` decorations while `--pretty=raw` still suppresses config decoration
/// and explicit boolean spellings stay intact.
#[tokio::test]
async fn log_decorate_valueless_key_and_raw_suppression_tc1715() {
    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "main"], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "user.email",
    );
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");

    // 1. `-c log.decorate log --oneline` enables short decorations.
    let cli_deco = run_libra_command(&["-c", "log.decorate", "log", "--oneline"], p);
    assert_cli_success(&cli_deco, "-c log.decorate log --oneline");
    let cli_deco_out = String::from_utf8_lossy(&cli_deco.stdout);
    assert!(
        cli_deco_out.contains("(HEAD -> main, tag: v1) initial"),
        "valueless `-c log.decorate` must enable short decorations: {cli_deco_out}"
    );

    // 2. `--pretty=raw` suppresses config decoration, while explicit `--decorate=short` overrides it.
    let cli_raw = run_libra_command(&["-c", "log.decorate", "log", "--pretty=raw"], p);
    assert_cli_success(&cli_raw, "-c log.decorate log --pretty=raw");
    let cli_raw_out = String::from_utf8_lossy(&cli_raw.stdout);
    assert!(
        !cli_raw_out.contains("HEAD -> main") && !cli_raw_out.contains("tag: v1"),
        "--pretty=raw must suppress valueless log.decorate: {cli_raw_out}"
    );
    let cli_raw_explicit = run_libra_command(
        &[
            "-c",
            "log.decorate",
            "log",
            "--pretty=raw",
            "--decorate=short",
        ],
        p,
    );
    assert_cli_success(&cli_raw_explicit, "--pretty=raw --decorate=short");
    assert!(
        String::from_utf8_lossy(&cli_raw_explicit.stdout).contains("(HEAD -> main, tag: v1)"),
        "explicit --decorate=short must still decorate --pretty=raw"
    );

    // 3. Explicit boolean/named values via `-c` stay intact.
    for truthy in ["true", "yes", "on", "1", "short"] {
        let out = run_libra_command(
            &["-c", &format!("log.decorate={truthy}"), "log", "--oneline"],
            p,
        );
        assert_cli_success(&out, truthy);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("(HEAD -> main, tag: v1)"),
            "log.decorate={truthy} must enable short decorations"
        );
    }
    let full = run_libra_command(&["-c", "log.decorate=full", "log", "--oneline"], p);
    assert_cli_success(&full, "log.decorate=full");
    assert!(
        String::from_utf8_lossy(&full.stdout)
            .contains("(HEAD -> refs/heads/main, tag: refs/tags/v1)"),
        "log.decorate=full must render full ref names: {}",
        String::from_utf8_lossy(&full.stdout)
    );
    for falsy in ["false", "no", "off", "0", "invalid"] {
        let out = run_libra_command(
            &["-c", &format!("log.decorate={falsy}"), "log", "--oneline"],
            p,
        );
        assert_cli_success(&out, falsy);
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("HEAD ->"),
            "log.decorate={falsy} must disable decorations: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // 4. Persisted valueless `log.decorate` row (SQLite & pure-Redb) enables short decorations.
    let store = libra::storage::runtime::open_repo_config_store_read_write(&p.join(".libra"))
        .await
        .expect("open repo config store");
    libra::internal::config::ConfigKv::set_valueless_with_store(store.as_ref(), "log.decorate")
        .await
        .expect("seed valueless log.decorate");
    drop(store);

    let db_deco = run_libra_command(&["log", "--oneline"], p);
    assert_cli_success(&db_deco, "persisted valueless log.decorate");
    let db_deco_out = String::from_utf8_lossy(&db_deco.stdout);
    assert!(
        db_deco_out.contains("(HEAD -> main, tag: v1) initial"),
        "persisted valueless log.decorate must enable short decorations: {db_deco_out}"
    );
    let db_raw = run_libra_command(&["log", "--pretty=raw"], p);
    assert_cli_success(&db_raw, "persisted valueless log.decorate --pretty=raw");
    assert!(
        !String::from_utf8_lossy(&db_raw.stdout).contains("HEAD -> main"),
        "--pretty=raw must suppress persisted valueless log.decorate"
    );
}

/// LSD-08 (`#951`, TC-1716 / `t/t4202-log.sh#63`): valueless
/// `log.excludeDecoration` emits `error: missing value for 'log.excludeDecoration'`
/// once on stderr, exits 0, and leaves decorations unchanged, while explicit
/// empty string `log.excludeDecoration=` still excludes all non-HEAD refs.
#[tokio::test]
async fn log_exclude_decoration_valueless_diagnostic_tc1716() {
    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "main"], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "user.email",
    );
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");

    // 1. `-c log.excludeDecoration` (any casing) emits exact Git diagnostic once, exits 0, keeps decorations.
    for key in ["log.excludeDecoration", "log.excludedecoration"] {
        let out = run_libra_command(&["-c", key, "log", "--decorate=short", "--oneline"], p);
        assert_cli_success(&out, &format!("-c {key} log"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr, "error: missing value for 'log.excludeDecoration'\n",
            "exact Git missing-value diagnostic expected for {key}"
        );
        assert!(
            stdout.contains("(HEAD -> main, tag: v1) initial"),
            "decorations must stay unchanged for valueless {key}: {stdout}"
        );
    }

    // 2. Explicit empty string `log.excludeDecoration=` stays distinct (no error, excludes non-HEAD refs).
    let empty_out = run_libra_command(
        &[
            "-c",
            "log.excludeDecoration=",
            "log",
            "--decorate=short",
            "--oneline",
        ],
        p,
    );
    assert_cli_success(&empty_out, "-c log.excludeDecoration=");
    assert_eq!(String::from_utf8_lossy(&empty_out.stderr), "");
    assert!(
        String::from_utf8_lossy(&empty_out.stdout).contains("(HEAD) initial"),
        "empty log.excludeDecoration= must exclude non-HEAD refs: {}",
        String::from_utf8_lossy(&empty_out.stdout)
    );

    // 3. Sibling valid glob + valueless entry: valid glob still applies, valueless emits error once.
    let mixed = run_libra_command(
        &[
            "-c",
            "log.excludeDecoration=refs/tags/*",
            "-c",
            "log.excludeDecoration",
            "log",
            "--decorate=short",
            "--oneline",
        ],
        p,
    );
    assert_cli_success(&mixed, "mixed valid + valueless log.excludeDecoration");
    assert_eq!(
        String::from_utf8_lossy(&mixed.stderr),
        "error: missing value for 'log.excludeDecoration'\n"
    );
    let mixed_out = String::from_utf8_lossy(&mixed.stdout);
    assert!(
        mixed_out.contains("(HEAD -> main) initial") && !mixed_out.contains("tag: v1"),
        "sibling valid refs/tags/* exclusion must still apply: {mixed_out}"
    );

    // 4. `--decorate-refs` overrides `log.excludeDecoration`.
    let override_out = run_libra_command(
        &[
            "-c",
            "log.excludeDecoration=refs/tags/*",
            "-c",
            "log.excludeDecoration",
            "log",
            "--decorate=short",
            "--decorate-refs=refs/tags/*",
            "--oneline",
        ],
        p,
    );
    assert_cli_success(&override_out, "--decorate-refs precedence");
    assert!(
        String::from_utf8_lossy(&override_out.stdout).contains("tag: v1"),
        "--decorate-refs must take precedence over log.excludeDecoration"
    );

    // 5. Persisted valueless `log.excludeDecoration` in SQLite/Redb repo store.
    let store = libra::storage::runtime::open_repo_config_store_read_write(&p.join(".libra"))
        .await
        .expect("open repo config store");
    libra::internal::config::ConfigKv::add_valueless_with_store(
        store.as_ref(),
        "log.excludeDecoration",
    )
    .await
    .expect("seed valueless log.excludeDecoration");
    drop(store);

    let db_out = run_libra_command(&["log", "--decorate=short", "--oneline"], p);
    assert_cli_success(&db_out, "persisted valueless log.excludeDecoration");
    assert_eq!(
        String::from_utf8_lossy(&db_out.stderr),
        "error: missing value for 'log.excludeDecoration'\n"
    );
    assert!(
        String::from_utf8_lossy(&db_out.stdout).contains("(HEAD -> main, tag: v1) initial"),
        "persisted valueless entry must leave decorations unchanged"
    );
}

/// LSD-27 (`#1040`, TC-2368, TC-2395, TC-2409): `log -g --format=%gs` matches
/// host Git 2.56.0 across all 12 sub-tests (`--merge` & `--apply` × default &
/// `GIT_REFLOG_ACTION=my-reflog-action` × `--continue`, `--skip`, `--abort`),
/// plus cross-process `GIT_REFLOG_ACTION` behavior.
#[test]
fn log_walk_reflogs_rebase_messages_and_git_reflog_action_tc2368_tc2409() {
    let setup_pair = || {
        let dir = tempdir().expect("tempdir");
        let lp = dir.path().join("libra");
        let gp = dir.path().join("git");
        std::fs::create_dir_all(&lp).unwrap();
        std::fs::create_dir_all(&gp).unwrap();

        assert_cli_success(
            &run_libra_command(&["init", "--initial-branch", "main"], &lp),
            "libra init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Test"], &lp),
            "l name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "test@example.com"], &lp),
            "l email",
        );
        assert!(lsd_run_git(&gp, &["init", "-b", "main"]).status.success());
        assert!(
            lsd_run_git(&gp, &["config", "user.name", "Test"])
                .status
                .success()
        );
        assert!(
            lsd_run_git(&gp, &["config", "user.email", "test@example.com"])
                .status
                .success()
        );

        let commit_both = |file: &str, content: &str, msg: &str| {
            std::fs::write(lp.join(file), content).unwrap();
            std::fs::write(gp.join(file), content).unwrap();
            assert_cli_success(&run_libra_command(&["add", file], &lp), "l add");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", msg, "--no-verify"], &lp),
                "l commit",
            );
            assert!(lsd_run_git(&gp, &["add", file]).status.success());
            assert!(lsd_run_git(&gp, &["commit", "-m", msg]).status.success());
        };

        commit_both("f.txt", "base\n", "base");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], &lp),
            "l topic",
        );
        assert!(
            lsd_run_git(&gp, &["checkout", "-b", "topic"])
                .status
                .success()
        );
        commit_both("ok1.txt", "ok1\n", "pick-one");
        commit_both("f.txt", "topic-edit\n", "conflict-commit");
        commit_both("ok2.txt", "ok2\n", "pick-two");

        assert_cli_success(&run_libra_command(&["switch", "main"], &lp), "l main");
        assert!(lsd_run_git(&gp, &["checkout", "main"]).status.success());
        commit_both("f.txt", "main-edit\n", "main-change");

        assert_cli_success(&run_libra_command(&["switch", "topic"], &lp), "l topic2");
        assert!(lsd_run_git(&gp, &["checkout", "topic"]).status.success());
        (dir, lp, gp)
    };

    for mode in ["--merge", "--apply"] {
        for action_env in [None, Some("my-reflog-action")] {
            let env_pairs: Vec<(&str, &str)> = action_env
                .into_iter()
                .map(|v| ("GIT_REFLOG_ACTION", v))
                .collect();

            for op in ["continue", "skip", "abort"] {
                let (_dir, lp, gp) = setup_pair();

                let l_start =
                    run_libra_command_with_env(&["rebase", mode, "main"], &lp, &env_pairs);
                assert!(
                    !l_start.status.success(),
                    "libra conflict expected: {mode} {op}"
                );

                let mut g_cmd = std::process::Command::new("git");
                g_cmd
                    .current_dir(&gp)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_SYSTEM", "/dev/null")
                    .args(["rebase", mode, "main"]);
                for (k, v) in &env_pairs {
                    g_cmd.env(k, v);
                }
                let g_start = g_cmd.output().expect("git rebase start");
                assert!(
                    !g_start.status.success(),
                    "git conflict expected: {mode} {op}"
                );

                let (l_op, g_op) = match op {
                    "continue" => {
                        std::fs::write(lp.join("f.txt"), "resolved\n").unwrap();
                        std::fs::write(gp.join("f.txt"), "resolved\n").unwrap();
                        assert_cli_success(&run_libra_command(&["add", "f.txt"], &lp), "l add res");
                        assert!(lsd_run_git(&gp, &["add", "f.txt"]).status.success());
                        let l =
                            run_libra_command_with_env(&["rebase", "--continue"], &lp, &env_pairs);
                        let mut gc = std::process::Command::new("git");
                        gc.current_dir(&gp)
                            .env("GIT_CONFIG_GLOBAL", "/dev/null")
                            .env("GIT_CONFIG_SYSTEM", "/dev/null")
                            .env("GIT_EDITOR", "true")
                            .args(["rebase", "--continue"]);
                        for (k, v) in &env_pairs {
                            gc.env(k, v);
                        }
                        (l, gc.output().expect("git continue"))
                    }
                    "skip" => {
                        let l = run_libra_command_with_env(&["rebase", "--skip"], &lp, &env_pairs);
                        let mut gc = std::process::Command::new("git");
                        gc.current_dir(&gp)
                            .env("GIT_CONFIG_GLOBAL", "/dev/null")
                            .env("GIT_CONFIG_SYSTEM", "/dev/null")
                            .args(["rebase", "--skip"]);
                        for (k, v) in &env_pairs {
                            gc.env(k, v);
                        }
                        (l, gc.output().expect("git skip"))
                    }
                    _ => {
                        let l = run_libra_command_with_env(&["rebase", "--abort"], &lp, &env_pairs);
                        let mut gc = std::process::Command::new("git");
                        gc.current_dir(&gp)
                            .env("GIT_CONFIG_GLOBAL", "/dev/null")
                            .env("GIT_CONFIG_SYSTEM", "/dev/null")
                            .args(["rebase", "--abort"]);
                        for (k, v) in &env_pairs {
                            gc.env(k, v);
                        }
                        (l, gc.output().expect("git abort"))
                    }
                };
                assert_cli_success(&l_op, &format!("libra {mode} {action_env:?} {op}"));
                assert!(g_op.status.success(), "git {mode} {action_env:?} {op}");

                let head_count = match op {
                    "continue" => "-5",
                    "skip" => "-4",
                    _ => "-3",
                };
                let l_head = run_libra_command(&["log", "-g", "--format=%gs", head_count], &lp);
                assert_cli_success(&l_head, "libra HEAD reflog");
                let g_head = lsd_run_git(&gp, &["log", "-g", "--format=%gs", head_count]);
                assert!(g_head.status.success(), "git HEAD reflog");
                assert_eq!(
                    String::from_utf8_lossy(&l_head.stdout),
                    String::from_utf8_lossy(&g_head.stdout),
                    "HEAD reflog %gs mismatch for mode={mode} env={action_env:?} op={op}"
                );

                // Branch reflog: compare normalized onto-OID format on finish, unchanged on abort.
                let l_main_oid =
                    String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], &lp).stdout)
                        .trim()
                        .to_string();
                let g_main_oid =
                    String::from_utf8_lossy(&lsd_run_git(&gp, &["rev-parse", "main"]).stdout)
                        .trim()
                        .to_string();
                let l_br = run_libra_command(&["log", "-g", "--format=%gs", "-2", "topic"], &lp);
                assert_cli_success(&l_br, "libra topic reflog");
                let g_br = lsd_run_git(&gp, &["log", "-g", "--format=%gs", "-2", "topic"]);
                assert!(g_br.status.success(), "git topic reflog");
                let l_br_norm =
                    String::from_utf8_lossy(&l_br.stdout).replace(&l_main_oid, "<ONTO>");
                let g_br_norm =
                    String::from_utf8_lossy(&g_br.stdout).replace(&g_main_oid, "<ONTO>");
                assert_eq!(
                    l_br_norm, g_br_norm,
                    "topic reflog %gs mismatch for mode={mode} env={action_env:?} op={op}"
                );
            }
        }
    }

    // Cross-process GIT_REFLOG_ACTION: start with `custom-action`, continue with unset env uses `rebase`.
    let (_dir, lp, _gp) = setup_pair();
    let start = run_libra_command_with_env(
        &["rebase", "--merge", "main"],
        &lp,
        &[("GIT_REFLOG_ACTION", "custom-action")],
    );
    assert!(!start.status.success());
    std::fs::write(lp.join("f.txt"), "resolved\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &lp), "add res");
    let cont = run_libra_command(&["rebase", "--continue"], &lp);
    assert_cli_success(&cont, "continue without GIT_REFLOG_ACTION");
    let head = run_libra_command(&["log", "-g", "--format=%gs", "-5"], &lp);
    assert_cli_success(&head, "cross-process HEAD reflog");
    let lines: Vec<String> = String::from_utf8_lossy(&head.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "rebase (finish): returning to refs/heads/topic",
            "rebase (pick): pick-two",
            "rebase (continue): conflict-commit",
            "custom-action (pick): pick-one",
            "custom-action (start): checkout main",
        ]
    );
}

/// LSD-27 AC3 (`I1040-08` / TC-3456): ordinary `branch -m main A`
/// renames `main` to `A` and the full `t6016` history renders
/// `log --graph --format=%s --all` line-for-line equal to `t6016:53-72`.
#[test]
fn log_issue1040_tc3456_git_compat_main_rename_and_graph_all() {
    let repo = i1040_init_repo_with_branch("main");
    let p = repo.path();
    let base: u64 = 1_700_000_000;

    i1040_commit_at(p, "foo.txt", "A1\n", "A1", base + 60, Some("A1"));
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "main", "A"], p),
        "branch -m main A",
    );

    i1040_commit_at(p, "foo.txt", "A2\n", "A2", base + 120, Some("A2"));
    i1040_commit_at(p, "foo.txt", "A3\n", "A3", base + 180, Some("A3"));

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "B", "A1"], p),
        "co B",
    );
    i1040_commit_at(p, "bar.txt", "B1\n", "B1", base + 240, Some("B1"));
    i1040_commit_at(p, "bar.txt", "B2\n", "B2", base + 300, Some("B2"));

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "C", "A2"], p),
        "co C",
    );
    i1040_commit_at(p, "baz.txt", "C1\n", "C1", base + 360, Some("C1"));
    i1040_commit_at(p, "baz.txt", "C2\n", "C2", base + 420, Some("C2"));

    assert_cli_success(&run_libra_command(&["checkout", "A"], p), "co A");
    let ts_a4 = format!("{} +0000", base + 480);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "B", "C", "-m", "A4", "--no-verify"],
            p,
            &[("GIT_AUTHOR_DATE", &ts_a4), ("GIT_COMMITTER_DATE", &ts_a4)],
        ),
        "octopus A4",
    );
    assert_cli_success(&run_libra_command(&["tag", "A4"], p), "tag A4");
    i1040_commit_at(p, "foo.txt", "A5\n", "A5", base + 540, Some("A5"));

    assert_cli_success(&run_libra_command(&["checkout", "C"], p), "co C2");
    i1040_commit_at(p, "baz.txt", "C3\n", "C3", base + 600, Some("C3"));
    i1040_commit_at(p, "baz.txt", "C4\n", "C4", base + 660, Some("C4"));

    assert_cli_success(&run_libra_command(&["checkout", "A"], p), "co A2");
    let ts_a6 = format!("{} +0000", base + 720);
    assert_cli_success(
        &run_libra_command_with_env(
            &["merge", "-s", "ours", "C", "-m", "A6", "--no-verify"],
            p,
            &[("GIT_AUTHOR_DATE", &ts_a6), ("GIT_COMMITTER_DATE", &ts_a6)],
        ),
        "merge -s ours A6",
    );
    assert_cli_success(&run_libra_command(&["tag", "A6"], p), "tag A6");
    i1040_commit_at(p, "bar.txt", "A7\n", "A7", base + 780, Some("A7"));

    let out = run_libra_command(&["log", "--graph", "--format=%s", "--all"], p);
    assert_cli_success(&out, "log --graph --format=%s --all");
    let actual: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    let expected: Vec<&str> = vec![
        "* A7", "*   A6", "|\\", "| * C4", "| * C3", "* | A5", "| |", "|  \\", "*-. | A4",
        "|\\ \\|", "| | * C2", "| | * C1", "| * | B2", "| * | B1", "* | | A3", "| |/", "|/|",
        "* | A2", "|/", "* A1",
    ];
    assert_eq!(actual, expected);
}

/// RBT-01 (#533 / TC-1713): `log --decorate` displays all levels of nested
/// annotated tags including when inner tags are deleted or kept under
/// `--decorate=short` / `--decorate=full`.
#[test]
fn rbt01_decorate_nested_annotated_tags_tc1713() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "inner", "inner-tag", "HEAD"], p),
        "create inner-tag",
    );
    let inner_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/tags/inner-tag"], p).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "middle", "mid-tag", &inner_oid], p),
        "create mid-tag -> inner-tag",
    );
    let mid_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/mid-tag"], p).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "outer", "outer-tag", &mid_oid], p),
        "create outer-tag -> mid-tag",
    );

    // All three levels decorate the peeled commit under both short and full modes.
    let full = run_log_with_snapshot(p, &["log", "--decorate=full", "-1"]);
    assert_cli_success(&full, "log --decorate=full -1");
    let full_first = String::from_utf8_lossy(&full.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    for expected in [
        "tag: refs/tags/outer-tag",
        "tag: refs/tags/mid-tag",
        "tag: refs/tags/inner-tag",
    ] {
        assert!(
            full_first.contains(expected),
            "expected {expected} in full decorate line: {full_first}"
        );
    }

    // Deleting the inner and middle refs leaves outer-tag pointing through the
    // tag-of-tag-of-tag object chain; outer-tag must still peel & decorate HEAD.
    assert_cli_success(
        &run_libra_command(&["tag", "-d", "inner-tag", "mid-tag"], p),
        "delete inner-tag and mid-tag refs",
    );
    let after_del = run_log_with_snapshot(p, &["log", "-1", "--format=%D"]);
    assert_cli_success(&after_del, "log --format=%D after deleting inner refs");
    let dec = String::from_utf8_lossy(&after_del.stdout);
    assert!(
        dec.contains("tag: outer-tag") && !dec.contains("mid-tag") && !dec.contains("inner-tag"),
        "expected only outer-tag to decorate after inner refs deleted: {dec:?}"
    );
}

/// LSD-15 (#960 / TC-1735, TC-1736): `log --decorate --color=always` uses
/// `color.decorate.grafted` for the `replaced` marker under both default
/// `refs/replace` and custom `GIT_REPLACE_REF_BASE`.
#[test]
fn lsd15_log_replace_ref_base_and_grafted_color_tc1735_tc1736() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("f.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], p).stdout)
        .trim()
        .to_string();
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["config", "color.decorate.grafted", "blue"], p),
        "set color.decorate.grafted=blue",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["replace", "--graft", &c2, &c1],
            p,
            &[("GIT_REPLACE_REF_BASE", "refs/replace2/")],
        ),
        "replace --graft under refs/replace2/",
    );

    let with_env = run_libra_command_with_env(
        &["log", "--decorate=short", "--color=always", "-1"],
        p,
        &[("GIT_REPLACE_REF_BASE", "refs/replace2/")],
    );
    assert_cli_success(&with_env, "log --decorate --color=always under replace2");
    let with_env_out = String::from_utf8_lossy(&with_env.stdout);
    assert!(
        with_env_out.contains("\x1b[34mreplaced\x1b[m"),
        "expected blue-colored `replaced` marker under GIT_REPLACE_REF_BASE=refs/replace2/: {with_env_out:?}"
    );

    let without_env = run_libra_command(&["log", "--decorate=short", "-1"], p);
    assert_cli_success(&without_env, "log --decorate without GIT_REPLACE_REF_BASE");
    assert!(
        !String::from_utf8_lossy(&without_env.stdout).contains("replaced"),
        "default log must not show replaced for refs/replace2/ entry"
    );
}
