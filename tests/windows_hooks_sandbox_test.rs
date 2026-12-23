//! Windows repository-hook, rebase --exec, and local-push end-to-end coverage
//! for the native RestrictedToken + JobObject sandbox backend.
//!
//! The suite only performs real OS work on Windows. Other hosts compile a
//! single no-op test so the target stays visible in cross-platform CI.

#[cfg(windows)]
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

#[cfg(windows)]
fn isolated_command(repo: &Path, args: &[&str]) -> Command {
    let home = repo.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("create isolated config directory");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command.args(args).current_dir(repo).env_clear();
    for key in [
        "PATH",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "SYSTEMDRIVE",
        "PATHEXT",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "ProgramData",
        "NUMBER_OF_PROCESSORS",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C");
    command
}

#[cfg(windows)]
fn run_success(repo: &Path, args: &[&str]) -> Output {
    let output = isolated_command(repo, args).output().expect("run libra");
    assert!(
        output.status.success(),
        "libra {args:?} failed (exit {:?}): stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[cfg(windows)]
fn init_repo(repo: &Path, bare: bool) -> Output {
    if bare {
        run_success(repo, &["init", "--bare", "--vault", "false"])
    } else {
        let output = run_success(repo, &["init", "-b", "main", "--vault", "false"]);
        run_success(repo, &["config", "user.name", "Windows Hook Tester"]);
        run_success(repo, &["config", "user.email", "windows-hooks@example.com"]);
        output
    }
}

#[cfg(windows)]
fn initialize_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    init_repo(repo.path(), false);
    repo
}

#[cfg(windows)]
fn commit_file(repo: &Path, file_name: &str, contents: &str, message: &str) -> Output {
    fs::write(repo.join(file_name), contents).expect("write working-tree file");
    run_success(repo, &["add", file_name]);
    isolated_command(repo, &["commit", "--no-gpg-sign", "-m", message])
        .output()
        .expect("run libra commit")
}

#[cfg(windows)]
fn combined_output(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[cfg(windows)]
#[test]
fn commit_pre_commit_ps1_passes_through_windows_sandbox() {
    let repo = initialize_repo();
    let hook = repo
        .path()
        .join(".libra")
        .join("hooks")
        .join("pre-commit.ps1");
    fs::write(
        &hook,
        "Set-Content -LiteralPath (Join-Path $PWD 'pre-commit-pass.marker') -Value 'ran'\n\
         Write-Output 'CUSTOM_PRECOMMIT_PASS'\n\
         exit 0\n",
    )
    .expect("write custom pre-commit.ps1");

    let commit = commit_file(repo.path(), "pass.txt", "hello\n", "passing hook");
    let output = combined_output(&commit);
    assert!(
        commit.status.success(),
        "commit with passing .ps1 hook failed: {output}"
    );
    assert!(
        repo.path().join("pre-commit-pass.marker").is_file(),
        "pre-commit.ps1 did not execute inside the sandbox: {output}"
    );
    assert!(
        !output.contains("WindowsSandboxNotImplemented"),
        "commit hit the unimplemented Windows sandbox path: {output}"
    );
}

#[cfg(windows)]
#[test]
fn commit_pre_commit_ps1_failure_rejects_commit_through_windows_sandbox() {
    let repo = initialize_repo();
    let hook = repo
        .path()
        .join(".libra")
        .join("hooks")
        .join("pre-commit.ps1");
    fs::write(
        &hook,
        "Set-Content -LiteralPath (Join-Path $PWD 'pre-commit-reject.marker') -Value 'ran'\n\
         Write-Output 'CUSTOM_PRECOMMIT_REJECT'\n\
         exit 1\n",
    )
    .expect("write rejecting pre-commit.ps1");

    let commit = commit_file(repo.path(), "reject.txt", "hello\n", "rejecting hook");
    let output = combined_output(&commit);
    assert!(
        !commit.status.success(),
        "failing pre-commit.ps1 must reject the commit: {output}"
    );
    assert!(
        repo.path().join("pre-commit-reject.marker").is_file(),
        "rejecting pre-commit.ps1 did not execute: {output}"
    );
    assert!(
        !output.contains("WindowsSandboxNotImplemented"),
        "rejecting commit hit the unimplemented Windows sandbox path: {output}"
    );
    assert!(
        output.contains("CUSTOM_PRECOMMIT_REJECT") || output.contains("pre-commit"),
        "commit failure should surface the hook failure: {output}"
    );
}

#[cfg(windows)]
#[test]
fn rebase_exec_runs_windows_cmd_command() {
    let repo = initialize_repo();
    let base = commit_file(repo.path(), "base.txt", "base\n", "base");
    assert!(base.status.success(), "initial commit failed");

    run_success(repo.path(), &["switch", "-c", "feature"]);
    let feature = commit_file(repo.path(), "feature.txt", "feature\n", "feature");
    assert!(feature.status.success(), "feature commit failed");

    run_success(repo.path(), &["switch", "main"]);
    let main = commit_file(repo.path(), "main.txt", "main\n", "main advance");
    assert!(main.status.success(), "main commit failed");

    run_success(repo.path(), &["switch", "feature"]);
    let rebase = isolated_command(
        repo.path(),
        &[
            "rebase",
            "--exec",
            "echo rebase-exec-ran>rebase-exec.log",
            "main",
        ],
    )
    .output()
    .expect("run libra rebase --exec");
    let output = combined_output(&rebase);
    assert!(rebase.status.success(), "rebase --exec failed: {output}");
    assert!(
        !output.contains("WindowsSandboxNotImplemented"),
        "rebase --exec hit the unimplemented Windows sandbox path: {output}"
    );
    let marker = fs::read_to_string(repo.path().join("rebase-exec.log"))
        .expect("read marker written by rebase --exec");
    assert_eq!(marker.trim(), "rebase-exec-ran");
}

#[cfg(windows)]
#[test]
fn local_push_dispatches_shebang_pre_receive_and_warns_on_failing_post_receive() {
    let workspace = tempfile::tempdir().expect("workspace");
    let remote_dir = workspace.path().join("remote");
    let local_dir = workspace.path().join("local");
    fs::create_dir_all(&remote_dir).expect("create remote dir");
    fs::create_dir_all(&local_dir).expect("create local dir");

    init_repo(&remote_dir, true);

    let hooks_dir = remote_dir.join("hooks");
    fs::create_dir_all(&hooks_dir).expect("create bare hooks dir");
    fs::write(
        hooks_dir.join("pre-receive"),
        "#!/bin/sh\n: > pre-receive-ran\nexit 0\n",
    )
    .expect("write extensionless pre-receive shebang hook");
    fs::write(
        hooks_dir.join("post-receive.cmd"),
        "@echo off\r\necho post-receive-custom-failure 1>&2\r\nexit /b 7\r\n",
    )
    .expect("write post-receive.cmd hook");

    init_repo(&local_dir, false);
    let commit = commit_file(&local_dir, "push.txt", "push\n", "push payload");
    assert!(commit.status.success(), "local commit failed");

    let remote_arg = remote_dir.to_string_lossy().into_owned();
    run_success(
        &local_dir,
        &["remote", "add", "origin", remote_arg.as_str()],
    );
    let push = isolated_command(&local_dir, &["push", "origin", "main"])
        .output()
        .expect("run libra push");
    let output = combined_output(&push);
    assert!(push.status.success(), "local push failed: {output}");
    assert!(
        !output.contains("os error 193"),
        "pre-receive shebang hook was launched directly instead of dispatched: {output}"
    );
    assert!(
        remote_dir.join("pre-receive-ran").is_file(),
        "pre-receive shebang hook did not run: {output}"
    );
    assert!(
        output.contains("post-receive-custom-failure"),
        "post-receive.cmd output was not forwarded: {output}"
    );
    assert!(
        output.to_ascii_lowercase().contains("warning:") && output.contains("post-receive hook"),
        "failing post-receive hook must record a warning: {output}"
    );
}

#[cfg(windows)]
#[test]
fn local_push_shebang_cmd_interpreter_is_dispatched_through_cmd() {
    let workspace = tempfile::tempdir().expect("workspace");
    let remote_dir = workspace.path().join("remote");
    let local_dir = workspace.path().join("local");
    let tools_dir = workspace.path().join("tools");
    fs::create_dir_all(&remote_dir).expect("create remote dir");
    fs::create_dir_all(&local_dir).expect("create local dir");
    fs::create_dir_all(&tools_dir).expect("create tools dir");

    init_repo(&remote_dir, true);
    let hooks_dir = remote_dir.join("hooks");
    fs::create_dir_all(&hooks_dir).expect("create bare hooks dir");
    fs::write(
        hooks_dir.join("pre-receive"),
        "#!/hook-interpreter.cmd\nignored by cmd interpreter\n",
    )
    .expect("write extensionless cmd-interpreter shebang hook");
    fs::write(
        tools_dir.join("hook-interpreter.cmd"),
        "@echo off\r\n\
         echo shebang-cmd-interpreter-ran>\"%~dp0shebang-interpreter.marker\"\r\n\
         exit /b 0\r\n",
    )
    .expect("write cmd shebang interpreter");

    init_repo(&local_dir, false);
    let commit = commit_file(
        &local_dir,
        "push.txt",
        "cmd shebang\n",
        "cmd shebang payload",
    );
    assert!(commit.status.success(), "local commit failed");

    let remote_arg = remote_dir.to_string_lossy().into_owned();
    run_success(
        &local_dir,
        &["remote", "add", "origin", remote_arg.as_str()],
    );
    let mut paths = vec![tools_dir.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let combined_path = std::env::join_paths(paths)
        .expect("join PATH")
        .to_string_lossy()
        .into_owned();
    let mut push_command = isolated_command(&local_dir, &["push", "origin", "main"]);
    push_command.env("PATH", combined_path);
    let push = push_command.output().expect("run libra push");
    let output = combined_output(&push);
    assert!(push.status.success(), "local push failed: {output}");
    assert!(
        !output.contains("os error 193"),
        "shebang .cmd interpreter was launched directly instead of through cmd: {output}"
    );
    assert!(
        tools_dir.join("shebang-interpreter.marker").is_file(),
        "shebang .cmd interpreter did not run: {output}"
    );
}

#[cfg(not(windows))]
#[test]
fn windows_only_hooks_sandbox_suite_is_noop_off_windows() {}
