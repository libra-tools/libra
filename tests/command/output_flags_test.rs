//! Integration tests for global output flags (--json, --machine, --color,
//! --quiet, --no-pager, --exit-code-on-warning, --progress).
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use tempfile::tempdir;

use super::{assert_cli_success, configure_identity_via_cli, init_repo_via_cli};

/// Run libra with the given arguments in `cwd`, with an isolated HOME.
fn run(args: &[&str], cwd: &Path) -> Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1")
        .output()
        .expect("failed to execute libra binary")
}

/// Run libra with an extra env var.
fn run_with_env(args: &[&str], cwd: &Path, key: &str, value: &str) -> Output {
    run_with_envs(args, cwd, &[(key, value)])
}

/// Run libra with extra env vars.
fn run_with_envs(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("failed to execute libra binary")
}

fn init_repo_with_commit_via_cli(repo: &Path) {
    init_repo_via_cli(repo);
    configure_identity_via_cli(repo);

    fs::write(repo.join("f.txt"), "x").unwrap();
    let add = run(&["add", "f.txt"], repo);
    assert_cli_success(&add, "add");
    let commit = run(&["commit", "-m", "init", "--no-verify"], repo);
    assert_cli_success(&commit, "commit");
}

#[test]
fn log_file_writes_tracing_without_stderr() {
    let repo = tempdir().unwrap();
    init_repo_with_commit_via_cli(repo.path());
    let log_path = repo.path().join("libra.log");
    let log_path = log_path.to_str().expect("test path should be UTF-8");

    let output = run_with_envs(
        &["--progress=none", "diff"],
        repo.path(),
        &[
            ("LIBRA_LOG", "libra::command::diff=debug"),
            ("LIBRA_LOG_FILE", log_path),
        ],
    );

    assert_cli_success(&output, "diff with file logging");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "file logging should not write tracing output to stderr: {stderr}"
    );
    let log = fs::read_to_string(log_path).expect("failed to read log file");
    assert!(
        log.contains("diff args"),
        "expected diff tracing event in log file, got: {log}"
    );
}

#[test]
fn console_tracing_preserves_structured_streams() {
    let repo = tempdir().unwrap();
    init_repo_with_commit_via_cli(repo.path());
    let filter = [("LIBRA_LOG", "libra::command::diff=debug")];
    let human = run_with_envs(&["--progress=none", "diff"], repo.path(), &filter);
    assert_cli_success(&human, "human diff with tracing");
    assert!(
        human.stdout.is_empty(),
        "clean diff stdout must remain empty"
    );
    assert!(
        String::from_utf8_lossy(&human.stderr).contains("diff args"),
        "human tracing must remain observable on stderr"
    );

    for flag in [
        "--json",
        "--json=compact",
        "--json=ndjson",
        "--machine",
        "-J",
        "-Jq",
    ] {
        let output = run_with_envs(&[flag, "diff"], repo.path(), &filter);
        assert_cli_success(&output, "structured diff with tracing");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("structured diff stdout must contain exactly one JSON response");
        assert_eq!(json["ok"], true, "structured diff with {flag}: {json}");
        assert!(
            output.stderr.is_empty(),
            "structured stderr with {flag}: {:?}",
            output.stderr
        );
    }
}

#[test]
fn invalid_log_file_does_not_fall_back_to_stderr_tracing() {
    let repo = tempdir().unwrap();
    init_repo_with_commit_via_cli(repo.path());
    let log_path = repo.path().join("missing-parent").join("libra.log");
    let log_path = log_path.to_str().expect("test path should be UTF-8");

    let output = run_with_envs(
        &["diff"],
        repo.path(),
        &[
            ("LIBRA_LOG", "libra::command::diff=debug"),
            ("LIBRA_LOG_FILE", log_path),
        ],
    );

    assert_cli_success(&output, "diff with invalid log file");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("diff args") && !stderr.contains("DEBUG"),
        "invalid LIBRA_LOG_FILE should not fall back to stderr tracing: {stderr}"
    );
}

// ─── --json ──────────────────────────────────────────────────────────────────

#[test]
fn json_error_on_unknown_command() {
    let temp = tempdir().unwrap();
    let output = run(&["--json", "nonexistent"], temp.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "structured JSON errors should not contaminate stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(parsed["error_code"].as_str().unwrap().starts_with("LBR-"));
}

#[test]
fn json_error_on_repo_not_found() {
    let temp = tempdir().unwrap();
    // Use status --json (after subcommand) so clap doesn't eat "status" as
    // the optional --json value.
    let output = run(&["status", "--json"], temp.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "structured JSON errors should not contaminate stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error_code"], "LBR-REPO-001");
}

// ─── --machine ───────────────────────────────────────────────────────────────

#[test]
fn machine_error_is_json() {
    let temp = tempdir().unwrap();
    let output = run(&["--machine", "nonexistent"], temp.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "machine-mode errors should keep stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
}

#[test]
fn machine_overrides_json_for_parse_errors() {
    let temp = tempdir().unwrap();
    let output = run(&["--machine", "-J", "nonexistent"], temp.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "machine-mode parse errors should keep stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(
        !stderr.contains("\n  "),
        "--machine should force single-line JSON even when -J is also present, got: {stderr}"
    );
}

// ─── --json on success path ───────────────────────────────────────────────────

#[test]
fn json_status_success_returns_structured_data() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--json", "status"], &repo);
    assert_cli_success(&output, "json status");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true, "envelope should have ok:true");
    assert_eq!(
        parsed["command"], "status",
        "envelope should have command field"
    );
    let data = &parsed["data"];
    assert!(data.is_object(), "envelope should have data object");
    // Structured fields — not a wrapped text blob.
    assert!(data["head"].is_object(), "data must have head object");
    assert!(
        data["is_clean"].is_boolean(),
        "data must have is_clean boolean"
    );
    assert!(data["staged"].is_object(), "data must have staged object");
    assert!(
        data["untracked"].is_array(),
        "data must have untracked array"
    );
    // WT-03: a fresh `init` leaves a clean tree (no default `.libraignore`).
    assert_eq!(data["is_clean"], true);
    assert_eq!(data["untracked"], serde_json::json!([]));
}

#[test]
fn json_commit_returns_structured_summary() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("f.txt"), "hello").unwrap();
    let add = run(&["add", "f.txt"], &repo);
    assert_cli_success(&add, "add");

    let output = run(&["--json", "commit", "-m", "initial", "--no-verify"], &repo);
    assert_cli_success(&output, "json commit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "commit");
    assert_eq!(parsed["data"]["head"], "main");
    assert_eq!(parsed["data"]["branch"], "main");
    assert_eq!(parsed["data"]["subject"], "initial");
    assert!(parsed["data"]["commit"].is_string());
    assert_eq!(parsed["data"]["amend"], false);
    assert_eq!(parsed["data"]["signoff"], false);
    assert!(parsed["data"]["conventional"].is_null());
    assert!(
        parsed["data"]["signed"].is_boolean(),
        "signed should be a boolean"
    );
    assert_eq!(parsed["data"]["files_changed"]["total"], 1);
    assert_eq!(parsed["data"]["files_changed"]["new"], 1);
    assert_eq!(parsed["data"]["files_changed"]["modified"], 0);
    assert_eq!(parsed["data"]["files_changed"]["deleted"], 0);
    assert!(
        output.stderr.is_empty(),
        "json commit success should keep stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn json_commit_suppresses_successful_hook_output() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let hooks_dir = repo.join(".libra").join("hooks");
    fs::create_dir_all(&hooks_dir).unwrap();

    for name in [
        "pre-commit.sh",
        "prepare-commit-msg.sh",
        "commit-msg.sh",
        "post-commit.sh",
    ] {
        let hook = hooks_dir.join(name);
        fs::write(
            &hook,
            "#!/bin/sh\necho hook-stdout\necho hook-stderr >&2\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fs::write(repo.join("f.txt"), "hello").unwrap();
    let add = run(&["add", "f.txt"], &repo);
    assert_cli_success(&add, "add");

    let output = run(&["--json", "commit", "-m", "initial"], &repo);
    assert_cli_success(&output, "json commit with hook");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "commit");
    assert!(
        output.stderr.is_empty(),
        "successful hook output must not leak into structured stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn json_commit_conventional_check_does_not_pollute_stdout() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("f.txt"), "hello").unwrap();
    let add = run(&["add", "f.txt"], &repo);
    assert_cli_success(&add, "add");

    let output = run(
        &["--json", "commit", "-m", "test: initial", "--conventional"],
        &repo,
    );
    assert_cli_success(&output, "json conventional commit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "commit");
    assert_eq!(parsed["data"]["conventional"], true);
    assert!(
        output.stderr.is_empty(),
        "json commit success should keep stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn quiet_commit_suppresses_summary() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    fs::write(repo.join("f.txt"), "hello").unwrap();
    let add = run(&["add", "f.txt"], &repo);
    assert_cli_success(&add, "add");

    let output = run(
        &["--quiet", "commit", "-m", "initial", "--no-verify"],
        &repo,
    );
    assert_cli_success(&output, "quiet commit");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet commit should suppress summary output, got: {stdout}"
    );
}

#[test]
fn json_config_get_returns_structured_value() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let set = run(&["config", "user.name", "Alice"], &repo);
    assert_cli_success(&set, "config set");

    let output = run(&["--json", "config", "--get", "user.name"], &repo);
    assert_cli_success(&output, "json config --get");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "config");
    assert_eq!(parsed["data"]["action"], "get");
    assert_eq!(parsed["data"]["key"], "user.name");
    assert_eq!(parsed["data"]["value"], "Alice");
}

#[test]
fn quiet_config_get_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let set = run(&["config", "user.name", "Alice"], &repo);
    assert_cli_success(&set, "config set");

    let output = run(&["--quiet", "config", "--get", "user.name"], &repo);
    assert_cli_success(&output, "quiet config --get");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet config --get should suppress stdout, got: {stdout}"
    );
}

#[test]
fn quiet_cat_file_type_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--quiet", "cat-file", "-t", "HEAD"], &repo);
    assert_cli_success(&output, "quiet cat-file -t HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet cat-file should suppress stdout, got: {stdout}"
    );
}

#[test]
fn json_cat_file_badref_returns_structured_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--json", "cat-file", "-t", "badref"], &repo);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "structured JSON errors should not contaminate stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(
        parsed["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Not a valid object name badref"),
        "expected invalid object error, got: {stderr}"
    );
}

#[test]
fn quiet_status_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--quiet", "status"], &repo);
    assert_cli_success(&output, "quiet status");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "expected no output with --quiet, got: {stdout}"
    );
}

#[test]
fn quiet_status_invalid_index_still_returns_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    fs::write(repo.join(".libra").join("index"), b"not a valid index").unwrap();

    let output = run(&["--quiet", "status"], &repo);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "quiet status should not emit stdout on failure: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to determine working tree status"),
        "quiet status should preserve the real status error, got: {stderr}"
    );
}

// ─── --json on dirty worktree ─────────────────────────────────────────────────

#[test]
fn json_status_dirty_repo_has_structured_untracked() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    // Create an untracked file so the worktree is dirty.
    fs::write(repo.join("untracked.txt"), "dirty").unwrap();

    let output = run(&["--json", "status"], &repo);
    assert_cli_success(&output, "json status dirty");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Must be valid JSON — no stray human text before the envelope.
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected valid JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["is_clean"], false, "dirty repo is not clean");

    let untracked = parsed["data"]["untracked"]
        .as_array()
        .expect("untracked must be an array");
    let names: Vec<&str> = untracked.iter().filter_map(|v| v.as_str()).collect();
    assert!(
        names.iter().any(|n| n.contains("untracked.txt")),
        "untracked array should contain 'untracked.txt', got: {names:?}"
    );
}

#[test]
fn json_status_ignored_flag_includes_ignored_entries() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    fs::write(repo.join(".libraignore"), "ignored.txt\n").unwrap();
    fs::write(repo.join("ignored.txt"), "ignore me").unwrap();

    let output = run(&["--json", "status", "--ignored"], &repo);
    assert_cli_success(&output, "json status ignored");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected valid JSON on stdout, got: {stdout}\nerror: {e}"));
    let ignored = parsed["data"]["ignored"]
        .as_array()
        .expect("ignored must be an array");
    let names: Vec<&str> = ignored.iter().filter_map(|v| v.as_str()).collect();
    assert!(
        names.iter().any(|n| n.contains("ignored.txt")),
        "ignored array should contain 'ignored.txt', got: {names:?}"
    );
}

#[test]
fn json_status_untracked_files_no_suppresses_untracked_entries() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    fs::write(repo.join("untracked.txt"), "dirty").unwrap();

    let output = run(&["--json", "status", "--untracked-files=no"], &repo);
    assert_cli_success(&output, "json status untracked-files=no");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected valid JSON on stdout, got: {stdout}\nerror: {e}"));
    let untracked = parsed["data"]["untracked"]
        .as_array()
        .expect("untracked must be an array");
    assert!(
        untracked.is_empty(),
        "--untracked-files=no should suppress untracked entries, got: {untracked:?}"
    );
}

#[test]
fn json_status_invalid_index_returns_structured_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    fs::write(repo.join(".libra").join("index"), b"not a valid index").unwrap();

    let output = run(&["--json", "status"], &repo);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "structured JSON errors should not contaminate stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(
        parsed["message"]
            .as_str()
            .unwrap_or_default()
            .contains("failed to determine working tree status"),
        "expected structured status error, got: {stderr}"
    );
}

// ─── --json on branch ────────────────────────────────────────────────────────

#[test]
fn json_branch_returns_json_with_branches() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--json", "branch"], &repo);
    assert_cli_success(&output, "json branch");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "branch");
    let branches = parsed["data"]["branches"]
        .as_array()
        .expect("expected branches array");
    assert!(!branches.is_empty(), "should have at least one branch");
    assert!(
        branches.iter().any(|b| b["current"] == true),
        "one branch should be marked current"
    );
}

#[test]
fn json_show_ref_returns_structured_entries() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--json", "show-ref", "--head"], &repo);
    assert_cli_success(&output, "json show-ref --head");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "show-ref");
    let entries = parsed["data"]["entries"]
        .as_array()
        .expect("show-ref entries should be an array");
    assert!(
        entries.iter().any(|entry| entry["refname"] == "HEAD"),
        "expected HEAD entry, got: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["refname"] == "refs/heads/main"),
        "expected refs/heads/main entry, got: {entries:?}"
    );
}

#[test]
fn quiet_branch_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--quiet", "branch"], &repo);
    assert_cli_success(&output, "quiet branch");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "expected no output with --quiet branch, got: {stdout}"
    );
}

#[test]
fn quiet_show_ref_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--quiet", "show-ref", "--head"], &repo);
    assert_cli_success(&output, "quiet show-ref --head");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet show-ref should suppress stdout, got: {stdout}"
    );
}

#[test]
fn quiet_branch_set_upstream_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);
    let remote_add = run(
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        &repo,
    );
    assert_cli_success(&remote_add, "remote add origin");

    let output = run(
        &["--quiet", "branch", "--set-upstream-to", "origin/main"],
        &repo,
    );
    assert_cli_success(&output, "quiet branch --set-upstream-to");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet branch upstream setup should suppress informational output, got: {stdout}"
    );
}

// ─── switch / checkout output suppression ────────────────────────────────────

#[test]
fn machine_switch_dirty_repo_returns_only_json_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    // Create a second branch that modifies `f.txt` so switching to it with a
    // dirty `f.txt` is genuinely refused (matching Git's two-tree carry-over).
    assert_cli_success(&run(&["switch", "-c", "other"], &repo), "switch -c other");
    fs::write(repo.join("f.txt"), "other-content").unwrap();
    assert_cli_success(&run(&["add", "f.txt"], &repo), "add other");
    assert_cli_success(
        &run(&["commit", "-m", "other", "--no-verify"], &repo),
        "commit other",
    );
    assert_cli_success(&run(&["switch", "main"], &repo), "switch main");

    fs::write(repo.join("f.txt"), "dirty").unwrap();

    let output = run(&["--machine", "switch", "--detach", "other"], &repo);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "machine mode must keep stdout empty on error, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(
        !stderr.contains("On branch") && !stderr.contains("Changes not staged"),
        "machine mode must not leak human status text, got: {stderr}"
    );
}

#[test]
fn quiet_switch_dirty_repo_suppresses_status_summary() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    assert_cli_success(&run(&["switch", "-c", "other"], &repo), "switch -c other");
    fs::write(repo.join("f.txt"), "other-content").unwrap();
    assert_cli_success(&run(&["add", "f.txt"], &repo), "add other");
    assert_cli_success(
        &run(&["commit", "-m", "other", "--no-verify"], &repo),
        "commit other",
    );
    assert_cli_success(&run(&["switch", "main"], &repo), "switch main");

    fs::write(repo.join("f.txt"), "dirty").unwrap();

    let output = run(&["--quiet", "switch", "--detach", "other"], &repo);
    assert_ne!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet switch should not print status summary, got: {stdout}"
    );
}

#[test]
fn quiet_checkout_existing_branch_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let branch = run(&["branch", "foo"], &repo);
    assert_cli_success(&branch, "branch foo");

    let output = run(&["--quiet", "checkout", "foo"], &repo);
    assert_cli_success(&output, "quiet checkout foo");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet checkout should suppress informational output, got: {stdout}"
    );
}

#[test]
fn machine_checkout_existing_branch_suppresses_human_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let branch = run(&["branch", "foo"], &repo);
    assert_cli_success(&branch, "branch foo");

    let output = run(&["--machine", "checkout", "foo"], &repo);
    assert_cli_success(&output, "machine checkout foo");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine checkout should emit one JSON line, got: {stdout}"
    );
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON output, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["command"], "checkout");
    assert_eq!(parsed["data"]["action"], "switch");
    assert_eq!(parsed["data"]["branch"], "foo");
}

#[test]
fn quiet_checkout_dirty_repo_suppresses_status_summary() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    assert_cli_success(&run(&["checkout", "-b", "foo"], &repo), "checkout -b foo");
    fs::write(repo.join("f.txt"), "foo branch").unwrap();
    assert_cli_success(&run(&["add", "f.txt"], &repo), "add f.txt on foo");
    assert_cli_success(
        &run(&["commit", "-m", "foo change", "--no-verify"], &repo),
        "commit on foo",
    );
    assert_cli_success(&run(&["checkout", "main"], &repo), "checkout main");

    fs::write(repo.join("f.txt"), "dirty").unwrap();

    let output = run(&["--quiet", "checkout", "foo"], &repo);
    assert_ne!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet checkout should not print status summary, got: {stdout}"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("would be overwritten by checkout"),
        "quiet checkout should preserve checkout error wording, got: {stderr}"
    );
    assert!(
        !stderr.contains("On branch") && !stderr.contains("Changes not staged"),
        "quiet checkout must not leak human status text, got: {stderr}"
    );
}

#[test]
fn machine_checkout_dirty_repo_returns_only_json_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    assert_cli_success(&run(&["checkout", "-b", "foo"], &repo), "checkout -b foo");
    fs::write(repo.join("f.txt"), "foo branch").unwrap();
    assert_cli_success(&run(&["add", "f.txt"], &repo), "add f.txt on foo");
    assert_cli_success(
        &run(&["commit", "-m", "foo change", "--no-verify"], &repo),
        "commit on foo",
    );
    assert_cli_success(&run(&["checkout", "main"], &repo), "checkout main");

    fs::write(repo.join("f.txt"), "dirty").unwrap();

    let output = run(&["--machine", "checkout", "foo"], &repo);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "machine checkout must keep stdout empty on error, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr, got: {stderr}\nerror: {e}"));
    assert_eq!(parsed["ok"], false);
    assert!(
        parsed["message"]
            .as_str()
            .unwrap_or_default()
            .contains("would be overwritten by checkout"),
        "machine checkout should preserve checkout error wording, got: {parsed}"
    );
    assert!(
        !stderr.contains("On branch") && !stderr.contains("Changes not staged"),
        "machine checkout must not leak human status text, got: {stderr}"
    );
}

#[test]
fn checkout_invalid_index_preserves_status_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let branch = run(&["branch", "foo"], &repo);
    assert_cli_success(&branch, "branch foo");

    fs::write(repo.join(".libra").join("index"), b"not a valid index").unwrap();

    let output = run(&["checkout", "foo"], &repo);
    assert_ne!(output.status.code(), Some(0));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to determine working tree status"),
        "checkout should preserve status failures, got: {stderr}"
    );
    assert!(
        !stderr.contains("local changes would be overwritten by checkout"),
        "checkout should not collapse index corruption into a dirty-tree message, got: {stderr}"
    );
}

#[test]
fn quiet_merge_fast_forward_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let checkout_feature = run(&["checkout", "-b", "feature"], &repo);
    assert_cli_success(&checkout_feature, "checkout -b feature");

    fs::write(repo.join("f.txt"), "feature change").unwrap();
    let add = run(&["add", "f.txt"], &repo);
    assert_cli_success(&add, "add");
    let commit = run(&["commit", "-m", "feature", "--no-verify"], &repo);
    assert_cli_success(&commit, "commit feature");

    let checkout_main = run(&["checkout", "main"], &repo);
    assert_cli_success(&checkout_main, "checkout main");

    let output = run(&["--quiet", "merge", "feature"], &repo);
    assert_cli_success(&output, "quiet merge feature");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet fast-forward merge should suppress informational stdout, got: {stdout}"
    );
}

#[test]
fn quiet_log_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--quiet", "log"], &repo);
    assert_cli_success(&output, "quiet log");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet log should suppress stdout, got: {stdout}"
    );
}

#[test]
fn json_log_returns_structured_commit_list() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--json", "log"], &repo);
    assert_cli_success(&output, "json log");
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("expected JSON on stdout");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "log");
    assert!(parsed["data"]["commits"].as_array().is_some());
    assert!(
        output.stderr.is_empty(),
        "stderr should stay clean on success"
    );
}

#[test]
fn quiet_blame_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let output = run(&["--quiet", "blame", "f.txt"], &repo);
    assert_cli_success(&output, "quiet blame");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet blame should suppress stdout, got: {stdout}"
    );
}

// ─── --json=pretty on error ──────────────────────────────────────────────────

#[test]
fn json_pretty_error_is_indented() {
    let temp = tempdir().unwrap();
    // status outside a repo should fail with JSON.
    let output = run(&["--json=pretty", "status"], temp.path());
    assert_ne!(output.status.code(), Some(0));
    assert!(
        output.stdout.is_empty(),
        "structured JSON errors should not contaminate stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    // Pretty-printed JSON should contain newlines and indentation.
    assert!(
        stderr.contains('\n') && stderr.contains("  "),
        "expected pretty-printed JSON, got: {stderr}"
    );
}

// ─── --color=never ───────────────────────────────────────────────────────────

#[test]
fn color_never_has_no_ansi_escapes() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--color=never", "status"], &repo);
    assert_cli_success(&output, "status --color=never");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // ANSI escape codes start with \x1b[
    assert!(
        !stdout.contains("\x1b["),
        "expected no ANSI escapes in --color=never output, got: {stdout}"
    );
}

// ─── --no-color ──────────────────────────────────────────────────────────────

#[test]
fn no_color_flag_disables_colors() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["--color=always", "--no-color", "status"], &repo);
    assert_cli_success(&output, "status --no-color");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("\x1b["),
        "expected no ANSI escapes with --no-color, got: {stdout}"
    );
}

// ─── NO_COLOR env ────────────────────────────────────────────────────────────

#[test]
fn no_color_env_disables_colors() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run_with_env(&["status"], &repo, "NO_COLOR", "1");
    assert_cli_success(&output, "NO_COLOR=1 status");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("\x1b["),
        "expected no ANSI escapes with NO_COLOR env, got: {stdout}"
    );
}

// ─── --quiet ─────────────────────────────────────────────────────────────────

#[test]
fn quiet_init_suppresses_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("quiet-repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run(&["--quiet", "init"], &repo);
    assert_cli_success(&output, "quiet init");

    let stdout = String::from_utf8_lossy(&output.stdout);
    // With --quiet, the "Initialized empty Libra repository" message should
    // not appear.  Note: init.rs currently has its own --quiet flag; the
    // global --quiet should behave equivalently.
    assert!(
        stdout.trim().is_empty() || !stdout.contains("Initialized"),
        "expected quiet init to suppress informational output, got: {stdout}"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "quiet init should suppress progress on stderr, got: {stderr}"
    );
}

#[test]
fn json_init_suppresses_progress_and_returns_one_envelope() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("json-init-repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run(&["--json", "init", "--vault", "false"], &repo);
    assert_cli_success(&output, "json init");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "json init should suppress progress stderr, got: {stderr}"
    );

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "init");
}

#[test]
fn human_init_writes_progress_to_stderr_and_summary_to_stdout() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("human-init-repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run(&["init", "--vault", "false"], &repo);
    assert_cli_success(&output, "human init");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Initialized empty Libra repository"),
        "human init should write final summary to stdout, got: {stdout}"
    );
    assert!(
        stderr.contains("Creating repository layout ..."),
        "human init should write progress to stderr, got: {stderr}"
    );
    assert!(
        stderr.contains("Initializing database ..."),
        "human init should write progress to stderr, got: {stderr}"
    );
}

// ─── --no-pager ──────────────────────────────────────────────────────────────

#[test]
fn no_pager_log_produces_output() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    // Create a commit so log has something to show.
    fs::write(repo.join("file.txt"), "hello").unwrap();
    let add = run(&["add", "file.txt"], &repo);
    assert_cli_success(&add, "add");
    let commit = run(&["commit", "-m", "first", "--no-verify"], &repo);
    assert_cli_success(&commit, "commit");

    let output = run(&["--no-pager", "log"], &repo);
    assert_cli_success(&output, "no-pager log");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("first"),
        "expected log output to contain commit message, got: {stdout}"
    );
}

// ─── --help shows global flags ───────────────────────────────────────────────

#[test]
fn help_shows_global_flags() {
    let temp = tempdir().unwrap();
    let output = run(&["--help"], temp.path());
    assert_cli_success(&output, "help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--json"), "help should mention --json");
    assert!(
        stdout.contains("--machine"),
        "help should mention --machine"
    );
    assert!(stdout.contains("--color"), "help should mention --color");
    assert!(
        stdout.contains("--no-color"),
        "help should mention --no-color"
    );
    assert!(stdout.contains("--quiet"), "help should mention --quiet");
    assert!(
        stdout.contains("--no-pager"),
        "help should mention --no-pager"
    );
    assert!(
        stdout.contains("--progress"),
        "help should mention --progress"
    );
    assert!(
        stdout.contains("--exit-code-on-warning"),
        "help should mention --exit-code-on-warning"
    );
    for heading in [
        "Repository Setup",
        "Working Tree",
        "History Inspection",
        "Commit And Branching",
        "Remote And Cloud",
        "AI And Automation",
        "Maintenance And Plumbing",
    ] {
        assert!(
            stdout.contains(heading),
            "help should group subcommands under {heading}: {stdout}"
        );
    }
}

// ─── subcommand --help shows inherited flags ─────────────────────────────────

#[test]
fn subcommand_help_shows_global_flags() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["status", "--help"], &repo);
    assert_cli_success(&output, "status --help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--json"),
        "subcommand help should inherit --json flag"
    );
}

#[test]
fn branch_help_documents_quiet_listing_deviation() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["branch", "--help"], &repo);
    assert_cli_success(&output, "branch --help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("This differs from `git branch --quiet`"),
        "branch help should document quiet-mode deviation, got: {stdout}"
    );
    assert!(
        stdout.contains("EXAMPLES:"),
        "branch help should include examples, got: {stdout}"
    );
}

#[test]
fn reset_help_includes_examples_section() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["reset", "--help"], &repo);
    assert_cli_success(&output, "reset --help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "reset help should include examples, got: {stdout}"
    );
}

#[test]
fn tag_help_includes_examples_section() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo_via_cli(&repo);

    let output = run(&["tag", "--help"], &repo);
    assert_cli_success(&output, "tag --help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "tag help should include examples, got: {stdout}"
    );
}

/// The global `--sync-data` flag (lore.md §0.5) is accepted on any command and a
/// full add/commit round-trip still succeeds with object-write fsync enabled.
#[test]
fn sync_data_flag_is_accepted_and_writes_round_trip() {
    let dir = tempdir().unwrap();
    let repo = dir.path();
    init_repo_via_cli(repo);
    configure_identity_via_cli(repo);

    // Accepted on a read command.
    assert_cli_success(&run(&["--sync-data", "status"], repo), "sync-data status");

    // Accepted on the write path, and the object round-trips (fsync on).
    fs::write(repo.join("f.txt"), "durable\n").unwrap();
    assert_cli_success(
        &run(&["--sync-data", "add", "f.txt"], repo),
        "sync-data add",
    );
    assert_cli_success(
        &run(
            &["--sync-data", "commit", "-m", "init", "--no-verify"],
            repo,
        ),
        "sync-data commit",
    );

    // The committed content is readable back, so the fsynced write is intact.
    let log = run(&["log", "--pretty=%s"], repo);
    assert_cli_success(&log, "log");
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("init"),
        "committed object should be readable back after a --sync-data write"
    );
}

/// FIX-LTR-06: the two `LIBRA_STORAGE_TYPE=local` degrade variants and the
/// message fragment each one records.
const LOCAL_STORAGE_DEGRADES: [(&[(&str, &str)], &str); 2] = [
    (
        &[("LIBRA_STORAGE_TYPE", "local")],
        "Unsupported storage type: local",
    ),
    (
        &[
            ("LIBRA_STORAGE_TYPE", "local"),
            ("LIBRA_STORAGE_BUCKET", ""),
        ],
        "LIBRA_STORAGE_BUCKET cannot be empty",
    ),
];

fn committed_repo_for_storage_degrade() -> tempfile::TempDir {
    let temp = tempdir().unwrap();
    init_repo_with_commit_via_cli(temp.path());
    temp
}

fn stderr_single_json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stderr).unwrap_or_else(|error| {
        panic!(
            "stderr must be one JSON document ({error}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn status_warning_messages(out: &Output) -> Vec<(String, String, String)> {
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout must be the status envelope ({error}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    envelope["data"]["warnings"]
        .as_array()
        .expect("data.warnings must be an array")
        .iter()
        .map(|w| {
            (
                w["code"].as_str().unwrap_or_default().to_string(),
                w["source"].as_str().unwrap_or_default().to_string(),
                w["message"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn assert_status_lists_storage_degrade(out: &Output, fragment: &str) {
    assert_eq!(
        out.status.code(),
        Some(9),
        "{fragment}: stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "{fragment}: status JSON must keep stderr clean: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let warnings = status_warning_messages(out);
    assert!(
        warnings
            .iter()
            .any(|(code, source, message)| code == "repository_preflight"
                && source == "config"
                && message.contains(fragment)),
        "{fragment}: data.warnings must carry the storage degrade: {warnings:?}"
    );
}

/// FIX-LTR-06: under `--json --exit-code-on-warning`, a successful command
/// whose object storage degrades to local (the global config store exists but
/// is not a database) reports one `LBR-WARN-001` document on stderr instead of
/// a raw `Warning:` line.
#[test]
fn json_exit_code_on_warning_reports_storage_degrade() {
    let temp = committed_repo_for_storage_degrade();
    let global = temp.path().join("broken-global.db");
    fs::write(&global, b"not a sqlite database").unwrap();
    let out = run_with_env(
        &["--json", "--exit-code-on-warning", "cat-file", "-p", "HEAD"],
        temp.path(),
        "LIBRA_CONFIG_GLOBAL_DB",
        global.to_str().unwrap(),
    );
    assert_eq!(
        out.status.code(),
        Some(9),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stderr_single_json(&out)["error_code"], "LBR-WARN-001");

    // Status reads its config defaults before any storage access, so an
    // unreadable global store still fails it closed with one JSON document.
    let status = run_with_env(
        &["--json", "status"],
        temp.path(),
        "LIBRA_CONFIG_GLOBAL_DB",
        global.to_str().unwrap(),
    );
    assert_eq!(
        status.status.code(),
        Some(128),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(stderr_single_json(&status)["error_code"], "LBR-IO-001");
}

/// FIX-LTR-06: the `LIBRA_STORAGE_TYPE=local` and empty-bucket warnings stay
/// off stderr under `--json`; with `--exit-code-on-warning` they surface as a
/// single `LBR-WARN-001` document.
#[test]
fn json_local_storage_type_warnings_leave_stderr_json() {
    let temp = committed_repo_for_storage_degrade();
    for (extra, fragment) in LOCAL_STORAGE_DEGRADES {
        let plain = run_with_envs(&["--json", "cat-file", "-p", "HEAD"], temp.path(), extra);
        assert!(
            plain.status.success(),
            "{fragment}: {}",
            String::from_utf8_lossy(&plain.stderr)
        );
        assert!(
            plain.stderr.is_empty(),
            "{fragment}: stderr must stay clean: {}",
            String::from_utf8_lossy(&plain.stderr)
        );
        let strict = run_with_envs(
            &["--json", "--exit-code-on-warning", "cat-file", "-p", "HEAD"],
            temp.path(),
            extra,
        );
        assert_eq!(strict.status.code(), Some(9), "{fragment}");
        assert_eq!(
            stderr_single_json(&strict)["error_code"],
            "LBR-WARN-001",
            "{fragment}"
        );
    }
}

/// FIX-LTR-06: text output keeps the historical `Warning:` line and does not
/// trip `--exit-code-on-warning` for a storage degrade.
#[test]
fn text_exit_code_on_warning_keeps_storage_degrade_exit_zero() {
    let temp = committed_repo_for_storage_degrade();
    let global = temp.path().join("broken-global.db");
    fs::write(&global, b"not a sqlite database").unwrap();
    let out = run_with_env(
        &["--exit-code-on-warning", "cat-file", "-p", "HEAD"],
        temp.path(),
        "LIBRA_CONFIG_GLOBAL_DB",
        global.to_str().unwrap(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("Warning: failed to resolve LIBRA_STORAGE_TYPE:"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// FIX-LTR-06: structured status reports the storage degrade in
/// `data.warnings[]` (exit 9, clean stderr) for a repository with commits.
#[test]
fn json_status_exit_code_on_warning_lists_storage_degrade() {
    let temp = committed_repo_for_storage_degrade();
    for (extra, fragment) in LOCAL_STORAGE_DEGRADES {
        let out = run_with_envs(
            &["--json", "--exit-code-on-warning", "status"],
            temp.path(),
            extra,
        );
        assert_status_lists_storage_degrade(&out, fragment);
    }
}

/// FIX-LTR-06: the same holds for a repository without commits, where the
/// scan itself never opens object storage.
#[test]
fn json_status_unborn_exit_code_on_warning_lists_storage_degrade() {
    let temp = tempdir().unwrap();
    init_repo_via_cli(temp.path());
    for (extra, fragment) in LOCAL_STORAGE_DEGRADES {
        let out = run_with_envs(
            &["--json", "--exit-code-on-warning", "status"],
            temp.path(),
            extra,
        );
        assert_status_lists_storage_degrade(&out, fragment);
    }
}

/// FIX-LTR-06: `status --cached` on a fresh dirty cache also reports the
/// storage degrade, not merely a stale-cache fallback.
#[test]
fn json_status_cached_exit_code_on_warning_lists_storage_degrade() {
    let temp = committed_repo_for_storage_degrade();
    assert_cli_success(&run(&["status", "--scan"], temp.path()), "status --scan");
    for (extra, fragment) in LOCAL_STORAGE_DEGRADES {
        let out = run_with_envs(
            &["--json", "--exit-code-on-warning", "status", "--cached"],
            temp.path(),
            extra,
        );
        assert_status_lists_storage_degrade(&out, fragment);
        let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            envelope["data"]["freshness"], "cached",
            "{fragment}: {envelope}"
        );
        let warnings = status_warning_messages(&out);
        assert!(
            !warnings
                .iter()
                .any(|(code, _, _)| code == "dirty_cache_stale_fallback"),
            "{fragment}: {warnings:?}"
        );
    }
}

/// FIX-LTR-06: text status on a repository without commits stays exactly as
/// before (empty stderr): the structured-only pre-resolution must not run.
#[test]
fn text_status_unborn_stderr_unchanged() {
    let temp = tempdir().unwrap();
    init_repo_via_cli(temp.path());
    for (extra, fragment) in LOCAL_STORAGE_DEGRADES {
        let out = run_with_envs(&["status"], temp.path(), extra);
        assert!(
            out.status.success(),
            "{fragment}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{fragment}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 (CO-29 / CO-31): Output flag resolution boundaries around `-c`
// ─────────────────────────────────────────────────────────────────────────────

fn run_os_args(args: &[std::ffi::OsString], cwd: &Path) -> Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("create test home");

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1")
        .output()
        .expect("failed to execute libra binary")
}

#[test]
fn cfg29_separate_machine_operand() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    let out = run(&["-c", "--machine", "status"], temp.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(out.stdout.is_empty(), "expected empty stdout");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        serde_json::from_str::<serde_json::Value>(stderr.trim()).is_err(),
        "`-c --machine` operand must NOT enable machine/JSON mode; stderr={stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "expected human LBR-CLI-002 error; stderr={stderr}"
    );
}

#[test]
fn cfg29_separate_json_operand() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    let out = run(&["-c", "--json", "status"], temp.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(out.stdout.is_empty(), "expected empty stdout");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        serde_json::from_str::<serde_json::Value>(stderr.trim()).is_err(),
        "`-c --json` operand must NOT enable JSON mode; stderr={stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "expected human LBR-CLI-002 error; stderr={stderr}"
    );
}

#[test]
fn cfg29_joined_operand() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    for args in [&["-c--machine", "status"][..], &["-c--json", "status"][..]] {
        let out = run(args, temp.path());
        assert_eq!(out.status.code(), Some(129), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            serde_json::from_str::<serde_json::Value>(stderr.trim()).is_err(),
            "joined operand {args:?} must NOT enable structured mode; stderr={stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "expected human LBR-CLI-002 for {args:?}; stderr={stderr}"
        );
    }
}

#[test]
fn cfg29_external_json() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    for args in [
        &["-c", "--machine", "--json", "status"][..],
        &["--json", "-c", "--machine", "status"][..],
    ] {
        let out = run(args, temp.path());
        assert_eq!(out.status.code(), Some(129), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let parsed = stderr_single_json(&out);
        assert_eq!(parsed["ok"], false, "args={args:?}");
        assert_eq!(parsed["error_code"], "LBR-CLI-002", "args={args:?}");
        assert_eq!(parsed["exit_code"], 129, "args={args:?}");
    }
}

#[test]
fn cfg29_external_machine() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    for args in [
        &["-c--json", "--machine", "status"][..],
        &["--machine", "-c--json", "status"][..],
    ] {
        let out = run(args, temp.path());
        assert_eq!(out.status.code(), Some(129), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.trim().lines().count(),
            1,
            "machine mode must emit single-line NDJSON for {args:?}; stderr={stderr}"
        );
        let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
            .unwrap_or_else(|e| panic!("expected NDJSON for {args:?}: {e}; stderr={stderr}"));
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error_code"], "LBR-CLI-002");
        assert_eq!(parsed["exit_code"], 129);
    }
}

#[test]
fn cfg29_non_utf8_position() {
    let temp = tempdir().expect("tempdir");
    init_repo_via_cli(temp.path());

    #[cfg(unix)]
    let (sep_operand, joined_operand) = {
        use std::os::unix::ffi::OsStringExt;
        (
            std::ffi::OsString::from_vec(b"core.sample=\xff".to_vec()),
            std::ffi::OsString::from_vec(b"-ccore.sample=\xff".to_vec()),
        )
    };
    #[cfg(windows)]
    let (sep_operand, joined_operand) = {
        use std::os::windows::ffi::OsStringExt;
        let sep: Vec<u16> = "core.sample=".encode_utf16().chain([0xD800]).collect();
        let joined: Vec<u16> = "-ccore.sample=".encode_utf16().chain([0xD800]).collect();
        (
            std::ffi::OsString::from_wide(&sep),
            std::ffi::OsString::from_wide(&joined),
        )
    };

    for args in [
        vec![
            std::ffi::OsString::from("-c"),
            sep_operand,
            std::ffi::OsString::from("--machine"),
            std::ffi::OsString::from("status"),
        ],
        vec![
            joined_operand,
            std::ffi::OsString::from("--machine"),
            std::ffi::OsString::from("status"),
        ],
    ] {
        let out = run_os_args(&args, temp.path());
        assert_eq!(
            out.status.code(),
            Some(129),
            "non-UTF-8 -c + --machine must exit 129; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("panicked"),
            "must not panic on non-UTF-8 argv: {stderr}"
        );
        assert_eq!(
            stderr.trim().lines().count(),
            1,
            "trailing --machine after non-UTF-8 operand must select NDJSON; stderr={stderr}"
        );
        let parsed: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap_or_else(|e| {
            panic!("non-UTF-8 operand must not swallow trailing --machine: {e}; stderr={stderr}")
        });
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["error_code"], "LBR-CLI-002");
        assert_eq!(parsed["exit_code"], 129);
    }
}

#[test]
fn cfg29_local_c() {
    let temp = tempdir().expect("tempdir");
    init_repo_with_commit_via_cli(temp.path());

    // Subcommand local `-c` (e.g. `grep -c`) must NOT swallow a following `--json` / `--machine`.
    let json_out = run(&["grep", "-c", "--json", "--bogus-flag-557"], temp.path());
    assert_eq!(json_out.status.code(), Some(129));
    assert!(json_out.stdout.is_empty());
    let parsed_json = stderr_single_json(&json_out);
    assert_eq!(parsed_json["ok"], false);
    assert_eq!(parsed_json["error_code"], "LBR-CLI-002");

    let machine_out = run(
        &[
            "-c",
            "core.sample=1",
            "grep",
            "-c",
            "--machine",
            "--bogus-flag-557",
        ],
        temp.path(),
    );
    assert_eq!(machine_out.status.code(), Some(129));
    assert!(machine_out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&machine_out.stderr);
    assert_eq!(
        stderr.trim().lines().count(),
        1,
        "local grep -c must not swallow --machine; stderr={stderr}"
    );
    let parsed_machine: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected NDJSON error: {e}; stderr={stderr}"));
    assert_eq!(parsed_machine["ok"], false);
    assert_eq!(parsed_machine["error_code"], "LBR-CLI-002");
}

#[test]
fn cfg31_ui_bad_operand() {
    let temp = tempdir().expect("tempdir");
    // `run` uses `env_clear()`, so DISPLAY and WAYLAND_DISPLAY are absent.
    let out = run(&["-c", "--machine", "ui"], temp.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        serde_json::from_str::<serde_json::Value>(stderr.trim()).is_err(),
        "`-c --machine ui` must NOT select machine mode; stderr={stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "expected human LBR-CLI-002 rejection; stderr={stderr}"
    );
    assert!(
        !stderr.contains("LBR-UNSUPPORTED-001"),
        "must reject before GUI launch branch; stderr={stderr}"
    );
}

#[test]
fn cfg31_ui_json() {
    let temp = tempdir().expect("tempdir");
    const SENTINEL: &str = "UI_JSON_SENTINEL_31";
    let override_arg = format!("user.name={SENTINEL}");

    for args in [
        &["--json", "-c", override_arg.as_str(), "ui"][..],
        &["-c", override_arg.as_str(), "--json", "ui"][..],
        &["-c", override_arg.as_str(), "ui", "--json"][..],
    ] {
        let out = run(args, temp.path());
        assert_eq!(out.status.code(), Some(129), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains(SENTINEL),
            "JSON UI rejection must not echo value for {args:?}: {stderr}"
        );
        let parsed = stderr_single_json(&out);
        assert_eq!(parsed["ok"], false, "args={args:?}");
        assert_eq!(parsed["error_code"], "LBR-CLI-002", "args={args:?}");
        assert_eq!(parsed["exit_code"], 129, "args={args:?}");
    }
}

// ---------------------------------------------------------------------------
// Issue #557 Phase 2/Final (CO-15): JSON, machine, warning, tracing redaction
// ---------------------------------------------------------------------------

#[test]
fn cfg15_json_protected() {
    const SENTINEL: &str = "CFG15_JSON_SECRET_4b8e2c";
    let temp = tempdir().expect("tempdir");
    init_repo_with_commit_via_cli(temp.path());

    for key in ["auth.token.github", "user.password", "vault.roottoken_enc"] {
        let ov = format!("{key}={SENTINEL}");
        for args in [
            vec!["--json", "-c", ov.as_str(), "status"],
            vec!["-c", ov.as_str(), "--json", "status"],
        ] {
            let out = run(&args, temp.path());
            assert_eq!(out.status.code(), Some(129), "args={args:?}");
            assert!(out.stdout.is_empty(), "JSON error must not write stdout");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stderr.contains(SENTINEL),
                "JSON error must never contain protected value; stderr={stderr}"
            );
            let parsed = stderr_single_json(&out);
            assert_eq!(parsed["ok"], false, "args={args:?}");
            assert_eq!(parsed["error_code"], "LBR-CLI-002", "args={args:?}");
            assert_eq!(parsed["exit_code"], 129, "args={args:?}");
        }
    }
}

#[test]
fn cfg15_machine_protected() {
    const SENTINEL: &str = "CFG15_MACHINE_SECRET_6a1f9e";
    let temp = tempdir().expect("tempdir");
    init_repo_with_commit_via_cli(temp.path());

    for key in ["auth.token.github", "user.password", "vault.gpg.seckey_enc"] {
        let ov = format!("{key}={SENTINEL}");
        for args in [
            vec!["--machine", "-c", ov.as_str(), "status"],
            vec!["-c", ov.as_str(), "--machine", "status"],
        ] {
            let out = run(&args, temp.path());
            assert_eq!(out.status.code(), Some(129), "args={args:?}");
            assert!(out.stdout.is_empty(), "machine error must not write stdout");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stderr.contains(SENTINEL),
                "machine error must never contain protected value; stderr={stderr}"
            );
            assert_eq!(
                stderr.trim().lines().count(),
                1,
                "machine mode must emit single-line NDJSON; stderr={stderr}"
            );
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|e| panic!("invalid NDJSON: {e}; stderr={stderr}"));
            assert_eq!(parsed["ok"], false, "args={args:?}");
            assert_eq!(parsed["error_code"], "LBR-CLI-002", "args={args:?}");
            assert_eq!(parsed["exit_code"], 129, "args={args:?}");
        }
    }
}

#[test]
fn cfg15_warning_protected() {
    const SENTINEL: &str = "CFG15_WARNING_SECRET_7e3c5a";
    let temp = tempdir().expect("tempdir");
    init_repo_with_commit_via_cli(temp.path());

    let home = temp.path().join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("mkdir config");

    let ov = format!("auth.token.github={SENTINEL}");
    for extra_flags in [
        vec!["--exit-code-on-warning", "-c", ov.as_str(), "status"],
        vec![
            "--json",
            "--exit-code-on-warning",
            "-c",
            ov.as_str(),
            "status",
        ],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(&extra_flags)
            .current_dir(temp.path())
            .env_clear()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home.join(".libra/system-config.db"),
            )
            .env("LIBRA_TEST", "1")
            // Trigger warning-producing env vars to verify early protected rejection
            // happens before warnings and never leaks the protected value into warnings.
            .env("GIT_LITERAL_PATHSPECS", "bogus-warning-trigger")
            .env("LIBRA_TEST_PREFLIGHT_WARNING", "preflight-warning-probe")
            .output()
            .expect("spawn libra");
        assert_eq!(out.status.code(), Some(129), "args={extra_flags:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
            "warnings/output must never contain protected value; stdout={stdout}, stderr={stderr}"
        );
        assert!(
            !stderr.contains("preflight-warning-probe")
                && !stderr.contains("GIT_LITERAL_PATHSPECS"),
            "protected rejection must exit before runtime/preflight warnings run; stderr={stderr}"
        );
    }
}

#[test]
fn cfg15_tracing_protected() {
    const SENTINEL: &str = "CFG15_TRACING_SECRET_8d2b4f";
    let temp = tempdir().expect("tempdir");
    init_repo_with_commit_via_cli(temp.path());

    let home = temp.path().join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("mkdir config");
    let log_file = temp.path().join("cfg15-trace.log");

    let ov = format!("user.password={SENTINEL}");
    // 1. Human mode with LIBRA_LOG=trace writing to both stderr and file sink.
    let out_file = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["-c", ov.as_str(), "status"])
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra/system-config.db"),
        )
        .env("LIBRA_TEST", "1")
        .env("LIBRA_LOG", "trace")
        .env("LIBRA_LOG_FILE", &log_file)
        .output()
        .expect("spawn libra with trace log file");
    assert_eq!(out_file.status.code(), Some(129));
    let stdout1 = String::from_utf8_lossy(&out_file.stdout);
    let stderr1 = String::from_utf8_lossy(&out_file.stderr);
    let file_log = std::fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !stdout1.contains(SENTINEL) && !stderr1.contains(SENTINEL) && !file_log.contains(SENTINEL),
        "tracing log file and stdio must never contain protected value; stderr={stderr1}; log={file_log}"
    );

    // 2. Human mode with LIBRA_LOG=trace directly on stderr (no file sink).
    let out_stderr = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(["-c", &format!("auth.token.gh={SENTINEL}"), "status"])
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra/system-config.db"),
        )
        .env("LIBRA_TEST", "1")
        .env("LIBRA_LOG", "trace")
        .output()
        .expect("spawn libra with stderr trace");
    assert_eq!(out_stderr.status.code(), Some(129));
    let stdout2 = String::from_utf8_lossy(&out_stderr.stdout);
    let stderr2 = String::from_utf8_lossy(&out_stderr.stderr);
    assert!(
        !stdout2.contains(SENTINEL) && !stderr2.contains(SENTINEL),
        "stderr tracing must never contain protected value; stderr={stderr2}"
    );
}

/// GIC-06 (#663 AC1 & AC2): `LIBRA_TRACE` / `GIT_TRACE` emit shell-quoted
/// built-in command arguments, redact sensitive tokens/credentials/vault keys,
/// refuse symlink trace targets safely, emit `trace: run_command:` on child
/// process launches, and inherit cleanly into spawned Libra subprocesses.
#[test]
fn gic06_trace_builtin_args_redaction_safe_sink_and_child_inheritance() {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    // 1. Built-in command args + Git-compatible shell quoting (spaces & single quotes).
    let spaced_file = "a b.txt";
    fs::write(repo.join(spaced_file), "spaced\n").expect("write spaced file");
    let l1 = run_with_env(
        &["status", "--short", "--", spaced_file],
        &repo,
        "LIBRA_TRACE",
        "1",
    );
    assert_cli_success(&l1, "LIBRA_TRACE=1 status with spaced arg");
    let l1_stderr = String::from_utf8_lossy(&l1.stderr);
    assert!(
        l1_stderr.contains("trace: built-in: libra status --short -- 'a b.txt'"),
        "expected shell-quoted built-in args, got:\n{l1_stderr}"
    );

    let l2 = run_with_env(&["status", "--short"], &repo, "LIBRA_TRACE", "2");
    assert_cli_success(&l2, "LIBRA_TRACE=2 status");
    let l2_stderr = String::from_utf8_lossy(&l2.stderr);
    let ts_re = regex::Regex::new(
        r"(?m)^trace: built-in: [0-9]{4}-[0-9]{2}-[0-9]{2}T\S+ libra status --short$",
    )
    .expect("valid regex");
    assert!(
        ts_re.is_match(&l2_stderr),
        "expected timestamped built-in args, got:\n{l2_stderr}"
    );

    // 2. Credential / token / vault secret redaction across CLI invocations.
    let trace_dir = tempdir().expect("trace dir");
    let redact_file = trace_dir.path().join("redact.trace");
    let redact_str = redact_file.to_str().expect("utf-8 redact path");

    let cfg_vault = run_with_env(
        &["config", "vault.token", "SUPERSECRET_VAULT_99"],
        &repo,
        "LIBRA_TRACE",
        redact_str,
    );
    assert_cli_success(&cfg_vault, "config vault.token");

    let cfg_header = run_with_env(
        &[
            "config",
            "http.extraHeader",
            "Authorization: Bearer SUPERSECRET_BEARER_88",
        ],
        &repo,
        "LIBRA_TRACE",
        redact_str,
    );
    assert_cli_success(&cfg_header, "config http.extraHeader");

    let remote_add = run_with_env(
        &[
            "remote",
            "add",
            "sec",
            "https://alice:SUPERSECRET_URL_77@example.com/org/repo.git",
        ],
        &repo,
        "LIBRA_TRACE",
        redact_str,
    );
    assert_cli_success(&remote_add, "remote add with credentialed url");

    let redact_body = fs::read_to_string(&redact_file).expect("read redact trace");
    assert!(
        redact_body.contains("trace: built-in: libra config vault.token"),
        "missing config vault.token trace:\n{redact_body}"
    );
    assert!(
        redact_body
            .contains("trace: built-in: libra remote add sec https://example.com/org/repo.git"),
        "missing redacted remote url trace:\n{redact_body}"
    );
    for secret in [
        "SUPERSECRET_VAULT_99",
        "SUPERSECRET_BEARER_88",
        "SUPERSECRET_URL_77",
    ] {
        assert!(
            !redact_body.contains(secret),
            "trace log leaked secret {secret}:\n{redact_body}"
        );
    }

    // 3. Safe sink path handling: symlink target must be refused without clobbering.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let victim = trace_dir.path().join("victim.txt");
        fs::write(&victim, "keep-intact\n").expect("write victim");
        let symlink_sink = trace_dir.path().join("evil-trace.out");
        symlink(&victim, &symlink_sink).expect("create symlink");
        let sym_out = run_with_env(
            &["status", "--short"],
            &repo,
            "LIBRA_TRACE",
            symlink_sink.to_str().expect("utf-8 symlink"),
        );
        assert_cli_success(
            &sym_out,
            "status with symlink trace target must still exit 0",
        );
        let sym_stderr = String::from_utf8_lossy(&sym_out.stderr);
        assert!(
            sym_stderr.contains("warning: LIBRA_TRACE disabled: cannot open trace target"),
            "expected warning on symlink trace target, got:\n{sym_stderr}"
        );
        assert_eq!(
            fs::read_to_string(&victim).expect("read victim"),
            "keep-intact\n",
            "symlink trace sink must never modify target file"
        );
    }

    // 4. `trace: run_command:` + child process inheritance (`DEFER-I663-02` / `DEFER-I663-05`):
    // Post-commit auto-maintenance spawns `libra maintenance run --auto --no-detach`
    // through `trace2::run_traced_git_child`.
    for (env_var, file_name) in [
        ("LIBRA_TRACE", "child-libra.trace"),
        ("GIT_TRACE", "child-git.trace"),
    ] {
        let child_trace = trace_dir.path().join(file_name);
        let child_trace_str = child_trace.to_str().expect("utf-8 child trace");
        let commit_out = run_with_env(
            &[
                "-c",
                "maintenance.auto=true",
                "-c",
                "gc.auto=1",
                "-c",
                "maintenance.autoDetach=false",
                "commit",
                "--allow-empty",
                "-m",
                "trigger auto maintenance",
                "--no-verify",
            ],
            &repo,
            env_var,
            child_trace_str,
        );
        assert_cli_success(&commit_out, &format!("commit with {env_var} child trace"));
        let content = fs::read_to_string(&child_trace).expect("read child trace");
        assert!(
            content
                .lines()
                .any(|l| l.starts_with("trace: built-in: libra commit ")),
            "expected parent built-in commit trace under {env_var}, got:\n{content}"
        );
        assert!(
            content
                .lines()
                .any(|l| l.starts_with("trace: run_command: git maintenance run --auto")),
            "expected run_command trace for child maintenance spawn under {env_var}, got:\n{content}"
        );
        assert!(
            content
                .lines()
                .any(|l| l.starts_with("trace: built-in: libra maintenance run --auto")),
            "expected child libra process to inherit {env_var} and emit built-in trace, got:\n{content}"
        );
    }
}

/// Wave AH R1 regression: `!<shell>` alias tracing must redact secrets embedded
/// inside the alias body (headers, flags, env assignments, URL credentials &
/// query tokens) and forwarded extra args across both `LIBRA_TRACE` and
/// `GIT_TRACE`, while tightening any pre-existing permissive trace sink file
/// to mode `0o600`.
#[test]
fn gic06_shell_alias_trace_redacts_body_secrets_and_enforces_0600_on_existing_sink() {
    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    init_repo_with_commit_via_cli(&repo);

    let alias_body = if cfg!(windows) {
        "!rem -H 'Authorization: Bearer SECRET_BEARER' --token SECRET_TOK \
         API_KEY=SECRET_ENV https://u:URL_PASS@example.com/r.git?token=Q_TOK"
    } else {
        "!true -H 'Authorization: Bearer SECRET_BEARER' --token SECRET_TOK \
         API_KEY=SECRET_ENV https://u:URL_PASS@example.com/r.git?token=Q_TOK"
    };
    let seed = run(
        &["config", "--local", "alias.secretprobe", alias_body],
        &repo,
    );
    assert_cli_success(&seed, "configure shell alias with embedded secrets");

    let trace_dir = tempdir().expect("trace dir");
    for (env_var, file_name) in [
        ("LIBRA_TRACE", "shell-alias-libra.trace"),
        ("GIT_TRACE", "shell-alias-git.trace"),
    ] {
        let trace_file = trace_dir.path().join(file_name);
        // Pre-create with permissive 0o644 permissions to verify fchmod hardening.
        fs::write(&trace_file, "").expect("pre-create trace file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&trace_file, fs::Permissions::from_mode(0o644))
                .expect("set initial 0o644 mode");
        }

        let trace_str = trace_file.to_str().expect("utf-8 trace path");
        let out = run_with_env(
            &["secretprobe", "--password", "EXTRA_PASS_42", "ok-arg"],
            &repo,
            env_var,
            trace_str,
        );
        assert_cli_success(&out, &format!("run shell alias under {env_var}"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&trace_file)
                .expect("stat trace file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o600,
                "{env_var} must tighten pre-existing 0o644 trace file to 0o600, got {mode:o}"
            );
        }

        let trace_content = fs::read_to_string(&trace_file).expect("read shell alias trace");
        let stderr_text = String::from_utf8_lossy(&out.stderr);
        let stdout_text = String::from_utf8_lossy(&out.stdout);
        assert!(
            trace_content
                .lines()
                .any(|line| line.starts_with("trace: run_command:")),
            "expected run_command trace line under {env_var}, got:\n{trace_content}"
        );
        assert!(
            trace_content.contains("ok-arg"),
            "expected benign forwarded arg in trace under {env_var}, got:\n{trace_content}"
        );
        for secret in [
            "SECRET_BEARER",
            "SECRET_TOK",
            "SECRET_ENV",
            "URL_PASS",
            "Q_TOK",
            "EXTRA_PASS_42",
        ] {
            assert!(
                !trace_content.contains(secret)
                    && !stderr_text.contains(secret)
                    && !stdout_text.contains(secret),
                "{env_var} leaked secret {secret:?}:\ntrace={trace_content}\nstderr={stderr_text}"
            );
        }
    }

    // Also verify inline `-c alias.inlineprobe=!...` never leaks secrets to LIBRA_TRACE=1 stderr.
    let inline_spec = format!("alias.inlineprobe={alias_body}");
    let inline_out = run_with_env(
        &["-c", &inline_spec, "inlineprobe", "--token", "INLINE_EXTRA"],
        &repo,
        "LIBRA_TRACE",
        "1",
    );
    assert_cli_success(&inline_out, "run inline -c shell alias under LIBRA_TRACE=1");
    let inline_stderr = String::from_utf8_lossy(&inline_out.stderr);
    assert!(
        inline_stderr
            .lines()
            .any(|line| line.starts_with("trace: run_command:")),
        "expected run_command trace on stderr, got:\n{inline_stderr}"
    );
    for secret in [
        "SECRET_BEARER",
        "SECRET_TOK",
        "SECRET_ENV",
        "URL_PASS",
        "Q_TOK",
        "INLINE_EXTRA",
    ] {
        assert!(
            !inline_stderr.contains(secret),
            "LIBRA_TRACE=1 leaked inline shell alias secret {secret:?}:\n{inline_stderr}"
        );
    }
}
