//! Binary-level CLI error rendering and exit code checks.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{path::Path, process::Command};

use tempfile::tempdir;

use super::parse_cli_error_stderr;

fn run_libra(args: &[&str], cwd: &Path) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).unwrap();

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("LIBRA_ERROR_JSON")
        .output()
        .unwrap()
}

#[test]
fn unknown_command_uses_cli_exit_code_and_json_report() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["wat"], temp.path());
    assert_eq!(output.status.code(), Some(129));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.starts_with(
            "libra: 'wat' is not a libra command. See 'libra --help'.\nError-Code: LBR-CLI-001"
        ),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("Hint: a similar subcommand exists:"),
        "missing similar-command hint: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CLI-001");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
}

#[test]
fn help_output_is_not_treated_as_an_error() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["--help"], temp.path());
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.starts_with("Libra: An AI native version control system"));
    assert!(
        stdout.contains("libra help error-codes"),
        "root help should advertise the error code topic: {stdout}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn help_error_codes_topic_prints_error_code_reference() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["help", "error-codes"], temp.path());
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("# Libra CLI Error Codes"));
    assert!(stdout.contains("LBR-CLI-001"));
    assert!(stdout.contains("LBR-REPO-001"));
    assert!(
        !stdout.contains("/Volumes/Data/GitMono/libra"),
        "help output should not leak local filesystem paths: {stdout}"
    );
    assert!(stdout.contains("## How To Change Codes"));
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn version_output_is_not_treated_as_an_error() {
    let temp = tempdir().unwrap();
    let short_output = run_libra(&["-V"], temp.path());
    assert_eq!(short_output.status.code(), Some(0));
    let short_stdout = String::from_utf8_lossy(&short_output.stdout);
    let short_stderr = String::from_utf8_lossy(&short_output.stderr);
    let expected_first = format!("libra {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(short_stdout, format!("{expected_first}\n"));
    assert!(short_stderr.is_empty(), "unexpected stderr: {short_stderr}");

    let output = run_libra(&["--version"], temp.path());
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut lines = stdout.lines();
    assert_eq!(lines.next(), Some(expected_first.as_str()));
    let channel_line = lines.next().expect("--version should report channel line");
    if cfg!(feature = "storage-redb") {
        assert!(
            channel_line.contains("beta") && channel_line.contains("redb"),
            "expected beta/redb channel line, got: {channel_line}"
        );
    } else {
        assert!(
            channel_line.contains("stable") && channel_line.contains("sqlite"),
            "expected stable/sqlite channel line, got: {channel_line}"
        );
    }
    assert!(lines.next().is_none(), "unexpected extra lines: {stdout}");
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn version_subcommand_matches_short_version_outside_repository() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["version"], temp.path());
    let short_output = run_libra(&["-V"], temp.path());

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, short_output.stdout);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("libra {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn version_build_options_exposes_upstream_test_lib_keys_outside_repository() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["version", "--build-options"], temp.path());

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "libra {}\ndefault-hash: sha1\ndefault-ref-storage-format: files\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn version_subcommand_works_inside_repository() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let init = run_libra(&["init"], &repo);
    assert!(init.status.success());

    let plain = run_libra(&["version"], &repo);
    assert_eq!(plain.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        format!("libra {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(plain.stderr.is_empty());

    let build_options = run_libra(&["version", "--build-options"], &repo);
    assert_eq!(build_options.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&build_options.stdout),
        format!(
            "libra {}\ndefault-hash: sha1\ndefault-ref-storage-format: files\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(build_options.stderr.is_empty());
}

#[test]
fn version_subcommand_rejects_invalid_options() {
    let temp = tempdir().unwrap();

    for args in [&["version", "--bad"], &["version", "unexpected"]] {
        let output = run_libra(args, temp.path());
        assert_eq!(output.status.code(), Some(129));
        assert!(output.stdout.is_empty());

        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert!(stderr.starts_with("error: unexpected argument"));
        assert!(stderr.contains("Error-Code: LBR-CLI-002"));
        assert!(stderr.contains("Usage: libra"));
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert_eq!(report.category, "cli");
        assert_eq!(report.exit_code, 129);
    }
}

#[test]
fn global_parse_error_uses_exit_code_2() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["--bad"], temp.path());
    assert_eq!(output.status.code(), Some(129));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.starts_with("error: unexpected argument '--bad' found"));
    assert!(stderr.contains("Error-Code: LBR-CLI-002"));
    assert!(stderr.contains("Usage: libra"));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
}

#[test]
fn command_usage_error_uses_cli_exit_code_and_json_report() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let init = run_libra(&["init"], &repo);
    assert!(init.status.success());

    let output = run_libra(&["add", "--bad"], &repo);
    assert_eq!(output.status.code(), Some(129));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.starts_with("error: unexpected argument '--bad' found"));
    assert!(stderr.contains("Error-Code: LBR-CLI-002"));
    let expected_usage = if cfg!(windows) {
        "Usage: libra.exe add [OPTIONS] [PATHSPEC]..."
    } else {
        "Usage: libra add [OPTIONS] [PATHSPEC]..."
    };
    assert!(stderr.contains(expected_usage));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert_eq!(report.exit_code, 129);
}

#[test]
fn runtime_repo_error_uses_repo_exit_code_and_json_report() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["add", "good.txt"], temp.path());
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
    assert!(stderr.contains("Error-Code: LBR-REPO-001"));
    assert!(
        stderr.contains("Hint: run 'libra init'"),
        "missing init hint in stderr: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert_eq!(report.category, "repo");
    assert_eq!(report.exit_code, 128);
}

#[test]
fn runtime_repo_error_in_git_repo_suggests_conversion() {
    let temp = tempdir().unwrap();
    let git = temp.path().join(".git");
    std::fs::create_dir_all(git.join("objects")).unwrap();
    std::fs::write(git.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    std::fs::write(
        git.join("config"),
        b"[core]\n\trepositoryformatversion = 0\n",
    )
    .unwrap();

    let output = run_libra(&["status"], temp.path());
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert_eq!(
        report.hints.first().map(String::as_str),
        Some("run 'libra init --from-git-repository .' to convert this Git repository to Libra.")
    );
    assert!(
        stderr.contains(
            "\n\nHint: run 'libra init --from-git-repository .' to convert this Git repository to Libra."
        ),
        "expected blank line before conversion hint, got: {stderr}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 (CO-05 / CO-18 / CO-06 / CO-19): Root `-c` CLI error & local `-c`
// ─────────────────────────────────────────────────────────────────────────────

fn run_libra_with_env(
    args: &[&str],
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("create test home");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("LIBRA_ERROR_JSON");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn libra")
}

fn init_cfg557_repo(dir: &Path) {
    let init = run_libra(&["init"], dir);
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let name = run_libra(&["config", "user.name", "Test User"], dir);
    assert!(
        name.status.success(),
        "config user.name failed: {}",
        String::from_utf8_lossy(&name.stderr)
    );
    let email = run_libra(&["config", "user.email", "test@example.com"], dir);
    assert!(
        email.status.success(),
        "config user.email failed: {}",
        String::from_utf8_lossy(&email.stderr)
    );
}

fn init_cfg557_repo_with_commit(dir: &Path) {
    init_cfg557_repo(dir);
    std::fs::write(dir.join("file.txt"), "needle one\nother\nneedle two\n")
        .expect("write tracked file");
    let add = run_libra(&["add", "file.txt"], dir);
    assert!(
        add.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let commit = run_libra_with_env(
        &["commit", "-m", "initial commit", "--no-verify"],
        dir,
        &[
            ("GIT_AUTHOR_NAME", "Author One"),
            ("GIT_AUTHOR_EMAIL", "author@example.com"),
            ("GIT_COMMITTER_NAME", "Committer Two"),
            ("GIT_COMMITTER_EMAIL", "committer@example.com"),
        ],
    );
    assert!(
        commit.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
}

#[test]
fn cfg05_after_subcommand_rejected() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    let output = run_libra(&["status", "-c", "user.name=Alice"], temp.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
    assert!(
        stderr.contains("unexpected argument '-c'"),
        "expected unexpected argument '-c', got: {stderr}"
    );
}

#[test]
fn cfg18_diff_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let baseline = run_libra(&["diff-tree", "-c", "--root", "HEAD"], temp.path());
    assert!(
        baseline.status.success(),
        "baseline diff-tree -c failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let with_root_c = run_libra(
        &["-c", "test.sample=1", "diff-tree", "-c", "--root", "HEAD"],
        temp.path(),
    );
    assert!(
        with_root_c.status.success(),
        "root -c + diff-tree -c failed: {}",
        String::from_utf8_lossy(&with_root_c.stderr)
    );
    assert_eq!(with_root_c.stdout, baseline.stdout);
}

#[test]
fn cfg18_grep_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let baseline = run_libra(&["grep", "-c", "needle"], temp.path());
    assert!(
        baseline.status.success(),
        "baseline grep -c failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let with_root_c = run_libra(
        &["-c", "test.sample=1", "grep", "-c", "needle"],
        temp.path(),
    );
    assert!(
        with_root_c.status.success(),
        "root -c + grep -c failed: {}",
        String::from_utf8_lossy(&with_root_c.stderr)
    );
    assert_eq!(with_root_c.stdout, baseline.stdout);
    let stdout = String::from_utf8_lossy(&with_root_c.stdout);
    assert!(
        stdout.contains("file.txt:2"),
        "expected grep -c match count 'file.txt:2', got: {stdout}"
    );
}

#[test]
fn cfg18_shortlog_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let baseline = run_libra(&["shortlog", "-c", "-s", "HEAD"], temp.path());
    assert!(
        baseline.status.success(),
        "baseline shortlog -c failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let with_root_c = run_libra(
        &["-c", "test.sample=1", "shortlog", "-c", "-s", "HEAD"],
        temp.path(),
    );
    assert!(
        with_root_c.status.success(),
        "root -c + shortlog -c failed: {}",
        String::from_utf8_lossy(&with_root_c.stderr)
    );
    assert_eq!(with_root_c.stdout, baseline.stdout);
    let stdout = String::from_utf8_lossy(&with_root_c.stdout);
    assert!(
        stdout.contains("Committer Two"),
        "expected shortlog -c to group by committer, got: {stdout}"
    );
    assert!(
        !stdout.contains("Author One"),
        "shortlog -c must not group by author, got: {stdout}"
    );
}

#[test]
fn cfg18_ls_files_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());
    std::fs::write(temp.path().join("untracked.txt"), "untracked\n").expect("write untracked");

    let baseline = run_libra(&["ls-files", "-c"], temp.path());
    assert!(
        baseline.status.success(),
        "baseline ls-files -c failed: {}",
        String::from_utf8_lossy(&baseline.stderr)
    );
    let with_root_c = run_libra(&["-c", "test.sample=1", "ls-files", "-c"], temp.path());
    assert!(
        with_root_c.status.success(),
        "root -c + ls-files -c failed: {}",
        String::from_utf8_lossy(&with_root_c.stderr)
    );
    assert_eq!(with_root_c.stdout, baseline.stdout);
    let stdout = String::from_utf8_lossy(&with_root_c.stdout);
    assert_eq!(stdout.trim(), "file.txt");
}

#[test]
fn cfg18_commit_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let output = run_libra_with_env(
        &[
            "-c",
            "test.sample=1",
            "commit",
            "-c",
            "HEAD",
            "--allow-empty",
            "--no-verify",
        ],
        temp.path(),
        &[("GIT_EDITOR", "true")],
    );
    assert!(
        output.status.success(),
        "root -c + commit -c HEAD failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log = run_libra(&["log", "-n", "1", "--format=%s"], temp.path());
    assert!(log.status.success());
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).trim(),
        "initial commit"
    );
}

#[test]
fn cfg18_branch_local() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let output = run_libra(
        &["-c", "test.sample=1", "branch", "-c", "main", "copied"],
        temp.path(),
    );
    assert!(
        output.status.success(),
        "root -c + branch -c failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let branches = run_libra(&["branch", "--list"], temp.path());
    assert!(branches.status.success());
    let stdout = String::from_utf8_lossy(&branches.stdout);
    assert!(
        stdout.contains("main"),
        "original branch must stay: {stdout}"
    );
    assert!(
        stdout.contains("copied"),
        "copied branch must exist: {stdout}"
    );
}

#[test]
fn cfg06_non_utf8() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    let home = temp.path().join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("create test home");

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
            std::ffi::OsString::from("status"),
        ],
        vec![joined_operand, std::ffi::OsString::from("status")],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(&args)
            .current_dir(temp.path())
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .env_remove("LIBRA_ERROR_JSON")
            .output()
            .expect("spawn libra with non-UTF-8 -c");
        assert_eq!(
            output.status.code(),
            Some(129),
            "non-UTF-8 -c must fail cleanly with exit 129, not panic; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked"),
            "non-UTF-8 -c must never trigger env::args panic: {stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "expected LBR-CLI-002, got: {stderr}"
        );
    }
}

#[test]
fn cfg06_long_config() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra(&["--config", "core.sample=1", "status"], temp.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
    assert!(
        stderr.contains("unexpected argument '--config'"),
        "expected unexpected argument '--config', got: {stderr}"
    );
}

#[test]
fn cfg06_missing_operand() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra(&["-c"], temp.path());
    assert_eq!(output.status.code(), Some(129));
    assert!(
        output.stdout.is_empty(),
        "missing -c operand must not write stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error:"),
        "missing -c operand must render default human error, got: {stderr}"
    );
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "missing -c operand must report LBR-CLI-002, got: {stderr}"
    );
    assert!(
        serde_json::from_slice::<serde_json::Value>(&output.stderr).is_err(),
        "missing -c operand must use default human mode, not JSON: {stderr}"
    );
}

#[test]
fn cfg19_missing_equals() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    // LSD-07: valid dotted valueless `-c <key>` without `=` is accepted (Git parity).
    for args in [
        &["-c", "core.sample", "status"][..],
        &["-ccore.sample", "status"][..],
    ] {
        let output = run_libra(args, temp.path());
        assert_eq!(output.status.code(), Some(0), "args={args:?}");
    }

    // Malformed valueless keys without a valid `<section>.<variable>` still exit 129.
    for args in [
        &["-c", "nodot", "status"][..],
        &["-c", ".var", "status"][..],
        &["-c", "core.", "status"][..],
    ] {
        let output = run_libra(args, temp.path());
        assert_eq!(output.status.code(), Some(129), "args={args:?}");
        let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert_eq!(report.exit_code, 129);
    }
}

#[test]
fn cfg19_long_c() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra(&["--c", "core.sample=1", "status"], temp.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
    assert!(
        stderr.contains("unexpected argument '--c'"),
        "expected unexpected argument '--c', got: {stderr}"
    );
}

#[test]
fn cfg27_protected_keys_rejected_redacted() {
    const CANARY: &str = "SECRET_CANARY_E2E_7c1d4b";
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    for key in [
        "vault.env.foo",
        "vault.roottoken_enc",
        "vault.gpg.seckey_enc",
        "auth.token.example",
        "user.password",
        "core.askpass",
        "core.objectformat",
        "upgrade.mode",
    ] {
        let separate = format!("{key}={CANARY}");
        let joined = format!("-c{key}={CANARY}");

        for args in [
            vec!["-c", separate.as_str(), "status"],
            vec![joined.as_str(), "status"],
        ] {
            let output = run_libra(&args, temp.path());
            assert_eq!(
                output.status.code(),
                Some(129),
                "expected exit 129 for protected key {key} ({args:?}); stderr={}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            let (stderr, report) = parse_cli_error_stderr(&output.stderr);
            assert_eq!(report.error_code, "LBR-CLI-002", "key={key}");
            assert_eq!(report.exit_code, 129, "key={key}");
            assert!(
                !stderr.contains(CANARY),
                "stderr must NEVER echo protected value for {key}: {stderr}"
            );
            assert!(
                !stdout.contains(CANARY),
                "stdout must NEVER echo protected value for {key}: {stdout}"
            );
        }
    }

    // Structured output modes (--json / --machine) must also redact the value.
    for mode_flag in ["--json", "--machine"] {
        let arg = format!("vault.roottoken_enc={CANARY}");
        let output = run_libra(&[mode_flag, "-c", &arg, "status"], temp.path());
        assert_eq!(output.status.code(), Some(129), "mode={mode_flag}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains(CANARY) && !stderr.contains(CANARY),
            "{mode_flag} output must not contain canary; stdout={stdout}, stderr={stderr}"
        );
        assert!(
            stderr.contains("LBR-CLI-002") || stdout.contains("LBR-CLI-002"),
            "{mode_flag} output must include LBR-CLI-002; stdout={stdout}, stderr={stderr}"
        );
    }
}

#[test]
fn cfg28_publickey_exemption_allowed() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    let output = run_libra(&["-c", "user.publickey=ssh-ed25519", "status"], temp.path());
    assert!(
        output.status.success(),
        "user.publickey exemption must be allowed via -c; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #557 Phase 2: CO-29 (ui_error), CO-31, CO-13, CO-20, CO-34, CO-14,
// CO-27, CO-28 binary-level CLI verification gates
// ─────────────────────────────────────────────────────────────────────────────

fn run_libra_headless(args: &[&str], cwd: &Path) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("create test home");

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("LIBRA_ERROR_JSON")
        .output()
        .expect("spawn headless libra")
}

fn assert_protected_override_rejected(
    cwd: &Path,
    key: &str,
    sentinel: &str,
    extra_cmd: &[&str],
    expected_msg_fragment: &str,
) {
    let separate_arg = format!("{key}={sentinel}");
    let joined_arg = format!("-c{key}={sentinel}");
    let mut sep_args: Vec<&str> = vec!["-c", separate_arg.as_str()];
    sep_args.extend_from_slice(extra_cmd);
    let mut joined_args: Vec<&str> = vec![joined_arg.as_str()];
    joined_args.extend_from_slice(extra_cmd);

    for args in [sep_args, joined_args] {
        let output = run_libra(&args, cwd);
        assert_eq!(
            output.status.code(),
            Some(129),
            "expected exit 129 for protected key {key} ({args:?}); stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002", "key={key}");
        assert_eq!(report.exit_code, 129, "key={key}");
        assert!(
            !stdout.contains(sentinel),
            "stdout must NEVER echo value for {key}: {stdout}"
        );
        assert!(
            !stderr.contains(sentinel),
            "stderr must NEVER echo value for {key}: {stderr}"
        );
        assert!(
            stderr
                .to_ascii_lowercase()
                .contains(&expected_msg_fragment.to_ascii_lowercase()),
            "expected protected diagnostic containing '{expected_msg_fragment}' for {key}, got: {stderr}"
        );
    }
}

#[test]
fn cfg29_ui_error() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra_headless(&["--json", "ui"], temp.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "headless --json ui must exit 128; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "JSON error must go to stderr, not stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
        .unwrap_or_else(|e| panic!("expected JSON envelope on stderr: {e}; stderr={stderr}"));
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["error_code"], "LBR-UNSUPPORTED-001");
    assert_eq!(parsed["exit_code"], 128);
    if cfg!(all(feature = "gui", target_os = "linux")) {
        let msg = parsed["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("DISPLAY") && msg.contains("WAYLAND_DISPLAY"),
            "expected Linux display-unavailable message, got: {msg}"
        );
    }
}

#[test]
fn cfg31_ui_override_rejected() {
    let temp = tempdir().expect("tempdir");
    const SENTINEL: &str = "UI_VALUE_SENTINEL_31";
    let sep = format!("user.name={SENTINEL}");
    let joined = format!("-cuser.name={SENTINEL}");

    for args in [vec!["-c", sep.as_str(), "ui"], vec![joined.as_str(), "ui"]] {
        let output = run_libra_headless(&args, temp.path());
        assert_eq!(output.status.code(), Some(129), "args={args:?}");
        assert!(output.stdout.is_empty());
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002", "args={args:?}");
        assert_eq!(report.exit_code, 129, "args={args:?}");
        assert!(
            !stderr.contains(SENTINEL),
            "UI override rejection must not echo operand: {stderr}"
        );
    }
}

#[test]
fn cfg31_ui_protected() {
    let temp = tempdir().expect("tempdir");
    const SENTINEL: &str = "UI_PROTECTED_SENTINEL_31_SECRET";
    for key in [
        "vault.roottoken",
        "vault.roottoken_enc",
        "core.objectformat",
        "auth.token.github",
    ] {
        let sep = format!("{key}={SENTINEL}");
        let joined = format!("-c{key}={SENTINEL}");
        for args in [vec!["-c", sep.as_str(), "ui"], vec![joined.as_str(), "ui"]] {
            let output = run_libra_headless(&args, temp.path());
            assert_eq!(output.status.code(), Some(129), "args={args:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let (stderr, report) = parse_cli_error_stderr(&output.stderr);
            assert_eq!(report.error_code, "LBR-CLI-002", "key={key}");
            assert_eq!(report.exit_code, 129, "key={key}");
            assert!(
                !stdout.contains(SENTINEL),
                "stdout leaked sentinel for {key}"
            );
            assert!(
                !stderr.contains(SENTINEL),
                "stderr leaked sentinel for {key}"
            );
        }
    }
}

#[test]
fn cfg31_no_window() {
    let temp = tempdir().expect("tempdir");
    // With DISPLAY/WAYLAND_DISPLAY removed, entering the GUI launch branch would
    // fail with `LBR-UNSUPPORTED-001` (exit 128) naming DISPLAY/WAYLAND_DISPLAY.
    // Receiving `LBR-CLI-002` (exit 129) proves the GUI launch branch was never entered.
    let output = run_libra_headless(&["-c", "user.name=Alice", "ui"], temp.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_ne!(report.error_code, "LBR-UNSUPPORTED-001");
    assert!(
        !stderr.contains("WAYLAND_DISPLAY") && !stderr.contains("DISPLAY"),
        "must not reach GUI display check when -c is present: {stderr}"
    );
}

#[test]
fn cfg31_ui_no_override() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra_headless(&["ui"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    assert_eq!(report.exit_code, 128);
    if cfg!(all(feature = "gui", target_os = "linux")) {
        assert!(
            stderr.contains("DISPLAY") && stderr.contains("WAYLAND_DISPLAY"),
            "expected headless display-unavailable error without -c, got: {stderr}"
        );
    }
}

#[test]
fn cfg31_ui_help() {
    let temp = tempdir().expect("tempdir");
    let output = run_libra_headless(&["ui", "--help"], temp.path());
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Open the Libra desktop window") || stdout.contains("libra ui"),
        "expected ui help output, got: {stdout}"
    );
    assert!(
        stderr.is_empty(),
        "unexpected stderr for ui --help: {stderr}"
    );
}

#[test]
fn cfg13_cancel_revoke() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let output = run_libra_with_env(
        &["-c", "status.branch=true", "status", "--short"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "cancel_and_subsequent_read"),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "cancel_and_subsequent_read hook failed; stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stderr.contains("cfg13_cancel_revoke:ok active=true cancelled=true after_strict=none"),
        "expected cancellation & revocation confirmation, got stderr={stderr}"
    );
    assert!(
        !stdout.contains("## "),
        "subsequent in-process `status --short` must NOT observe cancelled status.branch=true: {stdout}"
    );
    let persisted = run_libra(&["config", "get", "status.branch"], temp.path());
    assert!(
        !persisted.status.success(),
        "cancelled override must not persist in repo config"
    );
}

#[test]
fn cfg13_panic_revoke() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let crash = run_libra_with_env(
        &["-c", "status.branch=true", "status", "--short"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "panic_in_scope"),
        ],
    );
    assert!(
        !crash.status.success(),
        "in-scope panic subprocess must crash with non-zero exit"
    );
    assert_eq!(crash.status.code(), Some(1));
    let crash_stderr = String::from_utf8_lossy(&crash.stderr);
    assert!(
        crash_stderr.contains("CLI thread panicked"),
        "expected CLI worker panic report, got: {crash_stderr}"
    );

    // Fresh restarted CLI subprocess must observe zero leaked or persisted override.
    let restarted_status = run_libra(&["status", "--short"], temp.path());
    assert!(
        restarted_status.status.success(),
        "restarted status failed: {}",
        String::from_utf8_lossy(&restarted_status.stderr)
    );
    let restarted_stdout = String::from_utf8_lossy(&restarted_status.stdout);
    assert!(
        !restarted_stdout.contains("## "),
        "restarted invocation must not see panicked invocation's status.branch=true: {restarted_stdout}"
    );
    let persisted = run_libra(&["config", "get", "status.branch"], temp.path());
    assert!(
        !persisted.status.success(),
        "panicked invocation's override must not persist"
    );
}

#[test]
fn cfg20_detached_revoke() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    let output = run_libra_with_env(
        &["-c", "custom.worker20=ephemeral-val", "status"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "detached_revoke"),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "detached_revoke hook failed; stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stderr.contains(
            "cfg20_worker:ok joined=true after_revoke=none post_revoke_ran=false subsequent=none"
        ),
        "expected observable detached worker join & revocation proof; stderr={stderr}"
    );
    let persisted = run_libra(&["config", "get", "custom.worker20"], temp.path());
    assert!(
        !persisted.status.success(),
        "detached worker override must not persist"
    );
}

#[test]
fn cfg20_worker_join() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    let sink_path = temp.path().join("worker20-sink.txt");
    let sink_str = sink_path.to_str().expect("utf8 sink path");

    let output = run_libra_with_env(
        &["-c", "custom.join20=ephemeral-join", "status"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "worker_join"),
            ("LIBRA_TEST_WORKER_SINK", sink_str),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "worker_join hook failed; stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stderr.contains("cfg20_worker:ok joined=true"),
        "expected observable worker join confirmation; stderr={stderr}"
    );
    assert!(
        stdout.is_empty() && !stdout.contains("ephemeral-join"),
        "joined worker must produce no output after revocation; stdout={stdout}"
    );
    assert!(
        !sink_path.exists(),
        "joined worker must not write to sink file after revocation"
    );
    let persisted = run_libra(&["config", "get", "custom.join20"], temp.path());
    assert!(
        !persisted.status.success(),
        "joined worker override must not persist"
    );
}

#[test]
fn cfg34_copied_cancel() {
    const SENTINEL: &str = "COPIED_SENTINEL_34_CANCEL";
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    let override_arg = format!("custom.copied34={SENTINEL}");

    let output = run_libra_with_env(
        &["-c", &override_arg, "status"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "copied_cancel"),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "copied_cancel hook failed; stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stderr.contains(
            "cfg34_copied:ok joined=true after_revoke=none post_revoke_ran=false subsequent=none"
        ),
        "expected controlled detached worker join exit after cancellation; stderr={stderr}"
    );
    assert!(
        !stdout.contains(SENTINEL) && !stderr.contains(SENTINEL),
        "copied string must not surface in output; stdout={stdout}, stderr={stderr}"
    );
    let persisted = run_libra(&["config", "get", "custom.copied34"], temp.path());
    assert!(
        !persisted.status.success(),
        "copied override must not be readable by subsequent invocation"
    );
}

#[test]
fn cfg34_no_write_no_output() {
    const SENTINEL: &str = "COPIED_OUT_SENTINEL_34_NOWRITE";
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    let sink_path = temp.path().join("copied34-sink.txt");
    let sink_str = sink_path.to_str().expect("utf8 sink path");
    let override_arg = format!("custom.copied34out={SENTINEL}");

    let output = run_libra_with_env(
        &["-c", &override_arg, "status"],
        temp.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_CLI_OVERRIDE_HOOK", "copied_no_write_no_output"),
            ("LIBRA_TEST_WORKER_SINK", sink_str),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "copied_no_write_no_output hook failed; stdout={stdout}, stderr={stderr}"
    );
    assert!(
        stdout.is_empty() && !stdout.contains(SENTINEL),
        "cancelled worker must emit zero stdout; stdout={stdout}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "cancelled worker must not leak sentinel to stderr; stderr={stderr}"
    );
    assert!(
        !sink_path.exists(),
        "cancelled worker must perform zero file persistence"
    );
    let list_out = run_libra(&["config", "list"], temp.path());
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        !list_stdout.contains("custom.copied34out") && !list_stdout.contains(SENTINEL),
        "cancelled worker must perform zero config persistence; list={list_stdout}"
    );
}

#[test]
fn cfg14_objectformat() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in [
        "core.objectformat",
        "CORE.ObjectFormat",
        "Core.objectFormat",
    ] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_OBJ_14",
            &["status"],
            "object format",
        );
    }
}

#[test]
fn cfg14_upgrade() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["upgrade.mode", "UPGRADE.MODE", "upgrade.channel"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_UPG_14",
            &["status"],
            "upgrade",
        );
    }
}

#[test]
fn cfg14_auth_owner() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "auth.token.github",
        "SENTINEL_AUTH_14",
        &["auth", "status"],
        "libra auth",
    );
    assert_protected_override_rejected(
        temp.path(),
        "AUTH.TOKEN.example.com",
        "SENTINEL_AUTH_14_CASE",
        &["status"],
        "libra auth",
    );
}

#[test]
fn cfg14_no_side_effect() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    let before_config = run_libra(&["config", "list"], temp.path());
    assert!(before_config.status.success());
    let before_branches = run_libra(&["branch", "--list"], temp.path());
    assert!(before_branches.status.success());
    let before_head = run_libra(&["rev-parse", "HEAD"], temp.path());
    assert!(before_head.status.success());

    let cases: &[(&str, &[&str])] = &[
        (
            "core.objectformat=sha256",
            &["config", "set", "user.name", "Mutated"],
        ),
        (
            "upgrade.mode=auto",
            &["config", "set", "user.name", "Mutated"],
        ),
        (
            "auth.token.github=SENTINEL_SIDE_14",
            &["config", "set", "user.name", "Mutated"],
        ),
    ];

    for (override_arg, cmd) in cases {
        let mut args = vec!["-c", *override_arg];
        args.extend_from_slice(cmd);
        let output = run_libra(&args, temp.path());
        assert_eq!(output.status.code(), Some(129), "args={args:?}");
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002", "args={args:?}");
        assert!(!stderr.contains("SENTINEL_SIDE_14"));
    }

    assert_eq!(
        run_libra(&["config", "list"], temp.path()).stdout,
        before_config.stdout,
        "reserved-key rejection must not modify persistent config"
    );
    assert_eq!(
        run_libra(&["branch", "--list"], temp.path()).stdout,
        before_branches.stdout,
        "reserved-key rejection must not create branches"
    );
    assert_eq!(
        run_libra(&["rev-parse", "HEAD"], temp.path()).stdout,
        before_head.stdout,
        "reserved-key rejection must not advance HEAD"
    );
    assert!(
        !temp
            .path()
            .join(".libra-test-home/.libra/upgrade/settings.json")
            .exists(),
        "reserved-key rejection must not create upgrade settings"
    );
}

#[test]
fn cfg14_pubkey_allowed() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    for override_arg in ["ssh.pubkey=ssh-ed25519-test", "user.pubkey=test-public-key"] {
        let output = run_libra(&["-c", override_arg, "status"], temp.path());
        assert!(
            output.status.success(),
            "ordinary pubkey {override_arg} must NOT be falsely rejected; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn cfg27_vault_env() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "vault.env.OPENAI_API_KEY",
        "SENTINEL_27_VAULT_ENV",
        &["status"],
        "protected",
    );
}

#[test]
fn cfg27_privkey() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "ssh.privkey",
        "SENTINEL_27_PRIVKEY",
        &["status"],
        "protected",
    );
}

#[test]
fn cfg27_unseal() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "vault.unsealkey",
        "SENTINEL_27_UNSEAL",
        &["status"],
        "protected",
    );
}

#[test]
fn cfg27_root_token() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "vault.roottoken",
        "SENTINEL_27_ROOT_TOKEN",
        &["status"],
        "protected",
    );
}

#[test]
fn cfg27_root_token_enc() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "vault.roottoken_enc",
        "SENTINEL_27_ROOT_ENC",
        &["status"],
        "is protected",
    );
}

#[test]
fn cfg27_gpg_secret() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    assert_protected_override_rejected(
        temp.path(),
        "vault.gpg.seckey_enc",
        "SENTINEL_27_GPG_SEC",
        &["status"],
        "is protected",
    );
}

#[test]
fn cfg27_case() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in [
        "VAULT.ENV.MY_KEY",
        "Vault.UnsealKey",
        "VAULT.RootToken",
        "VAULT.ROOTTOKEN_ENC",
        "Vault.Gpg.Seckey_Enc",
        "SSH.PRIVKEY",
    ] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_27_CASE",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg27_subsection() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in [
        "ssh.Origin.Host.privkey",
        "vault.ssh.MyRemote.privkey",
        "vault.env.Sub.KEY",
    ] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_27_SUBSECTION",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_secret() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    // Must cover both `secret` and `secretkey` samples (CO-28).
    for key in ["app.secret", "app.secretkey", "app.client-secret-key"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_SECRET",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_token() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["app.token", "service.access-token"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_TOKEN",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_password() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["http.password", "proxy.user-password"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_PASSWORD",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_credential() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["app.credential", "cloud.my-credential"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_CREDENTIAL",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_privatekey() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["tls.privatekey", "tls.private-key"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_PRIVATEKEY",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_accesskey() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["s3.accesskey", "s3.access-key"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_ACCESSKEY",
            &["status"],
            "is protected",
        );
    }
}

#[test]
fn cfg28_apikey() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());
    for key in ["ai.apikey", "ai.api-key"] {
        assert_protected_override_rejected(
            temp.path(),
            key,
            "SENTINEL_28_APIKEY",
            &["status"],
            "is protected",
        );
    }
}

// ---------------------------------------------------------------------------
// Issue #557 Phase 2/Final (CO-15): Protected redaction & plain value echo
// ---------------------------------------------------------------------------

#[test]
fn cfg15_human_protected() {
    const SENTINEL: &str = "CFG15_HUMAN_SECRET_9f2a1d";
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo(temp.path());

    for key in [
        "auth.token.github",
        "USER.PASSWORD",
        "vault.roottoken",
        "vault.roottoken_enc",
        "core.objectformat",
        "upgrade.mode",
    ] {
        let sep = format!("{key}={SENTINEL}");
        let joined = format!("-c{key}={SENTINEL}");
        let joined_eq = format!("-c={key}={SENTINEL}");

        for args in [
            vec!["-c", sep.as_str(), "status"],
            vec![joined.as_str(), "status"],
            vec![joined_eq.as_str(), "status"],
        ] {
            let output = run_libra(&args, temp.path());
            assert_eq!(output.status.code(), Some(129), "args={args:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let (stderr, report) = parse_cli_error_stderr(&output.stderr);
            assert_eq!(report.error_code, "LBR-CLI-002", "args={args:?}");
            assert!(
                !stdout.contains(SENTINEL),
                "stdout leaked sentinel: {stdout}"
            );
            assert!(
                !stderr.contains(SENTINEL),
                "stderr leaked sentinel: {stderr}"
            );
            assert!(
                stderr.contains("is protected"),
                "expected fixed protected diagnostic for {args:?}; stderr={stderr}"
            );
        }
    }

    // Even a malformed short cluster carrying a protected key must not leak its value.
    let bad_cluster = format!("-zcuser.password={SENTINEL}");
    let out = run_libra(&[bad_cluster.as_str(), "status"], temp.path());
    assert_eq!(out.status.code(), Some(129));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stdout.contains(SENTINEL),
        "stdout leaked sentinel: {stdout}"
    );
    assert!(
        !stderr.contains(SENTINEL),
        "stderr leaked sentinel: {stderr}"
    );
}

#[test]
fn cfg15_history_plain_value() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    // Plain invalid history config (`commit.gpgSign`) retains existing human echo of plain value.
    let out = run_libra(
        &[
            "-c",
            "commit.gpgSign=INVALID_HIST_VAL_15",
            "commit",
            "--allow-empty",
            "-m",
            "probe",
            "--no-verify",
        ],
        temp.path(),
    );
    assert!(
        !out.status.success(),
        "invalid commit.gpgSign override must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("INVALID_HIST_VAL_15") && stderr.contains("commit.gpgSign"),
        "plain invalid history config override must retain human value echo; stderr={stderr}"
    );
}

#[test]
fn cfg15_non_strict_plain_value() {
    let temp = tempdir().expect("tempdir");
    init_cfg557_repo_with_commit(temp.path());

    // Plain invalid non-strict reader (`core.fileMode`) retains existing human echo.
    let out_fm = run_libra(
        &["-c", "core.fileMode=BAD_NS_BOOL_15", "status"],
        temp.path(),
    );
    assert_eq!(out_fm.status.code(), Some(129));
    let stderr_fm = String::from_utf8_lossy(&out_fm.stderr);
    assert!(
        stderr_fm.contains("BAD_NS_BOOL_15") && stderr_fm.contains("core.filemode"),
        "non-strict core.fileMode invalid override must retain human value echo; stderr={stderr_fm}"
    );

    // Plain invalid `commit.verbose` retains existing human echo.
    let out_cv = run_libra(
        &[
            "-c",
            "commit.verbose=BAD_VERBOSE_15",
            "commit",
            "--allow-empty",
            "-m",
            "probe",
            "--no-verify",
        ],
        temp.path(),
    );
    assert!(!out_cv.status.success());
    let stderr_cv = String::from_utf8_lossy(&out_cv.stderr);
    assert!(
        stderr_cv.contains("BAD_VERBOSE_15") && stderr_cv.contains("commit.verbose"),
        "non-strict commit.verbose invalid override must retain human value echo; stderr={stderr_cv}"
    );
}

/// GIC-14 (#944 AC2 & AC3): global `--bare` enforces worktree-required refusal
/// across every worktree-requiring command (with fine-grained exceptions for
/// dual-mode commands like `diff <rev1> <rev2>`, `diff --no-index`, `grep <rev>`,
/// `reset --soft`, and `log`) and NEVER mutates the working tree or `core.bare`.
///
/// Requires the coordinator `src/cli.rs` join-pass adding
/// `enforce_bare_worktree_guard`.
#[test]
fn gic14_global_bare_enforces_worktree_refusal_across_all_commands() {
    use super::{
        assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    let root = tempdir().expect("tempdir");
    let repo = root.path().join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    std::fs::write(repo.join("file.txt"), "first\n").expect("write v1");
    assert_cli_success(&run_libra_command(&["add", "file.txt"], &repo), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first", "--no-verify"], &repo),
        "commit v1",
    );

    std::fs::write(repo.join("file.txt"), "second\n").expect("write v2");
    assert_cli_success(&run_libra_command(&["add", "file.txt"], &repo), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], &repo),
        "commit v2",
    );

    // Dirty the working tree so any accidental worktree mutation is caught.
    std::fs::write(repo.join("file.txt"), "dirty-local\n").expect("dirty file.txt");
    std::fs::write(repo.join("untracked.txt"), "keep-me\n").expect("untracked file");

    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
            .trim()
            .to_string();
    let config_before = run_libra_command(&["config", "--local", "--list"], &repo);
    assert_cli_success(&config_before, "config list before");

    let storage = repo.join(".libra");
    let storage_str = storage.to_str().expect("utf-8 storage");

    let worktree_commands: &[&[&str]] = &[
        &["--bare", "status"],
        &["--bare", "add", "file.txt"],
        &[
            "--bare",
            "commit",
            "-m",
            "nope",
            "--allow-empty",
            "--no-verify",
        ],
        &["--bare", "checkout", "HEAD"],
        &["--bare", "switch", "main"],
        &["--bare", "diff"],
        &["--bare", "diff", "HEAD"],
        &["--bare", "reset", "--hard", "HEAD"],
        &["--bare", "reset", "--mixed", "HEAD"],
        &["--bare", "reset", "--merge", "HEAD"],
        &["--bare", "reset", "--keep", "HEAD"],
        &["--bare", "restore", "file.txt"],
        &["--bare", "rm", "file.txt"],
        &["--bare", "mv", "file.txt", "moved.txt"],
        &["--bare", "merge", "HEAD"],
        &["--bare", "rebase", "HEAD"],
        &["--bare", "stash", "push"],
        &["--bare", "clean", "-n"],
        &["--bare", "cherry-pick", "HEAD"],
        &["--bare", "revert", "HEAD"],
        &["--bare", "am"],
        &["--bare", "apply"],
        &["--bare", "bisect", "start"],
        &["--bare", "grep", "second"],
    ];

    for argv in worktree_commands {
        let out = run_libra_command(argv, &storage);
        assert!(
            !out.status.success(),
            "expected worktree refusal for {argv:?}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert!(
            stderr.contains("this operation must be run in a work tree"),
            "missing worktree message for {argv:?}: stderr={stderr}"
        );
        assert_eq!(
            report.error_code, "LBR-REPO-003",
            "unexpected error code for {argv:?}: stderr={stderr}"
        );
    }

    // Spot-check `--bare --git-dir=<r/.libra>` from outside the repo.
    for sub in [
        &["add", "file.txt"][..],
        &["status"][..],
        &["reset", "--hard"][..],
    ] {
        let mut argv = vec!["--bare", "--git-dir", storage_str];
        argv.extend_from_slice(sub);
        let out = run_libra_command(&argv, root.path());
        assert!(!out.status.success(), "expected refusal for {argv:?}");
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert!(
            stderr.contains("this operation must be run in a work tree"),
            "stderr={stderr}"
        );
        assert_eq!(report.error_code, "LBR-REPO-003");
    }

    // Dual-mode & bare-capable commands must still succeed under `--bare`.
    let rev_bare = run_libra_command(&["--bare", "rev-parse", "--is-bare-repository"], &storage);
    assert_cli_success(&rev_bare, "--bare rev-parse --is-bare-repository");
    assert_eq!(String::from_utf8_lossy(&rev_bare.stdout).trim(), "true");

    let log_out = run_libra_command(&["--bare", "log", "-1", "--oneline"], &storage);
    assert_cli_success(&log_out, "--bare log");
    assert!(String::from_utf8_lossy(&log_out.stdout).contains("second"));

    let diff_revs = run_libra_command(&["--bare", "diff", "HEAD~1", "HEAD"], &storage);
    assert_cli_success(&diff_revs, "--bare diff HEAD~1 HEAD");
    let diff_stdout = String::from_utf8_lossy(&diff_revs.stdout);
    assert!(
        diff_stdout.contains("-first") && diff_stdout.contains("+second"),
        "expected commit-to-commit diff, got:\n{diff_stdout}"
    );

    let f1 = root.path().join("f1.txt");
    let f2 = root.path().join("f2.txt");
    std::fs::write(&f1, "same\n").expect("write f1");
    std::fs::write(&f2, "same\n").expect("write f2");
    let diff_no_index = run_libra_command(
        &[
            "--bare",
            "diff",
            "--no-index",
            f1.to_str().expect("utf-8 f1"),
            f2.to_str().expect("utf-8 f2"),
        ],
        &storage,
    );
    assert_cli_success(&diff_no_index, "--bare diff --no-index");

    let grep_rev = run_libra_command(&["--bare", "grep", "second", "HEAD"], &storage);
    assert_cli_success(&grep_rev, "--bare grep second HEAD");
    assert!(String::from_utf8_lossy(&grep_rev.stdout).contains("HEAD:file.txt:second"));

    let reset_soft = run_libra_command(&["--bare", "reset", "--soft", "HEAD"], &storage);
    assert_cli_success(&reset_soft, "--bare reset --soft HEAD");

    // Explicit `--work-tree` / `GIT_WORK_TREE` overrides `--bare`.
    let cli_wt_status = run_libra_command(
        &[
            "--bare",
            "--work-tree",
            repo.to_str().expect("utf-8 repo"),
            "status",
            "--short",
            "--no-branch",
        ],
        &storage,
    );
    assert_cli_success(&cli_wt_status, "--bare --work-tree status");
    assert!(String::from_utf8_lossy(&cli_wt_status.stdout).contains("untracked.txt"));

    let env_wt_status = run_libra_command_with_env(
        &["--bare", "status", "--short", "--no-branch"],
        &storage,
        &[("GIT_WORK_TREE", repo.to_str().expect("utf-8 repo"))],
    );
    assert_cli_success(&env_wt_status, "GIT_WORK_TREE --bare status");
    assert!(String::from_utf8_lossy(&env_wt_status.stdout).contains("untracked.txt"));

    // Verify worktree, HEAD, and `core.bare` config were NEVER mutated.
    assert_eq!(
        std::fs::read_to_string(repo.join("file.txt")).expect("read file.txt"),
        "dirty-local\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("untracked.txt")).expect("read untracked.txt"),
        "keep-me\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout).trim(),
        head_before
    );
    let config_after = run_libra_command(&["config", "--local", "--list"], &repo);
    assert_cli_success(&config_after, "config list after");
    assert_eq!(config_before.stdout, config_after.stdout);
    let core_bare = run_libra_command(&["config", "--local", "--get", "core.bare"], &repo);
    assert_cli_success(&core_bare, "get core.bare");
    assert_eq!(String::from_utf8_lossy(&core_bare.stdout).trim(), "false");
}

#[test]
fn gic15_shell_alias_execution_and_git_layout_fallback() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    init_cfg557_repo(&repo);

    // 1. `!<shell>` alias with arg forwarding, exit code propagation, and GIT_PREFIX from subdir.
    let sub = repo.join("a").join("b");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    #[cfg(windows)]
    let alias = {
        std::fs::write(
            repo.join("alias.ps1"),
            r#""cwd=$((Get-Location).Path)|prefix=$env:GIT_PREFIX|args=$($args -join ',')""#,
        )
        .expect("write alias script");
        "alias.shdemo=!pwsh -NoProfile -NonInteractive -File alias.ps1"
    };
    #[cfg(not(windows))]
    let alias = "alias.shdemo=!f() { printf 'cwd=%s|prefix=%s|args=%s,%s' \"$(pwd)\" \"$GIT_PREFIX\" \"$1\" \"$2\"; }; f";
    let out = run_libra(&["-c", alias, "shdemo", "one", "two"], &sub);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let canon_repo = libra::utils::util::normalize_canonical_path(
        std::fs::canonicalize(&repo).expect("canon repo"),
    );
    assert!(
        stdout.contains(&format!("cwd={}", canon_repo.display()))
            && stdout.contains("|prefix=a/b/|args=one,two"),
        "unexpected shell alias output: {stdout}"
    );

    // Non-zero exit code propagation without repo mutation.
    let fail = run_libra(&["-c", "alias.fail42=!exit 42", "fail42"], &repo);
    assert_eq!(fail.status.code(), Some(42));

    // 2. TC-1697 (t0001#5): bare Git-layout repo `[alias] aliasedinit = init` + `mkdir p && cd p && libra aliasedinit`.
    let bare = temp.path().join("bare.git");
    std::fs::create_dir_all(bare.join("objects")).expect("objects");
    std::fs::create_dir_all(bare.join("refs")).expect("refs");
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    std::fs::write(bare.join("config"), "[alias] aliasedinit = init\n").expect("config");
    let nested = bare.join("p");
    std::fs::create_dir(&nested).expect("mkdir p");
    let init_alias = run_libra(&["aliasedinit"], &nested);
    assert!(
        init_alias.status.success(),
        "TC-1697 aliasedinit failed: stderr={}",
        String::from_utf8_lossy(&init_alias.stderr)
    );
    assert!(nested.join(".libra").exists());

    // 3. TC-2378: `alias.rbs = rebase --signoff` expands via alias cascade.
    let rbs_help = run_libra(
        &["-c", "alias.rbs=rebase --signoff", "rbs", "--help"],
        &repo,
    );
    assert!(rbs_help.status.success());
}
