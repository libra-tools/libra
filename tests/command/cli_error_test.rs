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
    assert!(stderr.contains("Usage: libra add [OPTIONS] [PATHSPEC]..."));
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

    for args in [
        &["-c", "core.sample", "status"][..],
        &["-ccore.sample", "status"][..],
    ] {
        let output = run_libra(args, temp.path());
        assert_eq!(output.status.code(), Some(129), "args={args:?}");
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert_eq!(report.exit_code, 129);
        assert!(
            stderr.contains("missing '='"),
            "expected missing '=' diagnostic, got: {stderr}"
        );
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
        "include.path",
        "includeIf.onbranch:main.path",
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
