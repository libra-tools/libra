//! Tests push command negotiation and ref update flows against remotes.
//!
//! **Layer:** L1 (most tests). `test_push_invalid_remote` and `test_push_force_with_local_changes`
//! are L2 — require `LIBRA_TEST_GITHUB_TOKEN` or are `#[cfg(unix)]`.

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::{env, fs, process::Command, time::Duration};

use clap::Parser;
use libra::{command::push, utils::test::ChangeDirGuard};
#[cfg(unix)]
use serde_json::Value;
use serial_test::serial;
use tempfile::TempDir;
use tokio::{process::Command as TokioCommand, time::timeout};

use super::{
    assert_cli_success, create_committed_repo_via_cli, init_repo_via_cli, parse_cli_error_stderr,
    run_libra_command,
};
#[cfg(feature = "storage-sqlite")]
use super::{create_committed_sqlite_repo_via_cli, init_sqlite_repo_via_cli};

const CLOUD_ENV_KEYS_TO_REMOVE: &[&str] = &[
    "LIBRA_D1_ACCOUNT_ID",
    "LIBRA_D1_API_TOKEN",
    "LIBRA_D1_DATABASE_ID",
    "LIBRA_STORAGE_ENDPOINT",
    "LIBRA_STORAGE_BUCKET",
    "LIBRA_STORAGE_ACCESS_KEY",
    "LIBRA_STORAGE_SECRET_KEY",
    "LIBRA_STORAGE_TYPE",
    "LIBRA_STORAGE_BACKEND",
];

fn isolate_offline_libra_command(cmd: &mut Command) {
    for key in CLOUD_ENV_KEYS_TO_REMOVE {
        cmd.env_remove(key);
    }
    cmd.env(libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, "1");
}

fn isolate_offline_libra_tokio_command(cmd: &mut TokioCommand) {
    for key in CLOUD_ENV_KEYS_TO_REMOVE {
        cmd.env_remove(key);
    }
    cmd.env(libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, "1");
}

fn libra_command(cwd: &std::path::Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    isolate_offline_libra_command(&mut cmd);
    cmd.current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("USERPROFILE", &home);
    cmd
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_push_ssh_publickey_auth_diagnostic() {
    use super::{
        SSH_PUBLICKEY_AUTH_OUTPUT_MODES, assert_repo_refs_unchanged,
        assert_ssh_publickey_auth_failure, create_ssh_publickey_auth_failure_script,
        snapshot_repo_refs,
    };

    let repo = create_committed_repo_via_cli();
    let ssh = create_ssh_publickey_auth_failure_script(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "git@fixture.invalid:repo"],
            repo.path(),
        ),
        "add SSH fixture remote",
    );
    let branch = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&branch, "show current branch");
    let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
    let refs = snapshot_repo_refs(repo.path());
    for mode in SSH_PUBLICKEY_AUTH_OUTPUT_MODES {
        assert_ssh_publickey_auth_failure(
            &["push", "origin", branch.as_str()],
            repo.path(),
            &ssh,
            mode,
        );
        assert_repo_refs_unchanged(&refs, repo.path(), mode);
    }
}

fn libra_tokio_command(cwd: &std::path::Path) -> TokioCommand {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let mut cmd = TokioCommand::new(env!("CARGO_BIN_EXE_libra"));
    isolate_offline_libra_tokio_command(&mut cmd);
    cmd.current_dir(cwd)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("USERPROFILE", &home);
    cmd
}

/// Helper function: Initialize a temporary Libra repository
fn init_temp_repo() -> TempDir {
    let temp_dir = tempfile::tempdir().expect("Failed to create temporary directory");
    let temp_path = temp_dir.path();

    eprintln!("Temporary directory created at: {temp_path:?}");
    assert!(
        temp_path.is_dir(),
        "Temporary path is not a valid directory"
    );

    let output = libra_command(temp_path)
        .args(["init"])
        .output()
        .expect("Failed to execute libra binary");

    if !output.status.success() {
        panic!(
            "Failed to initialize libra repository: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    eprintln!("Initialized libra repo at: {temp_path:?}");
    temp_dir
}

#[cfg(unix)]
fn configure_local_identity(repo: &Path) {
    let name_out = libra_command(repo)
        .args(["config", "user.name", "Push Test User"])
        .output()
        .expect("failed to configure user.name");
    assert!(
        name_out.status.success(),
        "failed to configure user.name: {}",
        String::from_utf8_lossy(&name_out.stderr)
    );

    let email_out = libra_command(repo)
        .args(["config", "user.email", "push-test@example.com"])
        .output()
        .expect("failed to configure user.email");
    assert!(
        email_out.status.success(),
        "failed to configure user.email: {}",
        String::from_utf8_lossy(&email_out.stderr)
    );
}

#[cfg(unix)]
fn init_local_repo_with_commit(local_dir: &Path, file_name: &str, content: &str, message: &str) {
    fs::create_dir_all(local_dir).expect("failed to create local dir");
    let init_out = libra_command(local_dir)
        .args(["init"])
        .output()
        .expect("failed to init local libra repo");
    assert!(
        init_out.status.success(),
        "local init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    configure_local_identity(local_dir);

    fs::write(local_dir.join(file_name), content).expect("failed to write file");
    let add_out = libra_command(local_dir)
        .args(["add", file_name])
        .output()
        .expect("failed to add file");
    assert!(
        add_out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let commit_out = libra_command(local_dir)
        .args(["commit", "-m", message])
        .output()
        .expect("failed to commit");
    assert!(
        commit_out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );
}

#[cfg(unix)]
fn current_branch_name(repo: &Path) -> String {
    String::from_utf8(
        libra_command(repo)
            .args(["branch", "--show-current"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string()
}

#[cfg(unix)]
fn add_fake_ssh_remote(repo: &Path, remote_dir: &Path) {
    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let remote_add_out = libra_command(repo)
        .args(["remote", "add", "origin", &ssh_remote])
        .output()
        .expect("failed to add ssh remote");
    assert!(
        remote_add_out.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&remote_add_out.stderr)
    );
}

#[cfg(unix)]
fn git_ref_exists(git_dir: &Path, refname: &str) -> bool {
    Command::new("git")
        .args([
            "--git-dir",
            git_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            refname,
        ])
        .output()
        .expect("failed to inspect git ref")
        .status
        .success()
}

#[test]
fn test_push_cli_without_remote_returns_fatal_128() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["push"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(stderr.contains("fatal: no configured push destination"));
    assert!(stderr.contains("Hint:"));
}

#[test]
fn test_push_porcelain_conflicts_with_json() {
    // `--porcelain` and a JSON mode are mutually exclusive; the check runs in
    // `execute_safe` before any remote lookup, so a committed repo (no remote)
    // is enough.
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--json", "push", "--porcelain", "origin", "main"],
        repo.path(),
    );
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("--porcelain"),
        "message: {}",
        report.message
    );
}

#[test]
fn test_push_porcelain_conflicts_with_machine() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--machine", "push", "--porcelain", "origin", "main"],
        repo.path(),
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(129), "stderr: {stderr}");
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn test_push_help_lists_new_flags() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["push", "--help"], repo.path());
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--force-with-lease",
        "--force-if-includes",
        "--thin",
        "--no-thin",
        "--porcelain",
    ] {
        assert!(
            stdout.contains(flag),
            "push --help must expose `{flag}`; stdout: {stdout}"
        );
    }
}

#[cfg(unix)]
fn create_fake_ssh_script(root: &Path) -> PathBuf {
    let script_path = root.join("fake_ssh.sh");
    let script = r#"#!/bin/sh
set -eu

if [ -n "${LIBRA_TEST_SSH_LOG:-}" ]; then
  printf '%s\n' "$@" >> "$LIBRA_TEST_SSH_LOG"
  printf -- '---\n' >> "$LIBRA_TEST_SSH_LOG"
fi

if [ "${LIBRA_TEST_SSH_FAIL:-}" = "hostkey" ]; then
  echo "Host key verification failed." >&2
  exit 255
fi

remote_cmd=""
for arg in "$@"; do
  remote_cmd="$arg"
done

if [ -z "$remote_cmd" ]; then
  echo "missing remote command" >&2
  exit 2
fi

exec sh -c "$remote_cmd"
"#;
    fs::write(&script_path, script).expect("failed to write fake ssh script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path)
            .expect("failed to stat fake ssh script")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("failed to chmod fake ssh script");
    }
    script_path
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_force_flag_parsing() {
    let temp_repo = init_temp_repo();
    let temp_path = temp_repo.path();
    let _guard = ChangeDirGuard::new(temp_path);

    // Test that --force flag is correctly parsed
    let args = push::PushArgs::parse_from(["push", "--force", "origin", "main"]);
    assert!(args.force);

    // Test that -f flag is correctly parsed
    let args = push::PushArgs::parse_from(["push", "-f", "origin", "main"]);
    assert!(args.force);
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_file_remote_fails_without_reflog() {
    // local file remotes are supported (HP-07): push to a local Libra target and
    // assert the push succeeds and records the remote-tracking reflog.
    let remote_dir = tempfile::tempdir().unwrap();
    let remote_path = remote_dir.path();
    let init_remote = libra_command(remote_path)
        .args(["init", "--bare"])
        .output()
        .expect("init remote");
    assert!(init_remote.status.success(), "init remote failed");

    // local repo
    let local_dir = tempfile::tempdir().unwrap();
    let local_path = local_dir.path();
    let _guard = ChangeDirGuard::new(local_path);
    let out = libra_command(local_path)
        .args(["init"])
        .output()
        .expect("init");
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = libra_command(local_path)
        .args(["config", "user.name", "Push Test User"])
        .output()
        .expect("set user.name");
    assert!(
        out.status.success(),
        "set user.name failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = libra_command(local_path)
        .args(["config", "user.email", "push-test@example.com"])
        .output()
        .expect("set user.email");
    assert!(
        out.status.success(),
        "set user.email failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // add file + commit
    std::fs::write(local_path.join("file.txt"), "hello").unwrap();
    let out = libra_command(local_path)
        .args(["add", "file.txt"])
        .output()
        .expect("add");
    assert!(
        out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = libra_command(local_path)
        .args(["commit", "-m", "init"])
        .output()
        .expect("commit");
    assert!(
        out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // add remote (local path, will be treated as file://)
    let out = libra_command(local_path)
        .args(["remote", "add", "origin", remote_path.to_str().unwrap()])
        .output()
        .expect("remote add");
    assert!(
        out.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // push should succeed against the local Libra target
    let out = libra_command(local_path)
        .args(["push", "origin", "main"])
        .output()
        .expect("push");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "push to a local Libra target should succeed, got: {stderr}"
    );

    // the remote-tracking ref reflog is now written
    let store = libra::storage::runtime::open_git_store_read_only(&local_path.join(".libra"))
        .await
        .expect("open git store");
    let entries = store
        .list_reflog("refs/remotes/origin/main", None, Some(1))
        .await
        .expect("list_reflog should succeed");
    let entry = entries.into_iter().next();
    assert!(
        entry.is_some(),
        "remote-tracking reflog should be recorded after a successful local push"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Test pushing to an invalid remote repository with timeout
async fn test_push_invalid_remote() {
    if std::env::var("LIBRA_TEST_GITHUB_TOKEN").map_or(true, |v| v.is_empty()) {
        eprintln!("skipped (LIBRA_TEST_GITHUB_TOKEN not set)");
        return;
    }
    // Need a born `main` so `--set-upstream-to origin/main` can target it.
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();
    let _guard = ChangeDirGuard::new(temp_path);

    eprintln!("Starting test: push to invalid remote");

    // Configure an invalid remote repository
    eprintln!("Adding invalid remote: https://invalid-url.example/repo.git");
    let remote_output = libra_tokio_command(temp_path)
        .args([
            "remote",
            "add",
            "origin",
            "https://invalid-url.example/repo.git",
        ])
        .output()
        .await
        .expect("Failed to add remote");

    assert!(
        remote_output.status.success(),
        "Failed to add remote: {}",
        String::from_utf8_lossy(&remote_output.stderr)
    );

    // Set upstream branch
    eprintln!("Setting upstream to origin/main");
    let branch_output = libra_tokio_command(temp_path)
        .args(["branch", "--set-upstream-to", "origin/main"])
        .output()
        .await
        .expect("Failed to set upstream branch");

    assert!(
        branch_output.status.success(),
        "Failed to set upstream: {}",
        String::from_utf8_lossy(&branch_output.stderr)
    );

    // Attempt to push with 15-second timeout to avoid hanging CI
    eprintln!("Attempting 'libra push' with 15s timeout...");
    let push_result = timeout(Duration::from_secs(15), async {
        libra_tokio_command(temp_path).arg("push").output().await
    })
    .await;

    match push_result {
        // Timeout occurred — this is expected for unreachable remotes
        Err(_) => {
            eprintln!("Push timed out after 15 seconds — expected for invalid remote");
        }
        // Command completed within timeout
        Ok(Ok(output)) => {
            eprintln!("Push completed (status: {:?})", output.status);
            // Push to invalid remote should fail
            assert!(
                !output.status.success(),
                "Push should fail when remote is unreachable"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.trim().is_empty(),
                "Expected error message in stderr, but was empty"
            );

            eprintln!("Push failed as expected: {stderr}");
        }
        // Failed to start the command
        Ok(Err(e)) => {
            panic!("Failed to run 'libra push' command: {e}");
        }
    }

    eprintln!("test_push_invalid_remote passed");
}

#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_force_with_local_changes() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    // Create a bare remote repository
    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    // Set up local repo with initial commit and push
    fs::create_dir_all(&local_dir).expect("failed to create local dir");
    let init_out = libra_command(&local_dir)
        .args(["init"])
        .output()
        .expect("failed to init local libra repo");
    assert!(
        init_out.status.success(),
        "local init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    configure_local_identity(&local_dir);

    fs::write(local_dir.join("file.txt"), "initial content").expect("failed to write file");
    let add_out = libra_command(&local_dir)
        .args(["add", "file.txt"])
        .output()
        .expect("failed to add file");
    assert!(add_out.status.success());
    let commit_out = libra_command(&local_dir)
        .args(["commit", "-m", "initial commit"])
        .output()
        .expect("failed to commit");
    assert!(commit_out.status.success());

    let current_branch = String::from_utf8(
        libra_command(&local_dir)
            .args(["branch", "--show-current"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let remote_add_out = libra_command(&local_dir)
        .args(["remote", "add", "origin", &ssh_remote])
        .output()
        .expect("failed to add ssh remote");
    assert!(remote_add_out.status.success());

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed to push");
    assert!(
        push_out.status.success(),
        "initial push should succeed, stderr: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    // Record the initial remote HEAD
    let initial_head = String::from_utf8(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{current_branch}"),
            ])
            .output()
            .expect("failed to read remote head")
            .stdout,
    )
    .expect("hash not utf8")
    .trim()
    .to_string();

    // Amend the commit locally to create divergent history
    fs::write(local_dir.join("file.txt"), "force pushed content").expect("failed to overwrite");
    let add_out = libra_command(&local_dir)
        .args(["add", "file.txt"])
        .output()
        .expect("failed to add");
    assert!(add_out.status.success());
    let commit_out = libra_command(&local_dir)
        .args(["commit", "-m", "divergent commit"])
        .output()
        .expect("failed to commit");
    assert!(commit_out.status.success());

    // Force push should succeed and update the remote
    let force_push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "--force", "origin", &current_branch])
        .output()
        .expect("failed to force push");
    assert!(
        force_push_out.status.success(),
        "force push should succeed, stderr: {}",
        String::from_utf8_lossy(&force_push_out.stderr)
    );

    // Verify that the remote HEAD changed
    let final_head = String::from_utf8(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{current_branch}"),
            ])
            .output()
            .expect("failed to read remote head")
            .stdout,
    )
    .expect("hash not utf8")
    .trim()
    .to_string();

    assert_ne!(
        initial_head, final_head,
        "force push should have updated the remote HEAD"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_explicit_refspec_uses_destination_branch_name() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);

    let feature_out = libra_command(&local_dir)
        .args(["branch", "feature"])
        .output()
        .expect("failed to create feature branch");
    assert!(
        feature_out.status.success(),
        "feature branch creation failed: {}",
        String::from_utf8_lossy(&feature_out.stderr)
    );
    let release_out = libra_command(&local_dir)
        .args(["branch", "release"])
        .output()
        .expect("failed to create release branch");
    assert!(
        release_out.status.success(),
        "release branch creation failed: {}",
        String::from_utf8_lossy(&release_out.stderr)
    );

    let set_remote_out = libra_command(&local_dir)
        .args(["config", "branch.release.remote", "origin"])
        .output()
        .expect("failed to configure branch.release.remote");
    assert!(
        set_remote_out.status.success(),
        "config branch.release.remote failed: {}",
        String::from_utf8_lossy(&set_remote_out.stderr)
    );
    let set_merge_out = libra_command(&local_dir)
        .args(["config", "branch.release.merge", "refs/heads/stable"])
        .output()
        .expect("failed to configure branch.release.merge");
    assert!(
        set_merge_out.status.success(),
        "config branch.release.merge failed: {}",
        String::from_utf8_lossy(&set_merge_out.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", "feature:release"])
        .output()
        .expect("failed to push explicit refspec");
    assert!(
        push_out.status.success(),
        "explicit refspec push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let release_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            "refs/heads/release",
        ])
        .output()
        .expect("failed to read remote release ref");
    assert!(
        release_ref_out.status.success(),
        "remote release ref should exist, stderr: {}",
        String::from_utf8_lossy(&release_ref_out.stderr)
    );

    let stable_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            "refs/heads/stable",
        ])
        .output()
        .expect("failed to read remote stable ref");
    assert!(
        !stable_ref_out.status.success(),
        "explicit feature:release push should not create refs/heads/stable"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_merge_commit_to_git_remote_succeeds() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(&local_dir, "base.txt", "base\n", "initial commit");
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let branch = current_branch_name(&local_dir);

    let initial_push = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &branch])
        .output()
        .expect("failed to push initial branch");
    assert!(
        initial_push.status.success(),
        "initial push failed: {}",
        String::from_utf8_lossy(&initial_push.stderr)
    );

    let feature_out = libra_command(&local_dir)
        .args(["branch", "feature"])
        .output()
        .expect("failed to create feature branch");
    assert!(
        feature_out.status.success(),
        "feature branch creation failed: {}",
        String::from_utf8_lossy(&feature_out.stderr)
    );
    let checkout_feature = libra_command(&local_dir)
        .args(["checkout", "feature"])
        .output()
        .expect("failed to checkout feature");
    assert!(
        checkout_feature.status.success(),
        "checkout feature failed: {}",
        String::from_utf8_lossy(&checkout_feature.stderr)
    );
    fs::write(local_dir.join("feature.txt"), "feature\n").expect("failed to write feature file");
    let add_feature = libra_command(&local_dir)
        .args(["add", "feature.txt"])
        .output()
        .expect("failed to add feature file");
    assert!(
        add_feature.status.success(),
        "add feature failed: {}",
        String::from_utf8_lossy(&add_feature.stderr)
    );
    let commit_feature = libra_command(&local_dir)
        .args(["commit", "-m", "feature update", "--no-verify"])
        .output()
        .expect("failed to commit feature");
    assert!(
        commit_feature.status.success(),
        "commit feature failed: {}",
        String::from_utf8_lossy(&commit_feature.stderr)
    );

    let checkout_main = libra_command(&local_dir)
        .args(["checkout", &branch])
        .output()
        .expect("failed to checkout main branch");
    assert!(
        checkout_main.status.success(),
        "checkout main failed: {}",
        String::from_utf8_lossy(&checkout_main.stderr)
    );
    fs::write(local_dir.join("main.txt"), "main\n").expect("failed to write main file");
    let add_main = libra_command(&local_dir)
        .args(["add", "main.txt"])
        .output()
        .expect("failed to add main file");
    assert!(
        add_main.status.success(),
        "add main failed: {}",
        String::from_utf8_lossy(&add_main.stderr)
    );
    let commit_main = libra_command(&local_dir)
        .args(["commit", "-m", "main update", "--no-verify"])
        .output()
        .expect("failed to commit main");
    assert!(
        commit_main.status.success(),
        "commit main failed: {}",
        String::from_utf8_lossy(&commit_main.stderr)
    );

    let merge_out = libra_command(&local_dir)
        .args(["merge", "feature"])
        .output()
        .expect("failed to merge feature");
    assert!(
        merge_out.status.success(),
        "merge feature failed: {}",
        String::from_utf8_lossy(&merge_out.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &branch])
        .output()
        .expect("failed to push merge commit");
    assert!(
        push_out.status.success(),
        "push merge commit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&push_out.stdout),
        String::from_utf8_lossy(&push_out.stderr)
    );

    let remote_head_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("failed to read remote head");
    assert!(
        remote_head_out.status.success(),
        "remote head should exist after merge push: {}",
        String::from_utf8_lossy(&remote_head_out.stderr)
    );
}

#[cfg(unix)]
#[test]
#[serial(env, cwd)]
fn test_push_multi_refspec_delete_tags_and_mirror_dry_run() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    // This scenario spans multiple child Git and Libra processes while it
    // asserts against one remote. Hold the process CWD lock so another
    // command test cannot change ambient repository discovery mid-scenario.
    let _cwd_guard = ChangeDirGuard::new(&local_dir);
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let feature_out = libra_command(&local_dir)
        .args(["branch", "feature"])
        .output()
        .expect("failed to create feature branch");
    assert!(
        feature_out.status.success(),
        "feature branch creation failed: {}",
        String::from_utf8_lossy(&feature_out.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--json",
            "push",
            "origin",
            &current_branch,
            "feature:feature",
        ])
        .output()
        .expect("failed to push multi-refspec");
    assert!(
        push_out.status.success(),
        "multi-refspec push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&push_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("multi-refspec push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    let updates = json["data"]["updates"]
        .as_array()
        .expect("updates should be an array");
    assert_eq!(updates.len(), 2, "expected two ref updates: {json}");
    assert!(updates.iter().all(|update| update["kind"] == "update"));
    assert!(
        updates
            .iter()
            .any(|update| { update["remote_ref"] == format!("refs/heads/{current_branch}") })
    );
    assert!(
        updates
            .iter()
            .any(|update| update["remote_ref"] == "refs/heads/feature")
    );

    let feature_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "refs/heads/feature",
        ])
        .output()
        .expect("failed to inspect remote feature ref");
    assert!(
        feature_ref_out.status.success(),
        "remote feature ref should exist after multi-refspec push"
    );

    // CFP-03 AC2 (`TC-2156`): `-u` with a delete refspec (`:feature`) succeeds,
    // deletes the remote ref, and does not create bogus upstream config.
    let upstream_delete_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "-u", "origin", ":feature"])
        .output()
        .expect("failed to execute -u delete push");
    assert!(
        upstream_delete_out.status.success(),
        "-u with a delete refspec should succeed: {}",
        String::from_utf8_lossy(&upstream_delete_out.stderr)
    );
    let feature_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "refs/heads/feature",
        ])
        .output()
        .expect("failed to inspect remote feature ref after -u delete");
    assert!(
        !feature_ref_out.status.success(),
        "-u delete must remove the remote feature ref"
    );

    // Re-push `feature` so the subsequent `--json push origin :feature` check deletes it again.
    let repush_feature = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", "feature"])
        .output()
        .expect("failed to re-push feature");
    assert!(
        repush_feature.status.success(),
        "re-push feature failed: {}",
        String::from_utf8_lossy(&repush_feature.stderr)
    );

    let delete_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "origin", ":feature"])
        .output()
        .expect("failed to delete remote feature ref");
    assert!(
        delete_out.status.success(),
        "delete ref push failed: {}",
        String::from_utf8_lossy(&delete_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&delete_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("delete push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    assert_eq!(json["data"]["updates"][0]["kind"], "delete");
    assert_eq!(
        json["data"]["updates"][0]["remote_ref"],
        "refs/heads/feature"
    );
    let feature_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "refs/heads/feature",
        ])
        .output()
        .expect("failed to inspect remote feature ref after delete");
    assert!(
        !feature_ref_out.status.success(),
        "remote feature ref should be deleted"
    );

    let tag_out = libra_command(&local_dir)
        .args(["tag", "v1.0"])
        .output()
        .expect("failed to create local tag");
    assert!(
        tag_out.status.success(),
        "tag create failed: {}",
        String::from_utf8_lossy(&tag_out.stderr)
    );
    let tags_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--tags", "origin"])
        .output()
        .expect("failed to push tags");
    assert!(
        tags_out.status.success(),
        "--tags push failed: {}",
        String::from_utf8_lossy(&tags_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&tags_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("tags push should emit valid JSON, got: {stdout}\nerror: {e}"));
    assert_eq!(json["data"]["updates"][0]["remote_ref"], "refs/tags/v1.0");
    assert_eq!(
        json["data"]["objects_pushed"], 0,
        "same-tip lightweight tag should reuse the advertised branch history: {json}"
    );
    assert_eq!(
        json["data"]["bytes_pushed"], 32,
        "same-tip lightweight tag should send only the required empty SHA-1 pack: {json}"
    );
    let tag_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "refs/tags/v1.0",
        ])
        .output()
        .expect("failed to inspect remote tag ref");
    assert!(tag_ref_out.status.success(), "remote tag should exist");

    let main_hash = String::from_utf8(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{current_branch}"),
            ])
            .output()
            .expect("failed to read remote main hash")
            .stdout,
    )
    .expect("remote hash should be utf8")
    .trim()
    .to_string();
    assert!(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "update-ref",
                "refs/heads/remote-only",
                &main_hash,
            ])
            .status()
            .expect("failed to create remote-only ref")
            .success()
    );

    let mirror_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--mirror", "--dry-run", "origin"])
        .output()
        .expect("failed to preview mirror push");
    assert!(
        mirror_out.status.success(),
        "mirror dry-run failed: {}",
        String::from_utf8_lossy(&mirror_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&mirror_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("mirror dry-run should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    let updates = json["data"]["updates"]
        .as_array()
        .expect("mirror updates should be an array");
    assert!(updates.iter().any(|update| {
        update["kind"] == "delete" && update["remote_ref"] == "refs/heads/remote-only"
    }));
    let remote_only_ref_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "refs/heads/remote-only",
        ])
        .output()
        .expect("failed to inspect remote-only ref after dry-run");
    assert!(
        remote_only_ref_out.status.success(),
        "mirror dry-run must not delete remote-only ref"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_delete_short_name_resolves_tags_and_errors_on_missing() {
    // Issue #465 regression: `push --delete <short-name>` must resolve the
    // name against the remote's advertised refs (heads, then tags) instead of
    // hardcoding refs/heads/, must delete an advertised tag, and must FAIL —
    // not report Everything up-to-date — when the ref does not exist remotely.
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);

    // Publish the branch so the remote advertises refs/heads/<current>, then
    // create and push a tag.
    let current_branch = current_branch_name(&local_dir);
    let initial_push = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed to push initial branch");
    assert!(
        initial_push.status.success(),
        "initial push failed: {}",
        String::from_utf8_lossy(&initial_push.stderr)
    );

    let tag_out = libra_command(&local_dir)
        .args(["tag", "v1.0"])
        .output()
        .expect("failed to create local tag");
    assert!(
        tag_out.status.success(),
        "tag create failed: {}",
        String::from_utf8_lossy(&tag_out.stderr)
    );
    let push_tag_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "origin", "v1.0"])
        .output()
        .expect("failed to push tag");
    assert!(
        push_tag_out.status.success(),
        "tag push failed: {}",
        String::from_utf8_lossy(&push_tag_out.stderr)
    );
    assert!(
        git_ref_exists(&remote_dir, "refs/tags/v1.0"),
        "remote tag should exist before the delete"
    );

    // Dry-run delete reports the deletion plan without touching the remote.
    let dry_run_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--dry-run", "--delete", "origin", "v1.0"])
        .output()
        .expect("failed to dry-run delete tag");
    assert!(
        dry_run_out.status.success(),
        "dry-run delete of an advertised tag should succeed: {}",
        String::from_utf8_lossy(&dry_run_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&dry_run_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("dry-run delete should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    assert_eq!(json["data"]["dry_run"], true);
    assert_eq!(json["data"]["updates"][0]["kind"], "delete");
    assert_eq!(json["data"]["updates"][0]["remote_ref"], "refs/tags/v1.0");
    assert!(
        git_ref_exists(&remote_dir, "refs/tags/v1.0"),
        "dry-run delete must not remove the remote tag"
    );

    // THE regression: short-name delete removes the remote TAG.
    let delete_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--delete", "origin", "v1.0"])
        .output()
        .expect("failed to delete remote tag by short name");
    assert!(
        delete_out.status.success(),
        "short-name delete of an advertised tag failed: {}",
        String::from_utf8_lossy(&delete_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&delete_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("delete push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    assert_eq!(json["data"]["updates"][0]["kind"], "delete");
    assert_eq!(
        json["data"]["updates"][0]["remote_ref"], "refs/tags/v1.0",
        "short name must resolve to the advertised TAG namespace"
    );
    assert!(
        !git_ref_exists(&remote_dir, "refs/tags/v1.0"),
        "remote tag should be gone after the short-name delete"
    );

    // A short name matching nothing the remote advertises now FAILS (exit
    // 129, LBR-CLI-003) instead of printing Everything up-to-date with exit 0.
    let missing_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--json",
            "push",
            "--delete",
            "origin",
            "zz-nonexistent-probe",
        ])
        .output()
        .expect("failed to attempt missing-ref delete");
    assert!(
        !missing_out.status.success(),
        "deleting an unadvertised ref must fail"
    );
    assert_eq!(
        missing_out.status.code(),
        Some(129),
        "unadvertised delete should exit 129"
    );
    let (_stderr, report) = parse_cli_error_stderr(&missing_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
    assert!(
        report
            .message
            .contains("unable to delete 'zz-nonexistent-probe'"),
        "error must name the ref as typed: {report:?}"
    );

    // Dry-run surfaces the same error before sending anything.
    let dry_missing_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--json",
            "push",
            "--dry-run",
            "--delete",
            "origin",
            "zz-nonexistent-probe",
        ])
        .output()
        .expect("failed to attempt missing-ref dry-run delete");
    assert!(
        !dry_missing_out.status.success(),
        "dry-run delete of an unadvertised ref must fail too"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_delete_short_name_ambiguous_refused() {
    // A short delete name matching BOTH refs/heads/<name> and refs/tags/<name>
    // on the remote is refused (git: "dst refspec matches more than one").
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "origin", &current_branch])
        .output()
        .expect("failed to push branch");
    assert!(
        push_out.status.success(),
        "branch push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let tag_out = libra_command(&local_dir)
        .args(["tag", &current_branch])
        .output()
        .expect("failed to create same-named tag");
    assert!(
        tag_out.status.success(),
        "tag create failed: {}",
        String::from_utf8_lossy(&tag_out.stderr)
    );
    // The short `push origin <name>` form is ambiguous once a same-named tag
    // exists, so publish the tag through its fully-qualified refspec.
    let push_tag_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--json",
            "push",
            "origin",
            &format!("refs/tags/{current_branch}"),
        ])
        .output()
        .expect("failed to push same-named tag");
    assert!(
        push_tag_out.status.success(),
        "tag push failed: {}",
        String::from_utf8_lossy(&push_tag_out.stderr)
    );
    assert!(git_ref_exists(
        &remote_dir,
        &format!("refs/heads/{current_branch}")
    ));
    assert!(git_ref_exists(
        &remote_dir,
        &format!("refs/tags/{current_branch}")
    ));

    // The ambiguous short name is refused and deletes NOTHING.
    let ambiguous_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--delete", "origin", &current_branch])
        .output()
        .expect("failed to attempt ambiguous delete");
    assert!(
        !ambiguous_out.status.success(),
        "ambiguous short-name delete must be refused"
    );
    // Public error contract (docs/commands/push.md error table): exit 129,
    // LBR-CLI-003, message naming the ref, and the qualification hint.
    assert_eq!(
        ambiguous_out.status.code(),
        Some(129),
        "ambiguous delete should exit 129"
    );
    let (_amb_stderr, amb_report) = parse_cli_error_stderr(&ambiguous_out.stderr);
    assert_eq!(amb_report.error_code, "LBR-CLI-003");
    assert_eq!(amb_report.exit_code, 129);
    assert!(
        amb_report.message.contains(&format!(
            "dst refspec '{current_branch}' matches more than one"
        )),
        "unexpected ambiguity message: {amb_report:?}"
    );
    assert!(
        amb_report
            .hints
            .iter()
            .any(|h| h.contains("refs/heads/") && h.contains("refs/tags/")),
        "ambiguity error must hint at the qualified spellings: {amb_report:?}"
    );
    assert!(git_ref_exists(
        &remote_dir,
        &format!("refs/heads/{current_branch}")
    ));
    assert!(git_ref_exists(
        &remote_dir,
        &format!("refs/tags/{current_branch}")
    ));

    // Fully-qualified spellings remain unambiguous and work.
    let delete_tag_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--json",
            "push",
            "origin",
            &format!(":refs/tags/{current_branch}"),
        ])
        .output()
        .expect("failed to delete qualified tag");
    assert!(
        delete_tag_out.status.success(),
        "qualified tag delete failed: {}",
        String::from_utf8_lossy(&delete_tag_out.stderr)
    );
    assert!(!git_ref_exists(
        &remote_dir,
        &format!("refs/tags/{current_branch}")
    ));
    assert!(git_ref_exists(
        &remote_dir,
        &format!("refs/heads/{current_branch}")
    ));
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_explicit_tag_refspec_uses_tag_namespace() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);

    let tag_out = libra_command(&local_dir)
        .args(["tag", "v1.0"])
        .output()
        .expect("failed to create local tag");
    assert!(
        tag_out.status.success(),
        "tag create failed: {}",
        String::from_utf8_lossy(&tag_out.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "origin", "v1.0:release"])
        .output()
        .expect("failed to push explicit tag refspec");
    assert!(
        push_out.status.success(),
        "explicit tag refspec push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&push_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("explicit tag refspec push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    assert_eq!(json["data"]["updates"][0]["local_ref"], "refs/tags/v1.0");
    assert_eq!(
        json["data"]["updates"][0]["remote_ref"],
        "refs/tags/release"
    );

    assert!(
        git_ref_exists(&remote_dir, "refs/tags/release"),
        "explicit tag refspec should create a remote tag ref"
    );
    assert!(
        !git_ref_exists(&remote_dir, "refs/heads/release"),
        "explicit tag refspec must not create a branch with the destination name"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_mirror_non_dry_run_deletes_remote_only_ref() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let initial_push = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed to push initial branch");
    assert!(
        initial_push.status.success(),
        "initial push failed: {}",
        String::from_utf8_lossy(&initial_push.stderr)
    );

    let main_hash = String::from_utf8(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "rev-parse",
                &format!("refs/heads/{current_branch}"),
            ])
            .output()
            .expect("failed to read remote branch hash")
            .stdout,
    )
    .expect("remote hash should be utf8")
    .trim()
    .to_string();
    assert!(
        Command::new("git")
            .args([
                "--git-dir",
                remote_dir.to_str().unwrap(),
                "update-ref",
                "refs/heads/remote-only",
                &main_hash,
            ])
            .status()
            .expect("failed to create remote-only ref")
            .success()
    );
    assert!(
        git_ref_exists(&remote_dir, "refs/heads/remote-only"),
        "remote-only ref should exist before mirror push"
    );

    let mirror_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "--mirror", "origin"])
        .output()
        .expect("failed to run mirror push");
    assert!(
        mirror_out.status.success(),
        "mirror push failed: {}",
        String::from_utf8_lossy(&mirror_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&mirror_out.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("mirror push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    let updates = json["data"]["updates"]
        .as_array()
        .expect("mirror updates should be an array");
    assert!(updates.iter().any(|update| {
        update["kind"] == "delete" && update["remote_ref"] == "refs/heads/remote-only"
    }));
    assert!(
        !git_ref_exists(&remote_dir, "refs/heads/remote-only"),
        "non-dry-run mirror push should delete remote-only ref"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_json_with_set_upstream_keeps_structured_output_clean() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "-u", "origin", &current_branch])
        .output()
        .expect("failed to run json push");
    assert!(
        push_out.status.success(),
        "json push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&push_out.stdout);
    let parsed: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("json push should emit valid JSON, got: {stdout}\nerror: {e}"));
    assert_eq!(parsed["ok"], Value::Bool(true));
    assert_eq!(parsed["command"], Value::String("push".to_string()));
    assert_eq!(
        parsed["data"]["upstream_set"],
        Value::String(format!("origin/{current_branch}"))
    );
    assert_eq!(
        parsed["data"]["updates"][0]["remote_ref"],
        Value::String(format!("refs/heads/{current_branch}"))
    );

    let stderr = String::from_utf8_lossy(&push_out.stderr);
    assert!(
        stderr.trim().is_empty(),
        "json push success should keep stderr clean, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_set_upstream_when_remote_is_already_up_to_date() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let initial_push = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed to run initial push");
    assert!(
        initial_push.status.success(),
        "initial push failed: {}",
        String::from_utf8_lossy(&initial_push.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--json", "push", "-u", "origin", &current_branch])
        .output()
        .expect("failed to run up-to-date -u push");
    assert!(
        push_out.status.success(),
        "up-to-date -u push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&push_out.stdout);
    let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("up-to-date -u push should emit valid JSON, got: {stdout}\nerror: {e}")
    });
    assert_eq!(
        parsed["data"]["upstream_set"],
        Value::String(format!("origin/{current_branch}"))
    );
    assert_eq!(parsed["data"]["updates"], Value::Array(vec![]));
    assert_eq!(parsed["data"]["up_to_date"], Value::Bool(true));

    let remote_config_out = libra_command(&local_dir)
        .args([
            "config",
            "--get",
            &format!("branch.{current_branch}.remote"),
        ])
        .output()
        .expect("failed to read branch remote config");
    assert!(
        remote_config_out.status.success(),
        "config get branch remote failed: {}",
        String::from_utf8_lossy(&remote_config_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&remote_config_out.stdout).trim(),
        "origin"
    );

    let merge_config_out = libra_command(&local_dir)
        .args(["config", "--get", &format!("branch.{current_branch}.merge")])
        .output()
        .expect("failed to read branch merge config");
    assert!(
        merge_config_out.status.success(),
        "config get branch merge failed: {}",
        String::from_utf8_lossy(&merge_config_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&merge_config_out.stdout).trim(),
        format!("refs/heads/{current_branch}")
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_machine_success_is_single_json_line() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["--machine", "push", "origin", &current_branch])
        .output()
        .expect("failed to run machine push");
    assert!(
        push_out.status.success(),
        "machine push failed: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );

    let stdout = String::from_utf8_lossy(&push_out.stdout);
    let non_empty_lines: Vec<_> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine push should emit exactly one JSON line, got: {non_empty_lines:?}"
    );
    let parsed: Value = serde_json::from_str(non_empty_lines[0]).unwrap_or_else(|e| {
        panic!(
            "machine push should emit valid JSON, got: {}\nerror: {e}",
            non_empty_lines[0]
        )
    });
    assert_eq!(parsed["ok"], Value::Bool(true));

    let stderr = String::from_utf8_lossy(&push_out.stderr);
    assert!(
        stderr.trim().is_empty(),
        "machine push success should keep stderr clean, got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
#[serial(env)]
fn test_push_quiet_force_still_emits_warning_and_warning_exit_code() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let other_dir = temp_root.path().join("other");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    init_local_repo_with_commit(
        &local_dir,
        "tracked.txt",
        "initial content",
        "initial commit",
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let current_branch = current_branch_name(&local_dir);

    let initial_push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed initial push");
    assert!(
        initial_push_out.status.success(),
        "initial push failed: {}",
        String::from_utf8_lossy(&initial_push_out.stderr)
    );

    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args([
                "clone",
                "--branch",
                &current_branch,
                remote_dir.to_str().unwrap(),
                other_dir.to_str().unwrap(),
            ])
            .status()
            .expect("failed to clone remote")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args([
                "-C",
                other_dir.to_str().unwrap(),
                "config",
                "user.name",
                "Git User"
            ])
            .status()
            .expect("failed to configure git user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args([
                "-C",
                other_dir.to_str().unwrap(),
                "config",
                "user.email",
                "git-user@example.com",
            ])
            .status()
            .expect("failed to configure git user.email")
            .success()
    );
    fs::write(other_dir.join("remote.txt"), "remote change").expect("failed to write remote file");
    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args(["-C", other_dir.to_str().unwrap(), "add", "remote.txt"])
            .status()
            .expect("failed to add remote file")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args([
                "-C",
                other_dir.to_str().unwrap(),
                "commit",
                "-m",
                "remote change"
            ])
            .status()
            .expect("failed to commit remote change")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(temp_root.path())
            .args([
                "-C",
                other_dir.to_str().unwrap(),
                "push",
                "origin",
                &current_branch
            ])
            .status()
            .expect("failed to push remote change")
            .success()
    );
    let remote_diverged_out = Command::new("git")
        .current_dir(temp_root.path())
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{current_branch}"),
        ])
        .output()
        .expect("failed to read diverged remote head");
    assert!(
        remote_diverged_out.status.success(),
        "failed to read diverged remote head: {}",
        String::from_utf8_lossy(&remote_diverged_out.stderr)
    );
    let remote_diverged_head = String::from_utf8(remote_diverged_out.stdout)
        .expect("remote head not utf8")
        .trim()
        .to_string();

    fs::write(local_dir.join("tracked.txt"), "local divergent change")
        .expect("failed to write local divergent file");
    let add_out = libra_command(&local_dir)
        .args(["add", "tracked.txt"])
        .output()
        .expect("failed to add local divergent change");
    assert!(
        add_out.status.success(),
        "failed to add local divergent change: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let commit_out = libra_command(&local_dir)
        .args(["commit", "-m", "local divergent change"])
        .output()
        .expect("failed to commit local divergent change");
    assert!(
        commit_out.status.success(),
        "failed to commit local divergent change: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );

    let force_push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .args([
            "--quiet",
            "--exit-code-on-warning",
            "push",
            "--force",
            "origin",
            &current_branch,
        ])
        .output()
        .expect("failed to force push quietly");
    assert_eq!(
        force_push_out.status.code(),
        Some(9),
        "force push with warning exit code should return 9, stderr: {}",
        String::from_utf8_lossy(&force_push_out.stderr)
    );
    assert!(
        force_push_out.stdout.is_empty(),
        "quiet force push should suppress stdout, got: {}",
        String::from_utf8_lossy(&force_push_out.stdout)
    );
    let stderr = String::from_utf8_lossy(&force_push_out.stderr);
    assert!(
        stderr.contains("warning: force push overwrites remote history"),
        "quiet force push should preserve warning output, got: {stderr}"
    );

    let final_remote_out = Command::new("git")
        .current_dir(temp_root.path())
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{current_branch}"),
        ])
        .output()
        .expect("failed to read final remote head");
    assert!(
        final_remote_out.status.success(),
        "failed to read final remote head: {}",
        String::from_utf8_lossy(&final_remote_out.stderr)
    );
    let final_remote_head = String::from_utf8(final_remote_out.stdout)
        .expect("final remote head not utf8")
        .trim()
        .to_string();
    assert_ne!(
        remote_diverged_head, final_remote_head,
        "force push should still update the remote ref"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_ssh_remote_via_fake_ssh() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let log_path = temp_root.path().join("fake_ssh.log");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    fs::create_dir_all(&local_dir).expect("failed to create local dir");
    let init_out = libra_command(&local_dir)
        .args(["init"])
        .output()
        .expect("failed to init local libra repo");
    assert!(
        init_out.status.success(),
        "local init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    configure_local_identity(&local_dir);

    fs::write(local_dir.join("hello.txt"), "hello push ssh").expect("failed to write file");
    let add_out = libra_command(&local_dir)
        .args(["add", "hello.txt"])
        .output()
        .expect("failed to add file");
    assert!(
        add_out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let commit_out = libra_command(&local_dir)
        .args(["commit", "-m", "initial commit"])
        .output()
        .expect("failed to commit");
    assert!(
        commit_out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );
    let current_branch = String::from_utf8(
        libra_command(&local_dir)
            .args(["branch", "--show-current"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();
    assert!(
        !current_branch.is_empty(),
        "current branch should not be empty"
    );

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let remote_add_out = libra_command(&local_dir)
        .args(["remote", "add", "origin", &ssh_remote])
        .output()
        .expect("failed to add ssh remote");
    assert!(
        remote_add_out.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&remote_add_out.stderr)
    );

    let push_out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .env("LIBRA_TEST_SSH_LOG", &log_path)
        .args(["push", "origin", &current_branch])
        .output()
        .expect("failed to run push over fake ssh");
    assert!(
        push_out.status.success(),
        "push over SSH should succeed, stderr: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&push_out.stdout);
    assert!(
        stdout.contains("To ") && stdout.contains("->"),
        "push should report success with ref update summary, stdout: {stdout}"
    );

    let remote_head_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{current_branch}"),
        ])
        .output()
        .expect("failed to read remote head");
    assert!(
        remote_head_out.status.success(),
        "remote master branch should exist after push, stderr: {}",
        String::from_utf8_lossy(&remote_head_out.stderr)
    );

    let ssh_log = fs::read_to_string(&log_path).expect("failed to read fake ssh log");
    assert!(
        !ssh_log.contains("StrictHostKeyChecking="),
        "default must defer host key checking to the user's ssh_config (git parity), \
         log:\n{ssh_log}"
    );
    assert!(
        ssh_log.contains("BatchMode=yes"),
        "headless runs must enable BatchMode so ssh fails fast instead of prompting, \
         log:\n{ssh_log}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_ssh_host_key_failure_is_reported() {
    let temp_root = tempfile::tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let local_dir = temp_root.path().join("local");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    fs::create_dir_all(&local_dir).expect("failed to create local dir");
    let init_out = libra_command(&local_dir)
        .args(["init"])
        .output()
        .expect("failed to init local libra repo");
    assert!(
        init_out.status.success(),
        "local init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    configure_local_identity(&local_dir);

    fs::write(local_dir.join("hello.txt"), "hello push ssh fail").expect("failed to write file");
    let add_out = libra_command(&local_dir)
        .args(["add", "hello.txt"])
        .output()
        .expect("failed to add file");
    assert!(
        add_out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let commit_out = libra_command(&local_dir)
        .args(["commit", "-m", "initial commit"])
        .output()
        .expect("failed to commit");
    assert!(
        commit_out.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );
    let current_branch = String::from_utf8(
        libra_command(&local_dir)
            .args(["branch", "--show-current"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();
    assert!(
        !current_branch.is_empty(),
        "current branch should not be empty"
    );

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let remote_add_out = libra_command(&local_dir)
        .args(["remote", "add", "origin", &ssh_remote])
        .output()
        .expect("failed to add ssh remote");
    assert!(
        remote_add_out.status.success(),
        "remote add failed: {}",
        String::from_utf8_lossy(&remote_add_out.stderr)
    );

    for mode in [None, Some("--json"), Some("--machine")] {
        let mut command = libra_command(&local_dir);
        command
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_TEST_SSH_FAIL", "hostkey");
        if let Some(mode) = mode {
            command.arg(mode);
        }
        let output = command
            .args(["push", "origin", &current_branch])
            .output()
            .expect("failed to run push over fake ssh");
        assert_eq!(output.status.code(), Some(128), "{mode:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("\"error_code\""),
            "{mode:?}: missing structured error: {stderr}"
        );
        let (_, report) = super::parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-NET-001", "{mode:?}: {report:?}");
        assert_eq!(report.exit_code, 128, "{mode:?}: {report:?}");
        for expected in [
            "SSH host trust needs confirmation:",
            "SSH host key could not be verified",
            "verify the host fingerprint",
            "trusted provider console",
            "ssh.strictHostKeyChecking",
            "~/.ssh/known_hosts",
        ] {
            assert!(
                report.message.contains(expected),
                "{mode:?}: missing {expected:?}: {report:?}"
            );
        }
        assert_eq!(
            report.hints.iter().map(String::as_str).collect::<Vec<_>>(),
            ["check the remote URL and network connectivity"],
            "{mode:?}: {report:?}"
        );
        assert!(
            !report.message.contains("pkt-line protocol error:"),
            "{mode:?}: {report:?}"
        );
        assert!(
            !report.message.contains("ssh-keyscan"),
            "{mode:?}: {report:?}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for text in [stderr.as_ref(), stdout.as_ref()] {
            assert!(
                !text.contains("Host key verification failed."),
                "raw SSH stderr leaked in {mode:?}: {text}"
            );
        }
    }
    let remote_head_out = Command::new("git")
        .args([
            "--git-dir",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{current_branch}"),
        ])
        .output()
        .expect("failed to read remote head");
    assert!(
        !remote_head_out.status.success(),
        "remote branch should not be created when SSH host-key verification fails"
    );
}

/// `libra push --help` surfaces the EXAMPLES banner so users see the
/// six canonical invocations (default upstream push, named origin/branch
/// push, `-u`, `--force`, `--dry-run`, `--json`) without having to read
/// the design doc. Companion to the cross-cutting `--help` EXAMPLES
/// rollout from `docs/development/commands/_general.md` item B.
#[test]
fn test_push_help_lists_examples_banner() {
    let repo = tempfile::tempdir().expect("tempdir for push --help");
    let output = run_libra_command(&["push", "--help"], repo.path());
    assert!(
        output.status.success(),
        "push --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "push --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra push origin main",
        "libra push -u origin feature-x",
        "libra push --force origin main",
        "libra push --dry-run",
        "libra push --json",
    ] {
        assert!(
            stdout.contains(invocation),
            "push --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[test]
fn push_no_verify_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    // `--no-verify` (bypass the pre-push hook) parses and reaches the runtime.
    // Libra runs no client-side pre-push hook, so it is an accepted no-op; with
    // no configured remote it fails at the push-destination check, NOT at clap.
    let output = run_libra_command(&["push", "--no-verify"], repo.path());
    assert!(!output.status.success(), "push without a remote fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-verify is accepted by the parser: {stderr}"
    );
}

#[test]
fn push_no_progress_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    // `--no-progress` parses and reaches the runtime (the "Compressing/Writing
    // objects" suppression is wired through `progress_output_config`). With no
    // configured remote it fails at the push-destination check, NOT at clap.
    let output = run_libra_command(&["push", "--no-progress"], repo.path());
    assert!(!output.status.success(), "push without a remote fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-progress is accepted by the parser: {stderr}"
    );
    assert!(
        stderr.contains("no configured push destination"),
        "--no-progress reaches the push-destination runtime check: {stderr}"
    );
}

// ── lore.md 2.10: real-git-server interop matrix ────────────────────────────

/// Shared scaffold: bare git remote + libra local repo with one pushed
/// commit, wired over the fake-ssh shim (a REAL `git receive-pack` runs).
#[cfg(unix)]
fn interop_setup(
    temp_root: &Path,
) -> (
    PathBuf, /*remote*/
    PathBuf, /*local*/
    PathBuf, /*ssh*/
) {
    let remote_dir = temp_root.join("remote.git");
    let local_dir = temp_root.join("local");
    let ssh_script = create_fake_ssh_script(temp_root);
    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("init bare remote")
            .success()
    );
    fs::create_dir_all(&local_dir).expect("local dir");
    let init_out = libra_command(&local_dir)
        .args(["init"])
        .output()
        .expect("libra init");
    assert!(init_out.status.success());
    configure_local_identity(&local_dir);
    fs::write(local_dir.join("base.txt"), "base\n").expect("write");
    assert!(
        libra_command(&local_dir)
            .args(["add", "base.txt"])
            .output()
            .expect("add")
            .status
            .success()
    );
    assert!(
        libra_command(&local_dir)
            .args(["commit", "-m", "base", "--no-verify"])
            .output()
            .expect("commit")
            .status
            .success()
    );
    add_fake_ssh_remote(&local_dir, &remote_dir);
    let push = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args(["push", "origin", "main"])
        .output()
        .expect("initial push");
    assert!(
        push.status.success(),
        "initial push: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    (remote_dir, local_dir, ssh_script)
}

/// `--thin` round-trip against a real `git receive-pack`, exercising BOTH
/// server completion paths (index-pack --fix-thin above the unpack limit,
/// unpack-objects below it), with a fixture guaranteeing a real delta win.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_push_thin_roundtrip_real_git_both_unpack_paths() {
    for unpack_limit in ["1", "10000"] {
        let temp_root = tempfile::tempdir().expect("temp root");
        let (remote_dir, local_dir, ssh_script) = interop_setup(temp_root.path());
        assert!(
            Command::new("git")
                .args([
                    "-C",
                    remote_dir.to_str().unwrap(),
                    "config",
                    "receive.unpackLimit",
                    unpack_limit,
                ])
                .status()
                .expect("config unpackLimit")
                .success()
        );
        // Large blob + small edit: guaranteed net delta win.
        let big = "The quick brown fox jumps over the lazy dog. ".repeat(4000);
        fs::write(local_dir.join("large.txt"), &big).expect("write large");
        run_ok(&local_dir, &["add", "large.txt"]);
        run_ok(&local_dir, &["commit", "-m", "large", "--no-verify"]);
        let push = libra_command(&local_dir)
            .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
            .args(["push", "origin", "main"])
            .output()
            .expect("push large");
        assert!(
            push.status.success(),
            "{}",
            String::from_utf8_lossy(&push.stderr)
        );
        // Edit a small region; push THIN.
        let edited = big.replacen("quick", "QUICK-EDITED", 3);
        fs::write(local_dir.join("large.txt"), &edited).expect("edit large");
        run_ok(&local_dir, &["add", "large.txt"]);
        run_ok(&local_dir, &["commit", "-m", "edit", "--no-verify"]);
        let thin = libra_command(&local_dir)
            .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
            .args(["push", "--thin", "origin", "main"])
            .output()
            .expect("thin push");
        assert!(
            thin.status.success(),
            "thin push (unpackLimit={unpack_limit}): {}",
            String::from_utf8_lossy(&thin.stderr)
        );
        assert!(
            String::from_utf8_lossy(&thin.stderr).contains("delta object(s)")
                || String::from_utf8_lossy(&thin.stdout).contains("delta object(s)"),
            "a delta was actually used: {}",
            String::from_utf8_lossy(&thin.stderr)
        );
        // The REAL arbiter: git fsck + content check on the receiving side.
        assert!(
            Command::new("git")
                .args(["-C", remote_dir.to_str().unwrap(), "fsck", "--strict"])
                .status()
                .expect("fsck")
                .success(),
            "remote repo consistent after thin push"
        );
        let shown = Command::new("git")
            .args(["-C", remote_dir.to_str().unwrap(), "show", "main:large.txt"])
            .output()
            .expect("git show");
        assert_eq!(
            String::from_utf8_lossy(&shown.stdout),
            edited,
            "delta replay produced the exact content (unpackLimit={unpack_limit})"
        );
    }
}

/// Capability degrade paths must fail CLEAN (actionable error, nothing sent):
/// stock git does not advertise push-options; atomic can be disabled.
#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_capability_degrades_clean_against_real_git() {
    let temp_root = tempfile::tempdir().expect("temp root");
    let (remote_dir, local_dir, ssh_script) = interop_setup(temp_root.path());
    fs::write(local_dir.join("next.txt"), "x\n").expect("write");
    run_ok(&local_dir, &["add", "next.txt"]);
    run_ok(&local_dir, &["commit", "-m", "next", "--no-verify"]);
    // push-options: NOT advertised by default → clean refusal.
    let out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args(["push", "-o", "ci.skip", "origin", "main"])
        .output()
        .expect("push -o");
    assert!(
        !out.status.success(),
        "unadvertised push-options must refuse"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("push option") || err.contains("push-option"),
        "actionable capability error, not a protocol failure: {err}"
    );
    // atomic: disable advertisement → clean refusal.
    assert!(
        Command::new("git")
            .args([
                "-C",
                remote_dir.to_str().unwrap(),
                "config",
                "receive.advertiseAtomic",
                "false",
            ])
            .status()
            .expect("config")
            .success()
    );
    let out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args(["push", "--atomic", "origin", "main"])
        .output()
        .expect("push --atomic");
    assert!(!out.status.success(), "unadvertised atomic must refuse");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("atomic"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Remote tip unchanged by either refusal.
    let tip = Command::new("git")
        .args([
            "-C",
            remote_dir.to_str().unwrap(),
            "log",
            "--format=%s",
            "-n",
            "1",
            "main",
        ])
        .output()
        .expect("log");
    assert_eq!(String::from_utf8_lossy(&tip.stdout).trim(), "base");
}

/// Push-options round-trip when the server ADVERTISES them (a pre-receive
/// hook dumps $GIT_PUSH_OPTION_*).
#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_options_roundtrip_real_git() {
    use std::os::unix::fs::PermissionsExt;
    let temp_root = tempfile::tempdir().expect("temp root");
    let (remote_dir, local_dir, ssh_script) = interop_setup(temp_root.path());
    assert!(
        Command::new("git")
            .args([
                "-C",
                remote_dir.to_str().unwrap(),
                "config",
                "receive.advertisePushOptions",
                "true",
            ])
            .status()
            .expect("config")
            .success()
    );
    let hook_log = temp_root.path().join("options.log");
    let hook = remote_dir.join("hooks/pre-receive");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nset -eu\ncat >/dev/null\necho \"count=${{GIT_PUSH_OPTION_COUNT:-none}} first=${{GIT_PUSH_OPTION_0:-none}}\" > {}\n",
            hook_log.display()
        ),
    )
    .expect("hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("chmod");
    fs::write(local_dir.join("opt.txt"), "x\n").expect("write");
    run_ok(&local_dir, &["add", "opt.txt"]);
    run_ok(&local_dir, &["commit", "-m", "opt", "--no-verify"]);
    let out = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args(["push", "-o", "ci.skip=true", "origin", "main"])
        .output()
        .expect("push -o");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let logged = fs::read_to_string(&hook_log).expect("hook log");
    assert_eq!(logged.trim(), "count=1 first=ci.skip=true");
}

/// --force-if-includes accept/reject against the real remote: rejected when
/// the tracking tip was never integrated, accepted after integration.
#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_push_force_if_includes_matrix_real_git() {
    let temp_root = tempfile::tempdir().expect("temp root");
    let (remote_dir, local_dir, ssh_script) = interop_setup(temp_root.path());
    // Someone else advances the remote.
    let other = temp_root.path().join("other");
    assert!(
        Command::new("git")
            .args([
                "clone",
                remote_dir.to_str().unwrap(),
                other.to_str().unwrap()
            ])
            .status()
            .expect("clone")
            .success()
    );
    for (key, value) in [("user.name", "o"), ("user.email", "o@o")] {
        assert!(
            Command::new("git")
                .args(["-C", other.to_str().unwrap(), "config", key, value])
                .status()
                .expect("config")
                .success()
        );
    }
    // The bare remote's HEAD points at an unborn `master` — base the other
    // clone's work on the real branch.
    assert!(
        Command::new("git")
            .args([
                "-C",
                other.to_str().unwrap(),
                "checkout",
                "-b",
                "work",
                "origin/main",
            ])
            .status()
            .expect("checkout work")
            .success()
    );
    fs::write(other.join("remote-change.txt"), "r\n").expect("write");
    for argv in [
        vec!["add", "remote-change.txt"],
        vec!["commit", "-m", "remote change"],
        vec!["push", "origin", "HEAD:main"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(other.to_str().unwrap())
            .args(&argv)
            .output()
            .expect("other git");
        assert!(
            out.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Local: FETCH (tracking learns the new tip) but do NOT integrate; make
    // a divergent local commit.
    let fetch = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args(["fetch", "origin"])
        .output()
        .expect("fetch");
    assert!(
        fetch.status.success(),
        "{}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    fs::write(local_dir.join("local-change.txt"), "l\n").expect("write");
    run_ok(&local_dir, &["add", "local-change.txt"]);
    run_ok(&local_dir, &["commit", "-m", "local change", "--no-verify"]);
    // Lease alone would pass (tracking == remote), but the tracking tip was
    // never INTEGRATED → --force-if-includes rejects.
    let rejected = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args([
            "push",
            "--force-with-lease",
            "--force-if-includes",
            "origin",
            "main",
        ])
        .output()
        .expect("push rejected");
    assert!(
        !rejected.status.success(),
        "unintegrated tracking tip must reject: {}",
        String::from_utf8_lossy(&rejected.stdout)
    );
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("integrated"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    // Integrate (merge the tracking ref), then the same push is accepted.
    let merge = libra_command(&local_dir)
        .args(["merge", "origin/main", "-m", "integrate"])
        .output()
        .expect("merge");
    assert!(
        merge.status.success(),
        "{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let accepted = libra_command(&local_dir)
        .env("LIBRA_SSH_COMMAND", ssh_script.to_str().unwrap())
        .args([
            "push",
            "--force-with-lease",
            "--force-if-includes",
            "origin",
            "main",
        ])
        .output()
        .expect("push accepted");
    assert!(
        accepted.status.success(),
        "integrated tip must be accepted: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
}

#[cfg(unix)]
fn run_ok(dir: &Path, argv: &[&str]) {
    let out = libra_command(dir).args(argv).output().expect("run libra");
    assert!(
        out.status.success(),
        "{argv:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_libra_target_updates_ref() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // Create an empty local Libra target (bare, so no checked-out branch is
    // protected against updates).
    let target = tempfile::tempdir().unwrap();
    let init = run_libra_command(&["init", "--bare"], target.path());
    assert_cli_success(&init, "init bare target");

    // Push the current branch directly to the local path (no configured remote).
    let out = run_libra_command(
        &["push", target.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert_cli_success(&out, "push local libra target");

    // The target now advertises the pushed branch.
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote local target");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains(&format!("refs/heads/{branch}")),
        "target should advertise the pushed branch, got: {stdout}"
    );

    // P2: relative path, file:// URL and configured local path remote all work.
    let relative = repo_dir.join("relative-target");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", relative.to_str().unwrap()], &repo_dir),
        "init relative target",
    );
    assert_cli_success(
        &run_libra_command(&["push", "./relative-target", branch.as_str()], &repo_dir),
        "push relative path",
    );
    let url = format!("file://{}", relative.to_str().unwrap());
    assert_cli_success(
        &run_libra_command(&["push", url.as_str(), branch.as_str()], &repo_dir),
        "push file URL",
    );
    libra::internal::config::ConfigKv::set("remote.localtarget.url", url.as_str(), false)
        .await
        .expect("set local push remote");
    assert_cli_success(
        &run_libra_command(&["push", "localtarget", branch.as_str()], &repo_dir),
        "push configured local path remote",
    );

    // P3: --dry-run writes nothing.
    let dry = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--bare", dry.path().to_str().unwrap()], &repo_dir),
        "init dry target",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--dry-run",
                dry.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "push --dry-run",
    );
    let dry_ls = run_libra_command(&["ls-remote", dry.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&dry_ls, "ls-remote dry target");
    assert!(
        !String::from_utf8_lossy(&dry_ls.stdout).contains(&format!("refs/heads/{branch}")),
        "P3: --dry-run must not create the target ref"
    );

    // P4: --porcelain emits Git-shaped per-ref lines.
    let porcelain_target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", porcelain_target.path().to_str().unwrap()],
            &repo_dir,
        ),
        "init porcelain target",
    );
    let porcelain = run_libra_command(
        &[
            "push",
            "--porcelain",
            porcelain_target.path().to_str().unwrap(),
            branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&porcelain, "push --porcelain");
    let porcelain = String::from_utf8_lossy(&porcelain.stdout);
    assert!(
        porcelain.contains(&format!("refs/heads/{branch}:refs/heads/{branch}")),
        "P4: porcelain line names source and destination: {porcelain}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_libra_hash_mismatch_leaves_refs_unchanged() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--bare",
                "--object-format",
                "sha256",
                "--vault",
                "false",
                target.path().to_str().unwrap(),
            ],
            &repo_dir,
        ),
        "init sha256 bare target",
    );

    fn snapshot_objects(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        fn walk(
            root: &std::path::Path,
            dir: &std::path::Path,
            out: &mut Vec<(std::path::PathBuf, Vec<u8>)>,
        ) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else if path.is_file() {
                    out.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(&path).unwrap_or_default(),
                    ));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &root.join("objects"), &mut out);
        out.sort();
        out
    }

    let before_ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    let before_reflog = run_libra_command(&["reflog", "show", "refs/heads/main"], target.path());
    let before_objects = snapshot_objects(target.path());
    let out = run_libra_command(
        &["push", target.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(!out.status.success(), "P10: hash mismatch must fail");
    let (human, _report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        human.to_lowercase().contains("object format")
            || human.to_lowercase().contains("object-format")
            || human.to_lowercase().contains("sha256"),
        "P10: diagnostic names the format mismatch: {human}"
    );
    let after_ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_eq!(after_ls.stdout, before_ls.stdout, "P10: refs unchanged");
    let after_reflog = run_libra_command(&["reflog", "show", "refs/heads/main"], target.path());
    assert_eq!(
        after_reflog.stdout, before_reflog.stdout,
        "P10: reflog unchanged"
    );
    assert_eq!(
        snapshot_objects(target.path()),
        before_objects,
        "P10: objects unchanged"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_atomic_follow_tags_and_mirror() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let branch = String::from_utf8_lossy(
        &run_libra_command(&["branch", "--show-current"], &repo_dir).stdout,
    )
    .trim()
    .to_string();
    let base =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();

    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", target.path().to_str().unwrap()],
            &repo_dir,
        ),
        "init bare target",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", target.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "seed target",
    );
    fs::write(repo_dir.join("divergent.txt"), "d").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "."], &repo_dir),
        "add divergent",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "divergent", "--no-verify"], &repo_dir),
        "commit divergent",
    );
    let divergent =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(
            &["push", target.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "push divergent",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", base.as_str()], &repo_dir),
        "reset base",
    );
    fs::write(repo_dir.join("sibling.txt"), "s").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add sibling");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sibling", "--no-verify"], &repo_dir),
        "commit sibling",
    );
    let sibling =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "other", sibling.as_str()], &repo_dir),
        "branch other",
    );

    // O1: one rejected ref leaves the atomic push's other ref unwritten.
    let atomic = run_libra_command(
        &[
            "push",
            "--atomic",
            target.path().to_str().unwrap(),
            branch.as_str(),
            "other",
        ],
        &repo_dir,
    );
    assert!(!atomic.status.success(), "O1: non-ff atomic push must fail");
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    let ls = String::from_utf8_lossy(&ls.stdout);
    assert!(ls.contains(&divergent), "O1: target ref unchanged: {ls}");
    assert!(
        !ls.contains("refs/heads/other"),
        "O1: no partial update: {ls}"
    );

    // O3: --follow-tags pushes a reachable annotated tag.
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "v1"], &repo_dir),
        "annotated tag",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--force",
                "--follow-tags",
                target.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "O3: follow-tags local push",
    );
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains("refs/tags/v1"),
        "O3: tag reached target"
    );

    // O4: --mirror deletes a target ref absent locally.
    assert_cli_success(
        &run_libra_command(
            &["push", target.path().to_str().unwrap(), "other"],
            &repo_dir,
        ),
        "push other",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "other"], &repo_dir),
        "delete other",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", "--mirror", target.path().to_str().unwrap()],
            &repo_dir,
        ),
        "O4: mirror local push",
    );
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert!(
        !String::from_utf8_lossy(&ls.stdout).contains("refs/heads/other"),
        "O4: mirror removed the target-only branch"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_libra_non_ff_force_upstream_and_other_branch() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();
    let base = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&base, "base");
    let base = String::from_utf8_lossy(&base.stdout).trim().to_string();

    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", target.path().to_str().unwrap()],
            &repo_dir,
        ),
        "init bare target",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", target.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "seed local push",
    );

    fs::write(repo_dir.join("divergent.txt"), "divergent").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "."], &repo_dir),
        "add divergent",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "divergent", "--no-verify"], &repo_dir),
        "commit divergent",
    );
    let divergent = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&divergent, "divergent head");
    let divergent = String::from_utf8_lossy(&divergent.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &["push", target.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "push divergent fast-forward",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", base.as_str()], &repo_dir),
        "reset to base",
    );
    fs::write(repo_dir.join("sibling.txt"), "sibling").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add sibling");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sibling", "--no-verify"], &repo_dir),
        "commit sibling",
    );
    let sibling = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&sibling, "sibling head");
    let sibling = String::from_utf8_lossy(&sibling.stdout).trim().to_string();

    let rejected = run_libra_command(
        &["push", target.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(!rejected.status.success(), "P5: non-fast-forward must fail");
    let (human, report) = parse_cli_error_stderr(&rejected.stderr);
    assert!(
        human.to_lowercase().contains("fast-forward")
            || report.message.to_lowercase().contains("fast-forward"),
        "P5: diagnostic should mention fast-forward: {human}"
    );
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote after rejection");
    let ls_text = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls_text.contains(&divergent),
        "P5: rejected push leaves the target ref unchanged: {ls_text}"
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--force",
                target.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "P5: forced push",
    );
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote after force");
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains(&sibling),
        "P5: forced push advances the target"
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "-u",
                target.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "P6: push -u to local target",
    );
    let remote = run_libra_command(
        &["config", "--get", &format!("branch.{branch}.remote")],
        &repo_dir,
    );
    assert_cli_success(&remote, "P6 remote config");
    assert!(!String::from_utf8_lossy(&remote.stdout).trim().is_empty());
    let merge = run_libra_command(
        &["config", "--get", &format!("branch.{branch}.merge")],
        &repo_dir,
    );
    assert_cli_success(&merge, "P6 merge config");
    assert_eq!(
        String::from_utf8_lossy(&merge.stdout).trim(),
        format!("refs/heads/{branch}")
    );

    // P7: a non-bare local Libra target still accepts a non-checked-out branch.
    let nonbare = tempfile::tempdir().unwrap();
    libra::utils::test::setup_with_new_libra_in(nonbare.path()).await;
    assert_cli_success(
        &run_libra_command(&["branch", "other", base.as_str()], &repo_dir),
        "create other branch",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", nonbare.path().to_str().unwrap(), "other"],
            &repo_dir,
        ),
        "P7: push other branch to non-bare target",
    );
    let ls = run_libra_command(&["ls-remote", nonbare.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote nonbare target");
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains("refs/heads/other"),
        "P7: other branch reaches the non-bare target"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_libra_nonbare_checked_out_branch_rejected() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // A non-bare target with the same branch checked out rejects the push (P7).
    let target = tempfile::tempdir().unwrap();
    libra::utils::test::setup_with_new_libra_in(target.path()).await;
    let out = run_libra_command(
        &["push", target.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(
        !out.status.success(),
        "pushing to a non-bare target's checked-out branch must be rejected: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("checked-out"),
        "rejection should mention the checked-out branch"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_git_target_updates_pack_and_ref() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // Create a bare Git target.
    let target = tempfile::tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "--bare", target.path().to_str().unwrap()])
        .status()
        .expect("git init --bare");
    assert!(init.success(), "git init --bare failed");
    assert!(
        Command::new("git")
            .args([
                "-C",
                target.path().to_str().unwrap(),
                "config",
                "core.logAllRefUpdates",
                "true",
            ])
            .status()
            .expect("git config")
            .success()
    );

    // Push the current branch directly to the bare Git target.
    let out = run_libra_command(
        &["push", target.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert_cli_success(&out, "push to bare Git target");

    // The Git target accepts the pushed ref and its object store is clean.
    let log = Command::new("git")
        .args([
            "-C",
            target.path().to_str().unwrap(),
            "log",
            "--oneline",
            branch.as_str(),
        ])
        .output()
        .expect("git log on target");
    assert!(log.status.success(), "target git log failed");
    let fsck = Command::new("git")
        .args(["-C", target.path().to_str().unwrap(), "fsck", "--full"])
        .output()
        .expect("git fsck on target");
    assert!(fsck.status.success(), "target git fsck failed");

    // Q3: an enabled target reflog records the pushed tip.
    let head = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&head, "source head");
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let reflog = target.path().join("logs").join("refs/heads").join(&branch);
    let log = fs::read_to_string(&reflog).expect("target branch reflog");
    assert!(
        log.contains(&head),
        "Q3: reflog records the pushed tip: {log}"
    );

    // Q2: deletion also rewrites packed-refs, not just the loose ref.
    assert!(
        Command::new("git")
            .args(["-C", target.path().to_str().unwrap(), "pack-refs", "--all"])
            .status()
            .expect("git pack-refs")
            .success()
    );
    assert!(
        fs::read_to_string(target.path().join("packed-refs"))
            .expect("packed-refs")
            .contains(&format!("refs/heads/{branch}"))
    );
    let delete = run_libra_command(
        &[
            "push",
            target.path().to_str().unwrap(),
            &format!(":{branch}"),
        ],
        &repo_dir,
    );
    assert_cli_success(&delete, "delete packed local Git ref");
    let show_ref = Command::new("git")
        .args([
            "-C",
            target.path().to_str().unwrap(),
            "show-ref",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("git show-ref");
    assert!(
        !show_ref.status.success(),
        "Q2: packed ref must be gone after deletion"
    );
    assert!(
        !fs::read_to_string(target.path().join("packed-refs"))
            .expect("packed-refs after")
            .contains(&format!("refs/heads/{branch}")),
        "Q2: packed-refs no longer lists the deleted branch"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_libra_force_with_lease() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let branch = String::from_utf8_lossy(
        &run_libra_command(&["branch", "--show-current"], &repo_dir).stdout,
    )
    .trim()
    .to_string();
    let base =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();
    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", target.path().to_str().unwrap()],
            &repo_dir,
        ),
        "init target",
    );
    libra::internal::config::ConfigKv::set(
        "remote.lease.url",
        target.path().to_str().unwrap(),
        false,
    )
    .await
    .expect("set lease remote");

    fs::write(repo_dir.join("d.txt"), "d").unwrap();
    assert_cli_success(&run_libra_command(&["add", "d.txt"], &repo_dir), "add d");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "d", "--no-verify"], &repo_dir),
        "commit d",
    );
    let d = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["push", "--force", "lease", branch.as_str()], &repo_dir),
        "push D",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "lease", branch.as_str()], &repo_dir),
        "fetch lease tracking",
    );

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", base.as_str()], &repo_dir),
        "reset base",
    );
    fs::write(repo_dir.join("e.txt"), "e").unwrap();
    assert_cli_success(&run_libra_command(&["add", "e.txt"], &repo_dir), "add e");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "e", "--no-verify"], &repo_dir),
        "commit e",
    );
    let lease = run_libra_command(
        &[
            "push",
            &format!("--force-with-lease={branch}:{d}"),
            "lease",
            branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&lease, "O2: matching lease updates");
    let e = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
        .trim()
        .to_string();
    let target_head = run_libra_command(
        &[
            "ls-remote",
            target.path().to_str().unwrap(),
            &format!("refs/heads/{branch}"),
        ],
        &repo_dir,
    );
    assert!(
        String::from_utf8_lossy(&target_head.stdout).contains(&e),
        "O2: matching lease wrote the new tip"
    );

    fs::write(repo_dir.join("f.txt"), "f").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo_dir), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f", "--no-verify"], &repo_dir),
        "commit f",
    );
    let stale = run_libra_command(
        &[
            "push",
            &format!("--force-with-lease={branch}:{d}"),
            "lease",
            branch.as_str(),
        ],
        &repo_dir,
    );
    assert!(!stale.status.success(), "O2: stale lease must fail");
    let target_head = run_libra_command(
        &[
            "ls-remote",
            target.path().to_str().unwrap(),
            &format!("refs/heads/{branch}"),
        ],
        &repo_dir,
    );
    assert!(
        String::from_utf8_lossy(&target_head.stdout).contains(&e),
        "O2: stale lease leaves the target unchanged"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_git_reject_and_reread() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();
    let base = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&base, "base");
    let base = String::from_utf8_lossy(&base.stdout).trim().to_string();

    // Q4: a non-bare Git target refuses its checked-out branch.
    let nonbare = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args([
                "init",
                "-b",
                branch.as_str(),
                nonbare.path().to_str().unwrap(),
            ])
            .status()
            .expect("git init nonbare")
            .success()
    );
    let rejected = run_libra_command(
        &["push", nonbare.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(
        !rejected.status.success(),
        "Q4: checked-out branch must be refused"
    );
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains("checked-out"), "Q4 message: {stderr}");

    // Q4/P7: another branch is allowed on the same non-bare target.
    assert_cli_success(
        &run_libra_command(&["branch", "other", base.as_str()], &repo_dir),
        "create other branch",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", nonbare.path().to_str().unwrap(), "other"],
            &repo_dir,
        ),
        "Q4: other branch reaches non-bare Git target",
    );

    // Q5: an existing ref lock aborts the update without writing the ref.
    let locked = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "--bare", locked.path().to_str().unwrap()])
            .status()
            .expect("git init bare")
            .success()
    );
    fs::create_dir_all(locked.path().join("refs/heads")).unwrap();
    fs::write(
        locked.path().join(format!("refs/heads/{branch}.lock")),
        "occupied",
    )
    .unwrap();
    let locked_push = run_libra_command(
        &["push", locked.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(!locked_push.status.success(), "Q5: existing lock must fail");
    let locked_ref = Command::new("git")
        .args([
            "-C",
            locked.path().to_str().unwrap(),
            "show-ref",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("git show-ref locked");
    assert!(
        !locked_ref.status.success(),
        "Q5: lock failure writes no ref"
    );

    // Q6/Q7: non-fast-forward refusal, force, and Libra re-read.
    let bare = tempfile::tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "--bare", bare.path().to_str().unwrap()])
            .status()
            .expect("git init bare")
            .success()
    );
    assert_cli_success(
        &run_libra_command(
            &["push", bare.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "Q6: seed Git target",
    );
    fs::write(repo_dir.join("divergent.txt"), "d").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "."], &repo_dir),
        "add divergent",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "divergent", "--no-verify"], &repo_dir),
        "commit divergent",
    );
    let divergent = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&divergent, "divergent");
    let divergent = String::from_utf8_lossy(&divergent.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(
            &["push", bare.path().to_str().unwrap(), branch.as_str()],
            &repo_dir,
        ),
        "Q6: push divergent",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", base.as_str()], &repo_dir),
        "reset base",
    );
    fs::write(repo_dir.join("sibling.txt"), "s").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], &repo_dir), "add sibling");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sibling", "--no-verify"], &repo_dir),
        "commit sibling",
    );
    let sibling = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&sibling, "sibling");
    let sibling = String::from_utf8_lossy(&sibling.stdout).trim().to_string();
    let non_ff = run_libra_command(
        &["push", bare.path().to_str().unwrap(), branch.as_str()],
        &repo_dir,
    );
    assert!(!non_ff.status.success(), "Q6: non-fast-forward must fail");
    let after_ref = Command::new("git")
        .args([
            "-C",
            bare.path().to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{branch}"),
        ])
        .output()
        .expect("git rev-parse after rejection");
    assert_eq!(
        String::from_utf8_lossy(&after_ref.stdout).trim(),
        divergent,
        "Q6: rejected push leaves the Git target ref unchanged"
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--force",
                bare.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "Q6: forced push",
    );
    let ls = run_libra_command(&["ls-remote", bare.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "Q7: ls-remote");
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains(&sibling),
        "Q7: ls-remote reads the pushed tip"
    );
    let reader = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init"], reader.path()),
        "Q7: init reader",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "remote.origin.url", bare.path().to_str().unwrap()],
            reader.path(),
        ),
        "Q7: configure reader remote",
    );
    let fetched = run_libra_command(&["fetch", "origin", branch.as_str()], reader.path());
    assert_cli_success(&fetched, "Q7: fetch from Git target");
    let fetch_head = fs::read_to_string(reader.path().join(".libra/FETCH_HEAD")).unwrap();
    assert!(
        fetch_head.contains(&sibling),
        "Q7: fetch reads the pushed tip: {fetch_head}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_tags_and_delete() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // Create a tag in the source repo.
    assert_cli_success(
        &run_libra_command(&["tag", "v1"], &repo_dir),
        "create v1 tag",
    );

    // Bare Libra target.
    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], target.path()),
        "init bare libra target",
    );

    // Push the branch and all tags.
    let out = run_libra_command(
        &[
            "push",
            "--tags",
            target.path().to_str().unwrap(),
            branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&out, "push --tags to local Libra target");
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote target");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains("refs/tags/v1"),
        "target should advertise the pushed tag, got: {stdout}"
    );

    // Delete the tag on the local target (O5).
    let del = run_libra_command(
        &["push", target.path().to_str().unwrap(), ":refs/tags/v1"],
        &repo_dir,
    );
    assert_cli_success(&del, "delete tag on local target");
    let ls2 = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls2, "ls-remote after delete");
    assert!(
        !String::from_utf8_lossy(&ls2.stdout).contains("refs/tags/v1"),
        "deleted tag should be gone from target"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_dot_updates_local_nondestructive_ref() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);

    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // `push . <branch>:refs/heads/other` writes a non-checked-out local ref (D3).
    let out = run_libra_command(
        &["push", ".", &format!("{branch}:refs/heads/other")],
        &repo_dir,
    );
    assert_cli_success(&out, "push . HEAD:refs/heads/other");
    let ls = run_libra_command(&["ls-remote", "."], &repo_dir);
    assert_cli_success(&ls, "ls-remote .");
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains("refs/heads/other"),
        "D3: push . should create refs/heads/other, got: {}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
#[serial(cwd)]
fn blake3_push_round_trip() {
    let remote_dir = tempfile::tempdir().expect("blake3 bare remote");
    let remote_path = remote_dir.path();
    let init_remote = run_libra_command(
        &["init", "--bare", "--object-format", "blake3"],
        remote_path,
    );
    assert_cli_success(&init_remote, "init blake3 bare remote");

    let local = super::create_committed_repo_with_format("blake3");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", remote_path.to_str().unwrap()],
            local.path(),
        ),
        "add blake3 bare origin",
    );
    let out = run_libra_command(&["push", "origin", "main"], local.path());
    assert_cli_success(&out, "blake3 push round-trip");
    let ls = run_libra_command(&["ls-remote", remote_path.to_str().unwrap()], local.path());
    assert_cli_success(&ls, "ls-remote after blake3 push");
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains("refs/heads/main"),
        "blake3 push must update remote main: {}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn test_push_bare_directory_name_resolves_as_anonymous() {
    use crate::command::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let w = work.path().join("w");
    std::fs::create_dir_all(&w).expect("mkdir w");
    assert_cli_success(&run_libra_command(&["init"], &w), "init w");
    run_libra_command(&["config", "set", "user.name", "t"], &w);
    run_libra_command(&["config", "set", "user.email", "t@t"], &w);
    std::fs::write(w.join("f.txt"), "x\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "w1", "--no-verify"], &w),
        "commit w1",
    );
    std::fs::write(w.join("f.txt"), "y\n").expect("modify f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage w2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "w2", "--no-verify"], &w),
        "commit w2",
    );
    let w2 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &w);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let ref_of = |repo: &std::path::Path, name: &str| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .find(|line| line.ends_with(name))
            .and_then(|line| line.split_whitespace().next())
            .unwrap_or_default()
            .to_string()
    };

    // AC1: a sibling bare repository directory name.
    let src1 = work.path().join("src1");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "src1"], work.path()),
        "init src1",
    );
    assert_cli_success(
        &run_libra_command(&["push", "src1", "main:refs/heads/trunk"], &w),
        "AC1: push to a bare directory name",
    );
    assert_eq!(
        ref_of(&src1, "refs/heads/trunk"),
        w2,
        "AC1: trunk points at W2"
    );

    // AC2/AC3: a configured remote of the same name wins.
    let x = work.path().join("x");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "x"], work.path()),
        "init x",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "src1", x.to_str().expect("x")], &w),
        "configure the src1 remote",
    );
    let dir_before = run_libra_command(&["show-ref"], &src1).stdout;
    assert_cli_success(
        &run_libra_command(&["push", "src1", "main:refs/heads/trunk"], &w),
        "AC2: the configured remote wins",
    );
    assert_eq!(
        ref_of(&x, "refs/heads/trunk"),
        w2,
        "AC2: x/trunk points at W2"
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &src1).stdout,
        dir_before,
        "AC3: the same-named directory is untouched"
    );

    // AC4: a non-bare sibling repository is accepted too.
    let wt = work.path().join("wt");
    assert_cli_success(&run_libra_command(&["init", "wt"], work.path()), "init wt");
    run_libra_command(&["config", "set", "user.name", "t"], &wt);
    run_libra_command(&["config", "set", "user.email", "t@t"], &wt);
    assert_cli_success(
        &run_libra_command(&["push", "wt", "main:refs/heads/trunk"], &w),
        "AC4: push to a non-bare directory name",
    );
    assert_eq!(
        ref_of(&wt, "refs/heads/trunk"),
        w2,
        "AC4: wt/trunk points at W2"
    );

    // AC5: a name that is neither configured nor a repository is refused.
    let out = run_libra_command(&["push", "nosuch", "main:refs/heads/trunk"], &w);
    assert!(!out.status.success(), "AC5: unknown name must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC5: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC6: an existing directory that is not a Libra repository is refused.
    std::fs::create_dir_all(work.path().join("plain")).expect("mkdir plain");
    let out = run_libra_command(&["push", "plain", "main:refs/heads/trunk"], &w);
    assert!(!out.status.success(), "AC6: a plain directory must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC6: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_push_prune_wildcards_and_negative_refspecs() {
    use crate::command::{assert_cli_success, run_libra_command};

    // A work repository with `prune/a|b|c` and `ours/a|b|c` all at T1, plus a
    // fresh bare target.
    let fixture = || {
        let work = tempfile::tempdir().expect("work dir");
        let w = work.path().join("w");
        std::fs::create_dir_all(&w).expect("mkdir w");
        assert_cli_success(&run_libra_command(&["init"], &w), "init w");
        run_libra_command(&["config", "set", "user.name", "t"], &w);
        run_libra_command(&["config", "set", "user.email", "t@t"], &w);
        std::fs::write(w.join("f.txt"), "x\n").expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "t1", "--no-verify"], &w),
            "commit t1",
        );
        for branch in ["a", "b", "c"] {
            run_libra_command(&["branch", &format!("prune/{branch}")], &w);
            run_libra_command(&["branch", &format!("ours/{branch}")], &w);
        }
        let three = work.path().join("three");
        assert_cli_success(
            &run_libra_command(&["init", "--bare", "three"], work.path()),
            "init three",
        );
        (work, w, three)
    };
    let refs = |repo: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
    };

    // AC1: a wildcard source spec pushes every matching local branch.
    let (_work, w, three) = fixture();
    assert_cli_success(
        &run_libra_command(&["push", "../three", "refs/heads/prune/*"], &w),
        "AC1: wildcard push",
    );
    let names = refs(&three)
        .iter()
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names,
        [
            "refs/heads/prune/a",
            "refs/heads/prune/b",
            "refs/heads/prune/c"
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>(),
        "AC1: every matching branch landed"
    );

    // AC2: prune removes the vanished branch but a negative refspec protects
    // `prune/b`.
    let before = refs(&three);
    run_libra_command(&["branch", "-D", "prune/a"], &w);
    run_libra_command(&["branch", "-D", "prune/b"], &w);
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--prune",
                "../three",
                "refs/heads/prune/*",
                "^refs/heads/prune/b",
            ],
            &w,
        ),
        "AC2: prune with a negative refspec",
    );
    let mut expected = before.clone();
    expected.retain(|line| !line.ends_with("refs/heads/prune/a"));
    assert_eq!(refs(&three), expected, "AC2: only prune/a was removed");

    // AC3: a wildcard mapping pushes `ours/*` to `theirs/*`.
    let (_work3, w3, three3) = fixture();
    assert_cli_success(
        &run_libra_command(
            &["push", "../three", "refs/heads/ours/*:refs/heads/theirs/*"],
            &w3,
        ),
        "AC3: wildcard mapping",
    );
    let names = refs(&three3)
        .iter()
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names,
        [
            "refs/heads/theirs/a",
            "refs/heads/theirs/b",
            "refs/heads/theirs/c"
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>(),
        "AC3: the mapped branches landed"
    );

    // AC4: a negative refspec on the mapped destination protects `theirs/b`.
    let before = refs(&three3);
    run_libra_command(&["branch", "-D", "ours/a"], &w3);
    run_libra_command(&["branch", "-D", "ours/b"], &w3);
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--prune",
                "../three",
                "refs/heads/ours/*:refs/heads/theirs/*",
                "^refs/heads/theirs/b",
            ],
            &w3,
        ),
        "AC4: prune with a destination-side negative refspec",
    );
    let mut expected = before.clone();
    expected.retain(|line| !line.ends_with("refs/heads/theirs/a"));
    assert_eq!(refs(&three3), expected, "AC4: only theirs/a was removed");

    // AC5: a fresh target, a negative refspec on the source side.
    let (_work5, w5, three5) = fixture();
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "../three",
                "refs/heads/prune/*",
                "^refs/heads/prune/b",
            ],
            &w5,
        ),
        "AC5: source-side exclusion",
    );
    let names = refs(&three5)
        .iter()
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string()
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names,
        ["refs/heads/prune/a", "refs/heads/prune/c"]
            .into_iter()
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>(),
        "AC5: prune/b was excluded"
    );

    // AC6: `--dry-run --prune` reports the deletion but changes nothing.
    let (_work6, w6, three6) = fixture();
    assert_cli_success(
        &run_libra_command(&["push", "../three", "refs/heads/prune/*"], &w6),
        "AC6: seed the target",
    );
    let before = refs(&three6);
    run_libra_command(&["branch", "-D", "prune/a"], &w6);
    run_libra_command(&["branch", "-D", "prune/b"], &w6);
    let out = run_libra_command(
        &[
            "push",
            "--dry-run",
            "--prune",
            "../three",
            "refs/heads/prune/*",
            "^refs/heads/prune/b",
        ],
        &w6,
    );
    assert_cli_success(&out, "AC6: dry-run prune");
    assert_eq!(refs(&three6), before, "AC6: nothing changed");
}

fn matching_empty_fixture() -> (TempDir, TempDir, std::path::PathBuf) {
    let source = create_committed_repo_via_cli();
    let work = tempfile::tempdir().expect("matching empty work dir");
    let target = work.path().join("target");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "target"], work.path()),
        "init matching empty target",
    );
    let target_arg = target.to_str().expect("matching empty target path");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", target_arg], source.path()),
        "add matching empty remote",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], source.path()),
        "seed matching empty target",
    );

    let tree_output = run_libra_command(&["rev-parse", "HEAD^{tree}"], source.path());
    assert_cli_success(&tree_output, "resolve matching empty tree");
    let tree = String::from_utf8_lossy(&tree_output.stdout)
        .trim()
        .to_string();
    let head_output = run_libra_command(&["rev-parse", "HEAD"], source.path());
    assert_cli_success(&head_output, "resolve matching empty parent");
    let head = String::from_utf8_lossy(&head_output.stdout)
        .trim()
        .to_string();
    for (key, value) in [("user.name", "remote"), ("user.email", "remote@t")] {
        assert_cli_success(
            &run_libra_command(&["config", "set", key, value], &target),
            "configure matching empty target identity",
        );
    }
    let divergent = run_libra_command(
        &["commit-tree", &tree, "-p", &head, "-m", "remote divergence"],
        &target,
    );
    assert_cli_success(&divergent, "create matching empty remote divergence");
    let remote_oid = String::from_utf8_lossy(&divergent.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/main", &remote_oid], &target),
        "diverge matching empty target",
    );
    (source, work, target)
}

fn set_matching_empty_refspecs(source: &std::path::Path, values: &[&str]) {
    for (index, value) in values.iter().enumerate() {
        let operation = if index == 0 { "--all" } else { "--add" };
        assert_cli_success(
            &run_libra_command(
                &["config", "set", operation, "remote.origin.push", *value],
                source,
            ),
            "configure matching empty refspecs",
        );
    }
}

fn matching_empty_refs(repo: &std::path::Path) -> Vec<u8> {
    let output = run_libra_command(&["show-ref"], repo);
    assert_cli_success(&output, "snapshot matching empty refs");
    output.stdout
}

#[test]
fn push_configured_matching_empty_noop() {
    let (source, _work, target) = matching_empty_fixture();
    let local_before = matching_empty_refs(source.path());
    let remote_before = matching_empty_refs(&target);

    for (index, configured) in [
        [":", "^refs/heads/main"],
        ["^refs/heads/main", ":"],
        ["+:", "^refs/heads/main"],
        ["^refs/heads/main", "+:"],
    ]
    .into_iter()
    .enumerate()
    {
        set_matching_empty_refspecs(source.path(), &configured);
        let verbose = match index {
            1 => Some("-v"),
            2 => Some("--verbose"),
            _ => None,
        };
        let mut args = vec!["push"];
        if let Some(flag) = verbose {
            args.push(flag);
        }
        args.push("origin");
        let output = run_libra_command(&args, source.path());
        assert_cli_success(
            &output,
            &format!(
                "configured matching no-op {:?} with {verbose:?}",
                configured
            ),
        );
        assert_eq!(
            matching_empty_refs(source.path()),
            local_before,
            "configured matching no-op must not write local refs"
        );
        assert_eq!(
            matching_empty_refs(&target),
            remote_before,
            "configured matching no-op must not write remote refs"
        );
    }
}

#[test]
fn push_explicit_matching_empty_fails() {
    let (source, _work, target) = matching_empty_fixture();
    let local_before = matching_empty_refs(source.path());
    let remote_before = matching_empty_refs(&target);

    for refspecs in [
        [":", "^refs/heads/main"],
        ["^refs/heads/main", ":"],
        ["+:", "^refs/heads/main"],
        ["^refs/heads/main", "+:"],
    ] {
        let output =
            run_libra_command(&["push", "origin", refspecs[0], refspecs[1]], source.path());
        assert_eq!(
            output.status.code(),
            Some(1),
            "explicit empty matching selection must fail"
        );
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            diagnostic.contains("No refs in common"),
            "explicit empty matching selection must preserve Git's error: {diagnostic}"
        );
        assert_eq!(
            matching_empty_refs(source.path()),
            local_before,
            "failed explicit matching selection must not write local refs"
        );
        assert_eq!(
            matching_empty_refs(&target),
            remote_before,
            "failed explicit matching selection must not write remote refs"
        );
    }
}

#[test]
fn test_push_repository_only_uses_configured_refspecs() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source `s` with `main` (M2) and `topic` (M1), plus a fresh bare target per
    // AC (each AC configures its own remote so the values never collide).
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "x\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "m1", "--no-verify"], &s),
        "commit m1",
    );
    let m1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(&run_libra_command(&["branch", "topic"], &s), "create topic");
    std::fs::write(s.join("f.txt"), "y\n").expect("modify f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage m2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "m2", "--no-verify"], &s),
        "commit m2",
    );
    let m2 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let refs = |repo: &std::path::Path| {
        run_libra_command(&["show-ref"], repo)
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| String::from_utf8_lossy(line).to_string())
            .collect::<std::collections::BTreeSet<_>>()
    };
    // A fresh bare target plus a remote pointing at it.
    let target = |name: &str| {
        let path = work.path().join(name);
        assert_cli_success(
            &run_libra_command(&["init", "--bare", name], work.path()),
            "init target",
        );
        assert_cli_success(
            &run_libra_command(&["remote", "add", name, path.to_str().expect("target")], &s),
            "add remote",
        );
        path
    };
    let set_push = |remote: &str, values: &[&str]| {
        let key = format!("remote.{remote}.push");
        for (index, value) in values.iter().enumerate() {
            let mut argv: Vec<&str> = vec!["config", "set"];
            argv.push(if index == 0 { "--all" } else { "--add" });
            argv.push(&key);
            argv.push(value);
            assert_cli_success(&run_libra_command(&argv, &s), "configure the push refspec");
        }
    };

    // AC1: a single configured refspec drives `push <remote>`.
    let o = target("o");
    set_push("o", &["refs/heads/topic:refs/heads/published"]);
    assert_cli_success(&run_libra_command(&["push", "o"], &s), "AC1: push o");
    assert_eq!(
        refs(&o),
        [format!("{m1} refs/heads/published")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC1: published points at M1"
    );

    // AC2: both configured values are used, in configuration order.
    let o2 = target("o2");
    set_push(
        "o2",
        &[
            "refs/heads/main:refs/heads/m1",
            "refs/heads/topic:refs/heads/t1",
        ],
    );
    assert_cli_success(&run_libra_command(&["push", "o2"], &s), "AC2: two refspecs");
    assert_eq!(
        refs(&o2),
        [format!("{m2} refs/heads/m1"), format!("{m1} refs/heads/t1")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC2: both destinations landed"
    );

    // AC3: a configured wildcard mapping.
    let o3 = target("o3");
    set_push("o3", &["refs/heads/*:refs/heads/mirror/*"]);
    assert_cli_success(
        &run_libra_command(&["push", "o3"], &s),
        "AC3: wildcard push",
    );
    assert_eq!(
        refs(&o3),
        [
            format!("{m2} refs/heads/mirror/main"),
            format!("{m1} refs/heads/mirror/topic"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>(),
        "AC3: the mirror namespace"
    );

    // AC4: a negative refspec from configuration.
    let o4 = target("o4");
    set_push(
        "o4",
        &["refs/heads/*:refs/heads/mirror/*", "^refs/heads/topic"],
    );
    assert_cli_success(
        &run_libra_command(&["push", "o4"], &s),
        "AC4: negative push",
    );
    assert_eq!(
        refs(&o4),
        [format!("{m2} refs/heads/mirror/main")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC4: topic was excluded"
    );

    // AC5: an explicit command-line refspec ignores the configuration.
    let o5 = target("o5");
    set_push("o5", &["refs/heads/topic:refs/heads/published"]);
    assert_cli_success(
        &run_libra_command(&["push", "o5", "main"], &s),
        "AC5: explicit refspec",
    );
    assert_eq!(
        refs(&o5),
        [format!("{m2} refs/heads/main")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC5: only the command-line refspec was pushed"
    );

    let tree = {
        let out = run_libra_command(&["rev-parse", "HEAD^{tree}"], &s);
        assert_cli_success(&out, "resolve matching tree");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let seed_divergent_target = |name: &str| {
        let path = target(name);
        assert_cli_success(
            &run_libra_command(&["push", path.to_str().expect("target"), "main"], &s),
            "seed matching target",
        );
        for (key, value) in [("user.name", "remote"), ("user.email", "remote@t")] {
            assert_cli_success(
                &run_libra_command(&["config", "set", key, value], &path),
                "configure remote identity",
            );
        }
        let out = run_libra_command(
            &["commit-tree", &tree, "-p", &m2, "-m", "remote divergence"],
            &path,
        );
        assert_cli_success(&out, "create divergent remote commit");
        let remote_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/main", &remote_oid], &path),
            "diverge remote main",
        );
        (path, remote_oid)
    };
    let (o6, remote6) = seed_divergent_target("o6");
    let (o7, _) = seed_divergent_target("o7");
    let o8 = target("o8");
    assert_cli_success(
        &run_libra_command(&["push", o8.to_str().expect("target"), "main"], &s),
        "seed fast-forward matching target",
    );
    std::fs::write(s.join("f.txt"), "z\n").expect("modify f for local divergence");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage m3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "m3", "--no-verify"], &s),
        "commit divergent m3",
    );
    let m3 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["branch", "local-only"], &s),
        "create unmatched local branch",
    );

    set_push("o8", &[":"]);
    assert_cli_success(
        &run_libra_command(&["push", "o8"], &s),
        "configured matching fast-forward control",
    );
    assert_eq!(
        refs(&o8),
        [format!("{m3} refs/heads/main")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "configured matching updates the common branch without creating local-only"
    );
    let up_to_date = run_libra_command(&["push", "o8", "main"], &s);
    assert_cli_success(&up_to_date, "ordinary explicit up-to-date push");
    assert_eq!(
        String::from_utf8_lossy(&up_to_date.stdout),
        "Everything up-to-date\n"
    );

    let plain = run_libra_command(&["push", o6.to_str().expect("target"), ":"], &s);
    assert!(!plain.status.success(), "plain matching push must reject");
    let plain_output = format!(
        "{}{}",
        String::from_utf8_lossy(&plain.stdout),
        String::from_utf8_lossy(&plain.stderr)
    )
    .to_lowercase();
    assert!(
        plain_output.contains("non-fast-forward"),
        "plain matching must specifically report non-fast-forward: {plain_output}"
    );
    assert_eq!(
        refs(&o6),
        [format!("{remote6} refs/heads/main")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
    );

    assert_cli_success(
        &run_libra_command(&["push", "o6", "topic"], &s),
        "seed a second matching branch",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/topic", &m3], &s),
        "advance the second matching branch",
    );
    let mixed = run_libra_command(&["push", "o6", ":", "^refs/heads/main"], &s);
    assert_cli_success(
        &mixed,
        "negative matching must ignore the excluded non-fast-forward branch",
    );
    assert_eq!(
        refs(&o6),
        [
            format!("{remote6} refs/heads/main"),
            format!("{m3} refs/heads/topic"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>(),
        "the remaining matching branch updates while the excluded branch stays unchanged"
    );

    set_push("o7", &["+:"]);
    assert_cli_success(
        &run_libra_command(&["push", "o7"], &s),
        "configured forced matching control",
    );
    assert_eq!(
        refs(&o7),
        [format!("{m3} refs/heads/main")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "force updates main without creating the unmatched local-only branch"
    );

    // Use an anonymous target to keep this matching case independent of the
    // separate SY-14 restriction on nested remote-tracking names.
    let o9 = target("o9");
    assert_cli_success(
        &run_libra_command(&["branch", "refs/remotes/origin/main"], &s),
        "create local branch with a literal refs/ prefix",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                o9.to_str().expect("target"),
                "refs/heads/refs/remotes/origin/main:refs/heads/refs/remotes/origin/main",
            ],
            &s,
        ),
        "seed the literal remote branch and its objects",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/refs/remotes/origin/main", &m2],
            &o9,
        ),
        "seed the same literal branch on the remote",
    );
    let advertised = run_libra_command(&["ls-remote", o9.to_str().expect("target")], &s);
    assert_cli_success(&advertised, "discover the literal local branch");
    assert_eq!(
        String::from_utf8_lossy(&advertised.stdout),
        format!("{m2}\trefs/heads/refs/remotes/origin/main\n"),
        "local discovery must retain the complete canonical branch name"
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/o9/remote-only", &m3], &s),
        "create an unrelated remote-tracking ref",
    );
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/heads/refs/remotes/o9/remote-only", &m2],
            &o9,
        ),
        "seed a destination resembling the remote-tracking ref",
    );
    assert_cli_success(
        &run_libra_command(&["push", o9.to_str().expect("target"), ":"], &s),
        "matching push with literal and remote-tracking ref names",
    );
    assert_eq!(
        refs(&o9),
        [
            format!("{m3} refs/heads/refs/remotes/origin/main"),
            format!("{m2} refs/heads/refs/remotes/o9/remote-only"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>(),
        "matching updates only the literal local branch, not the remote-tracking lookalike"
    );
}

#[test]
fn test_push_honours_target_deny_current_branch() {
    use crate::command::{assert_cli_success, run_libra_command};

    // `s` is the source; `t` is a clone of it whose `main` is checked out, so a
    // push into it updates a checked-out branch.
    let fixture = || {
        let work = tempfile::tempdir().expect("work dir");
        let s = work.path().join("s");
        std::fs::create_dir_all(&s).expect("mkdir s");
        assert_cli_success(&run_libra_command(&["init"], &s), "init s");
        run_libra_command(&["config", "set", "user.name", "t"], &s);
        run_libra_command(&["config", "set", "user.email", "t@t"], &s);
        std::fs::write(s.join("f.txt"), "one\n").expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "t1", "--no-verify"], &s),
            "commit t1",
        );
        let t = work.path().join("t");
        assert_cli_success(
            &run_libra_command(&["clone", "./s", "t"], work.path()),
            "clone t",
        );
        run_libra_command(&["config", "set", "user.name", "t"], &t);
        run_libra_command(&["config", "set", "user.email", "t@t"], &t);
        std::fs::write(s.join("f.txt"), "two\n").expect("modify f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage T2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "t2", "--no-verify"], &s),
            "commit t2",
        );
        let t2 = {
            let out = run_libra_command(&["rev-parse", "HEAD"], &s);
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_cli_success(
            &run_libra_command(&["remote", "add", "t", "../t"], &s),
            "add the t remote",
        );
        (work, s, t, t2)
    };
    let target_main = |t: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], t).stdout)
            .trim()
            .to_string()
    };

    // AC1/AC2: `warn` lets a mirror push update the checked-out branch.
    let (_work, s, t, t2) = fixture();
    run_libra_command(&["config", "set", "receive.denyCurrentBranch", "warn"], &t);
    let out = run_libra_command(&["push", "--mirror", "../t"], &s);
    assert_cli_success(&out, "AC1: mirror push into a `warn` target");
    assert_eq!(target_main(&t), t2, "AC1: the target branch moved");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("warning: updating the current branch"),
        "AC2: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC3/AC4: the same for a single-branch push, without touching the target's
    // working tree or index.
    let (_work3, s3, t3, t23) = fixture();
    run_libra_command(&["config", "set", "receive.denyCurrentBranch", "warn"], &t3);
    let worktree_before = std::fs::read(t3.join("f.txt")).expect("read target f");
    let index_before = std::fs::read(t3.join(".libra/index")).expect("read target index");
    assert_cli_success(
        &run_libra_command(&["push", "../t", "main"], &s3),
        "AC3: push into a `warn` target",
    );
    assert_eq!(target_main(&t3), t23, "AC3: the target branch moved");
    assert_eq!(
        std::fs::read(t3.join("f.txt")).expect("read target f"),
        worktree_before,
        "AC4: the target working tree is untouched"
    );
    assert_eq!(
        std::fs::read(t3.join(".libra/index")).expect("read target index"),
        index_before,
        "AC4: the target index is unchanged"
    );

    // AC5/AC6: `ignore` updates silently.
    let (_work5, s5, t5, t25) = fixture();
    run_libra_command(
        &["config", "set", "receive.denyCurrentBranch", "ignore"],
        &t5,
    );
    let out = run_libra_command(&["push", "../t", "main"], &s5);
    assert_cli_success(&out, "AC5: push into an `ignore` target");
    assert_eq!(target_main(&t5), t25, "AC5: the target branch moved");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("updating the current branch"),
        "AC6: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC7/AC8: `refuse` (and the default) keeps the refusal and changes nothing.
    let (_work7, s7, t7, _t27) = fixture();
    run_libra_command(
        &["config", "set", "receive.denyCurrentBranch", "refuse"],
        &t7,
    );
    let before = run_libra_command(&["show-ref"], &t7).stdout;
    let out = run_libra_command(&["push", "../t", "main"], &s7);
    assert!(
        !out.status.success(),
        "AC7: a `refuse` target rejects the push"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"),
        "AC7: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &t7).stdout,
        before,
        "AC8: the target refs are unchanged"
    );
}

#[test]
fn test_push_force_overrides_force_with_lease() {
    use crate::command::{assert_cli_success, run_libra_command};

    // `s` (main = A) pushes to a bare `o`; a second clone `w` rewrites the remote
    // history to C, so `s`'s next push is non-fast-forward.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], &s),
        "commit A",
    );
    let o = work.path().join("o");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "o"], work.path()),
        "init o",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", o.to_str().expect("o")], &s),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &s),
        "push A",
    );

    let w = work.path().join("w");
    assert_cli_success(
        &run_libra_command(&["clone", "./o", "w"], work.path()),
        "clone w",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &w);
    run_libra_command(&["config", "set", "user.email", "t@t"], &w);
    // The test sandbox has no vault unseal key.
    run_libra_command(&["config", "set", "commit.gpgSign", "false"], &w);
    run_libra_command(&["config", "set", "vault.signing", "false"], &w);
    std::fs::write(w.join("f.txt"), "c\n").expect("write c");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage C");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C", "--no-verify"], &w),
        "commit C",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &w),
        "push C",
    );

    std::fs::write(s.join("f.txt"), "d\n").expect("write d");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage D");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D", "--no-verify"], &s),
        "commit D",
    );
    let d = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Without `--force` the stale lease refuses the update.
    let refused = run_libra_command(
        &[
            "push",
            &format!("--force-with-lease=main:{d}"),
            "origin",
            "main",
        ],
        &s,
    );
    assert!(
        !refused.status.success(),
        "a stale lease alone must refuse the non-fast-forward update"
    );

    // AC1/AC2: `--force` overrides the stale lease and marks the update forced.
    let out = run_libra_command(
        &[
            "push",
            "--force",
            &format!("--force-with-lease=main:{d}"),
            "origin",
            "main",
        ],
        &s,
    );
    assert_cli_success(&out, "AC1: --force overrides the stale lease");
    let remote_main =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], &o).stdout)
            .trim()
            .to_string();
    assert_eq!(remote_main, d, "AC1: the remote branch moved to D");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("(forced update)"),
        "AC2: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn push_force_overrides_force_with_lease_rejection() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Fixture isomorphic to `t/t5533-push-cas.sh` `setup_srcdst_basic`:
    // `tpl` commits A->B->C; `src` clones `tpl` and detaches HEAD (so `main`
    // is not checked out); `dst` clones `src` (`refs/remotes/origin/main` = C).
    let setup_fixture = || {
        let work = tempfile::tempdir().expect("work dir");
        let tpl = work.path().join("tpl");
        std::fs::create_dir_all(&tpl).expect("mkdir tpl");
        assert_cli_success(&run_libra_command(&["init"], &tpl), "init tpl");
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgSign", "false"),
            ("vault.signing", "false"),
        ] {
            run_libra_command(&["config", "set", key, value], &tpl);
        }
        let mut commits = Vec::new();
        for name in ["A", "B", "C"] {
            std::fs::write(tpl.join("f.txt"), format!("{name}\n")).expect("write f");
            assert_cli_success(&run_libra_command(&["add", "f.txt"], &tpl), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", name, "--no-verify"], &tpl),
                "commit",
            );
            let oid =
                String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &tpl).stdout)
                    .trim()
                    .to_string();
            commits.push(oid);
        }

        let src = work.path().join("src");
        assert_cli_success(
            &run_libra_command(&["clone", "./tpl", "src"], work.path()),
            "clone src",
        );
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgSign", "false"),
            ("vault.signing", "false"),
        ] {
            run_libra_command(&["config", "set", key, value], &src);
        }
        assert_cli_success(
            &run_libra_command(&["switch", "--detach", "HEAD"], &src),
            "detach src HEAD",
        );

        let dst = work.path().join("dst");
        assert_cli_success(
            &run_libra_command(&["clone", "./src", "dst"], work.path()),
            "clone dst",
        );
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgSign", "false"),
            ("vault.signing", "false"),
        ] {
            run_libra_command(&["config", "set", key, value], &dst);
        }
        (work, src, dst, commits[1].clone(), commits[2].clone())
    };
    let ref_of = |repo: &std::path::Path, name: &str| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some(name))
            .and_then(|line| line.split_whitespace().next())
            .map(str::to_string)
    };

    // AC1 & AC2 (TC-2215 / t5533#3): fast-forward push with a stale lease under
    // `--force` overrides the stale lease AND emits `(forced update)`.
    let (_work1, src1, dst1, _b1, c1) = setup_fixture();
    std::fs::write(dst1.join("f.txt"), "D\n").expect("write D");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &dst1), "stage D");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D", "--no-verify"], &dst1),
        "commit D",
    );
    let d1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst1).stdout)
        .trim()
        .to_string();
    let out = run_libra_command(
        &[
            "push",
            "--force",
            &format!("--force-with-lease=main:{d1}"),
            "origin",
            "main",
        ],
        &dst1,
    );
    assert_cli_success(
        &out,
        "AC1: --force overrides stale lease on fast-forward push",
    );
    assert_eq!(
        ref_of(&src1, "refs/heads/main"),
        Some(d1.clone()),
        "AC1: src main updated to D"
    );
    let stdout1 = String::from_utf8_lossy(&out.stdout);
    let expected_forced_line = format!(
        " + {}...{} main -> main (forced update)",
        &c1[..7],
        &d1[..7]
    );
    assert!(
        stdout1.contains(&expected_forced_line),
        "AC2: fast-forward stale-lease override must emit forced update line\nexpected: {expected_forced_line}\nactual:\n{stdout1}"
    );

    // AC5 & AC6: omitting `--force` rejects the exact same fast-forward stale
    // lease with LBR-CONFLICT-002 + `stale info` and leaves remote refs intact.
    let (_work5, src5, dst5, _b5, _c5) = setup_fixture();
    std::fs::write(dst5.join("f.txt"), "D\n").expect("write D");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &dst5), "stage D");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D", "--no-verify"], &dst5),
        "commit D",
    );
    let d5 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst5).stdout)
        .trim()
        .to_string();
    let src5_refs_before = run_libra_command(&["show-ref"], &src5).stdout;
    let refused = run_libra_command(
        &[
            "push",
            &format!("--force-with-lease=main:{d5}"),
            "origin",
            "main",
        ],
        &dst5,
    );
    assert!(
        !refused.status.success(),
        "AC5: stale lease without --force must fail"
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_stderr.contains("LBR-CONFLICT-002"),
        "AC5: expected LBR-CONFLICT-002: {refused_stderr}"
    );
    assert!(
        refused_stderr.contains("stale info"),
        "AC5: expected stale info diagnostic: {refused_stderr}"
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &src5).stdout,
        src5_refs_before,
        "AC6: remote refs must be unchanged"
    );

    // AC3 (TC-2216 / t5533#5): stale tracking ref overridden by `--force`.
    let (_work3, src3, dst3, _b3, _c3) = setup_fixture();
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src3),
        "switch src main",
    );
    std::fs::write(src3.join("f.txt"), "D-prime\n").expect("write D'");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src3), "stage D'");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D-prime", "--no-verify"], &src3),
        "commit D'",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], &src3),
        "detach src HEAD again",
    );
    std::fs::write(dst3.join("f.txt"), "E\n").expect("write E");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &dst3), "stage E");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "E", "--no-verify"], &dst3),
        "commit E",
    );
    let e3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst3).stdout)
        .trim()
        .to_string();
    let out3 = run_libra_command(
        &[
            "push",
            "--force",
            "--force-with-lease=main",
            "origin",
            "main",
        ],
        &dst3,
    );
    assert_cli_success(&out3, "AC3: --force overrides stale tracking lease");
    assert_eq!(
        ref_of(&src3, "refs/heads/main"),
        Some(e3),
        "AC3: src main moved to E"
    );
    assert!(
        String::from_utf8_lossy(&out3.stdout).contains("(forced update)"),
        "AC3: forced update marker expected: {}",
        String::from_utf8_lossy(&out3.stdout)
    );

    // AC4 (TC-2217 / t5533#10): stale lease force-delete deletes remote main.
    let (_work4, src4, dst4, b4, _c4) = setup_fixture();
    let out4 = run_libra_command(
        &[
            "push",
            "--force",
            &format!("--force-with-lease=main:{b4}"),
            "origin",
            ":main",
        ],
        &dst4,
    );
    assert_cli_success(&out4, "AC4: --force overrides stale lease on delete");
    assert_eq!(
        ref_of(&src4, "refs/heads/main"),
        None,
        "AC4: remote main deleted"
    );
}

#[test]
fn test_push_force_with_lease_resolves_rev_expressions() {
    use crate::command::{assert_cli_success, run_libra_command};

    // `s` builds A→B and pushes to a bare `o`; `w` clones `o`, commits C and
    // pushes, so `w` knows C and its `main^` is B.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], &s),
        "commit A",
    );
    std::fs::write(s.join("f.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage B");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], &s),
        "commit B",
    );
    let o = work.path().join("o");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "o"], work.path()),
        "init o",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", o.to_str().expect("o")], &s),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &s),
        "push B",
    );

    let w = work.path().join("w");
    assert_cli_success(
        &run_libra_command(&["clone", "./o", "w"], work.path()),
        "clone w",
    );
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@t"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        run_libra_command(&["config", "set", key, value], &w);
    }
    std::fs::write(w.join("f.txt"), "c\n").expect("write c");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage C");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C", "--no-verify"], &w),
        "commit C",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main"], &w),
        "push C",
    );
    let c = {
        let out = run_libra_command(&["rev-parse", "main"], &w);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let shown = |repo: &std::path::Path| run_libra_command(&["show-ref"], repo).stdout;

    // AC4/AC5: `main^` resolves to B, the remote is C, so deleting `main` by
    // lease is stale and changes nothing.
    let w_refs = shown(&w);
    let o_refs = shown(&o);
    let out = run_libra_command(
        &["push", "--force-with-lease=main:main^", "origin", ":main"],
        &w,
    );
    assert!(
        !out.status.success(),
        "AC4: the stale lease refuses the deletion"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "AC4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("stale info"),
        "AC4: the diagnostic names the stale lease"
    );
    assert_eq!(shown(&w), w_refs, "AC5: the source refs are unchanged");
    assert_eq!(shown(&o), o_refs, "AC5: the remote refs are unchanged");

    // AC1–AC3: with D on top of C, the full-OID lease `main:main` expects D but
    // the remote is still C, so the push is stale and nothing moves.
    std::fs::write(w.join("f.txt"), "d\n").expect("write d");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage D");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D", "--no-verify"], &w),
        "commit D",
    );
    let d = {
        let out = run_libra_command(&["rev-parse", "main"], &w);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // Snapshot after the local commit: AC3 compares against the state the push
    // starts from.
    let w_refs_before_push = shown(&w);
    let out = run_libra_command(
        &["push", "--force-with-lease=main:main", "origin", "main"],
        &w,
    );
    assert!(
        !out.status.success(),
        "AC1: the stale lease refuses the push"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "AC1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("stale info"),
        "AC2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        shown(&w),
        w_refs_before_push,
        "AC3: the source refs are unchanged"
    );

    // AC6: the same expression now resolves to C, which the remote still is, so
    // the lease matches and the push lands.
    assert_cli_success(
        &run_libra_command(
            &["push", "--force-with-lease=main:main^", "origin", "main"],
            &w,
        ),
        "AC6: a matching lease allows the update",
    );
    let remote_main =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], &o).stdout)
            .trim()
            .to_string();
    assert_eq!(remote_main, d, "AC6: the remote main moved to D");
    assert_ne!(remote_main, c, "AC6: it left C behind");

    // AC7 (TC-2225 / t5533#8): `reset --hard HEAD^` + new commit D2 creates a
    // non-fast-forward update; without `--force`, `--force-with-lease=main`
    // succeeds because local tracking `origin/main` matches remote D.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD^"], &w),
        "AC7: reset --hard HEAD^",
    );
    std::fs::write(w.join("f.txt"), "d2\n").expect("write d2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage D2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "D2", "--no-verify"], &w),
        "commit D2",
    );
    let d2 = {
        let out = run_libra_command(&["rev-parse", "main"], &w);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["push", "--force-with-lease=main", "origin", "main"], &w),
        "AC7: non-ff push allowed when tracking lease matches remote",
    );
    let remote_main =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], &o).stdout)
            .trim()
            .to_string();
    assert_eq!(remote_main, d2, "AC7: remote main moved to D2");

    // AC8: commit E on top of D2 so `main^` resolves to D2 == remote; deleting
    // `:main` with `--force-with-lease=main:main^` succeeds without `--force`.
    std::fs::write(w.join("f.txt"), "e\n").expect("write e");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &w), "stage E");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "E", "--no-verify"], &w),
        "commit E",
    );
    assert_cli_success(
        &run_libra_command(
            &["push", "--force-with-lease=main:main^", "origin", ":main"],
            &w,
        ),
        "AC8: delete succeeds when rev-expr lease matches remote",
    );
    let remote_refs =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &o).stdout).into_owned();
    assert!(
        !remote_refs.contains("refs/heads/main"),
        "AC8: remote main deleted, got: {remote_refs}"
    );
}

#[test]
fn push_force_with_lease_empty_expectation() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Fixture: `tpl` commits A→B→C; `src` is a clone with a detached HEAD (so
    // `main` is not checked out); `dst` clones `src` and creates `branch` at C.
    let fixture = || {
        let work = tempfile::tempdir().expect("work dir");
        let tpl = work.path().join("tpl");
        std::fs::create_dir_all(&tpl).expect("mkdir tpl");
        assert_cli_success(&run_libra_command(&["init"], &tpl), "init tpl");
        run_libra_command(&["config", "set", "user.name", "t"], &tpl);
        run_libra_command(&["config", "set", "user.email", "t@t"], &tpl);
        for name in ["A", "B", "C"] {
            std::fs::write(tpl.join("f.txt"), format!("{name}\n")).expect("write f");
            assert_cli_success(&run_libra_command(&["add", "f.txt"], &tpl), "stage");
            assert_cli_success(
                &run_libra_command(&["commit", "-m", name, "--no-verify"], &tpl),
                "commit",
            );
        }
        let src = work.path().join("src");
        assert_cli_success(
            &run_libra_command(&["clone", "./tpl", "src"], work.path()),
            "clone src",
        );
        run_libra_command(&["config", "set", "user.name", "t"], &src);
        run_libra_command(&["config", "set", "user.email", "t@t"], &src);
        run_libra_command(&["config", "set", "commit.gpgSign", "false"], &src);
        run_libra_command(&["config", "set", "vault.signing", "false"], &src);
        assert_cli_success(
            &run_libra_command(&["switch", "--detach", "HEAD"], &src),
            "detach src HEAD",
        );
        let dst = work.path().join("dst");
        assert_cli_success(
            &run_libra_command(&["clone", "./src", "dst"], work.path()),
            "clone dst",
        );
        run_libra_command(&["config", "set", "user.name", "t"], &dst);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dst);
        assert_cli_success(
            &run_libra_command(&["branch", "branch", "main"], &dst),
            "create branch at C",
        );
        (work, src, dst)
    };
    let ref_of = |repo: &std::path::Path, name: &str| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .find(|line| line.ends_with(name))
            .and_then(|line| line.split_whitespace().next())
            .map(str::to_string)
    };

    // AC1: an empty expectation lets a genuinely new branch through.
    let (_work, src, dst) = fixture();
    let c = ref_of(&src, "refs/heads/main").expect("src main");
    assert_cli_success(
        &run_libra_command(
            &["push", "--force-with-lease=branch:", "origin", "branch"],
            &dst,
        ),
        "AC1: empty lease creates the branch",
    );
    assert_eq!(
        ref_of(&src, "refs/heads/branch"),
        Some(c.clone()),
        "AC1: src/branch points at C"
    );

    // The same push without a lease is a plain fast-forward (precondition).
    let (_work_ff, src_ff, dst_ff) = fixture();
    let c_ff = ref_of(&src_ff, "refs/heads/main").expect("src_ff main");
    assert_cli_success(
        &run_libra_command(&["push", "origin", "branch"], &dst_ff),
        "precondition: without a lease the push is a fast-forward",
    );
    assert_eq!(ref_of(&src_ff, "refs/heads/branch"), Some(c_ff));

    // AC2/AC3: an existing remote branch is stale even though the push would be
    // a fast-forward, and nothing changes.
    let (_work2, src2, dst2) = fixture();
    let b = {
        let out = run_libra_command(&["rev-parse", "main^"], &src2);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["branch", "branch", &b], &src2),
        "seed src/branch at B",
    );
    let before = run_libra_command(&["show-ref"], &src2).stdout;
    let out = run_libra_command(
        &["push", "--force-with-lease=branch:", "origin", "branch"],
        &dst2,
    );
    assert!(!out.status.success(), "AC2: the empty lease is stale");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "AC2: {stderr}");
    assert!(stderr.contains("stale info"), "AC2: {stderr}");
    assert_eq!(
        run_libra_command(&["show-ref"], &src2).stdout,
        before,
        "AC3: the remote refs are unchanged"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_push_local_delete_flag_and_missing_ref() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["tag", "v1"], &repo_dir), "tag v1");

    let target = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], target.path()),
        "init bare target",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--tags",
                target.path().to_str().unwrap(),
                branch.as_str(),
            ],
            &repo_dir,
        ),
        "push --tags",
    );

    // O5: `--delete <tag>` removes the tag on the local target.
    let del = run_libra_command(
        &["push", "--delete", target.path().to_str().unwrap(), "v1"],
        &repo_dir,
    );
    assert_cli_success(&del, "push --delete v1");
    let ls = run_libra_command(&["ls-remote", target.path().to_str().unwrap()], &repo_dir);
    assert_cli_success(&ls, "ls-remote after --delete");
    assert!(!String::from_utf8_lossy(&ls.stdout).contains("refs/tags/v1"));

    // O5: deleting a missing ref fails with the remote-ref-not-exist diagnostic.
    let missing = run_libra_command(
        &[
            "push",
            "--delete",
            target.path().to_str().unwrap(),
            "no-such-ref",
        ],
        &repo_dir,
    );
    assert!(!missing.status.success(), "missing ref delete must fail");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("remote ref does not exist"),
        "missing ref diagnostic: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #531 PS-01: bare-name local repository resolution, refusal gates,
// and logical state snapshots (GC-PS-04 / GC-PS-05).
// ---------------------------------------------------------------------------

struct Ps01Fixture {
    _root: TempDir,
    home: std::path::PathBuf,
    src: std::path::PathBuf,
    dst: std::path::PathBuf,
    dst2: std::path::PathBuf,
    plaindir: std::path::PathBuf,
    other: std::path::PathBuf,
    absent: std::path::PathBuf,
    main_oid: String,
}

impl Ps01Fixture {
    fn new() -> Self {
        let root = TempDir::new().expect("ps01 tempdir");
        let home = root.path().join(".isolated-home");
        fs::create_dir_all(home.join(".config")).expect("create isolated home");

        let src = root.path().join("src");
        fs::create_dir_all(&src).expect("create src");
        let fx = Self {
            _root: root,
            home,
            src: src.clone(),
            dst: src.join("dst"),
            dst2: src.join("dst2"),
            plaindir: src.join("plaindir"),
            other: src.parent().unwrap().join("other"),
            absent: src.join("nosuch"),
            main_oid: String::new(),
        };

        // FX-SRC: main (one), b1 (two), b2 (three), annotated tag t1, lightweight tag light.
        assert_cli_success(
            &fx.run_libra(&["init", "--vault=false"], &fx.src, &[]),
            "init src",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.name", "Test User"], &fx.src, &[]),
            "config name",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.email", "test@example.com"], &fx.src, &[]),
            "config email",
        );
        fs::write(fx.src.join("a"), "one\n").expect("write a");
        assert_cli_success(&fx.run_libra(&["add", "a"], &fx.src, &[]), "add a");
        assert_cli_success(
            &fx.run_libra(&["commit", "-m", "one", "--no-verify"], &fx.src, &[]),
            "commit one",
        );
        let main_oid =
            String::from_utf8_lossy(&fx.run_libra(&["rev-parse", "HEAD"], &fx.src, &[]).stdout)
                .trim()
                .to_string();
        assert_cli_success(
            &fx.run_libra(&["tag", "-a", "t1", "-m", "tag t1"], &fx.src, &[]),
            "annotated tag t1",
        );
        assert_cli_success(&fx.run_libra(&["tag", "light"], &fx.src, &[]), "light tag");

        assert_cli_success(
            &fx.run_libra(&["switch", "-c", "b1"], &fx.src, &[]),
            "switch b1",
        );
        fs::write(fx.src.join("a"), "two\n").expect("write two");
        assert_cli_success(
            &fx.run_libra(&["commit", "-am", "two", "--no-verify"], &fx.src, &[]),
            "commit two",
        );

        assert_cli_success(
            &fx.run_libra(&["switch", "main"], &fx.src, &[]),
            "switch main",
        );
        assert_cli_success(
            &fx.run_libra(&["switch", "-c", "b2"], &fx.src, &[]),
            "switch b2",
        );
        fs::write(fx.src.join("a"), "three\n").expect("write three");
        assert_cli_success(
            &fx.run_libra(&["commit", "-am", "three", "--no-verify"], &fx.src, &[]),
            "commit three",
        );
        assert_cli_success(
            &fx.run_libra(&["switch", "main"], &fx.src, &[]),
            "back to main",
        );

        // FX-DST-SENTINEL at T/src/dst (bare Git repo with refs/heads/sentinel).
        let git_init = fx.run_git(&["init", "--bare", fx.dst.to_str().unwrap()], &fx.src);
        assert!(
            git_init.status.success(),
            "git init --bare dst: {git_init:?}"
        );
        let seed = TempDir::new().expect("sentinel seed");
        assert!(fx.run_git(&["init"], seed.path()).status.success());
        assert!(
            fx.run_git(&["config", "user.name", "Seed"], seed.path())
                .status
                .success()
        );
        assert!(
            fx.run_git(&["config", "user.email", "seed@example.com"], seed.path())
                .status
                .success()
        );
        fs::write(seed.path().join("sentinel.txt"), "sentinel\n").expect("write sentinel");
        assert!(
            fx.run_git(&["add", "sentinel.txt"], seed.path())
                .status
                .success()
        );
        assert!(
            fx.run_git(&["commit", "-m", "sentinel"], seed.path())
                .status
                .success()
        );
        let push_seed = fx.run_git(
            &["push", fx.dst.to_str().unwrap(), "HEAD:refs/heads/sentinel"],
            seed.path(),
        );
        assert!(push_seed.status.success(), "seed sentinel: {push_seed:?}");

        // T/src/dst2: non-bare Libra repo.
        fs::create_dir_all(&fx.dst2).expect("create dst2");
        assert_cli_success(
            &fx.run_libra(&["init", "--vault=false"], &fx.dst2, &[]),
            "init dst2",
        );

        // FX-PLAIN at T/src/plaindir with SENTINEL file.
        fs::create_dir_all(&fx.plaindir).expect("create plaindir");
        fs::write(fx.plaindir.join("SENTINEL"), "sentinel").expect("write SENTINEL");

        // T/other: empty bare Git repo.
        let other_init = fx.run_git(&["init", "--bare", fx.other.to_str().unwrap()], &fx.src);
        assert!(
            other_init.status.success(),
            "git init --bare other: {other_init:?}"
        );

        Self { main_oid, ..fx }
    }

    fn run_libra(
        &self,
        args: &[&str],
        cwd: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        isolate_offline_libra_command(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", self.home.join("system.db"));
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute libra")
    }

    fn run_git(&self, args: &[&str], cwd: &std::path::Path) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", self.home.join("system.db"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("execute git")
    }

    fn snapshot(
        &self,
        git_targets: &[&std::path::Path],
        libra_targets: &[&std::path::Path],
        plain_dirs: &[&std::path::Path],
        absent_paths: &[&std::path::Path],
    ) -> Ps01StateSnapshot {
        let src_refs = ps01_read_reference_rows(&self.src);
        let cfg = self.run_libra(&["config", "--list"], &self.src, &[]);
        assert_cli_success(&cfg, "config --list snapshot");
        let git_snapshots = git_targets
            .iter()
            .map(|dir| (dir.to_path_buf(), ps01_hash_tree(dir)))
            .collect();
        let libra_snapshots = libra_targets
            .iter()
            .map(|dir| {
                (
                    dir.to_path_buf(),
                    ps01_read_reference_rows(dir),
                    ps01_hash_tree(&dir.join(".libra/objects")),
                )
            })
            .collect();
        let plain_snapshots = plain_dirs
            .iter()
            .map(|dir| (dir.to_path_buf(), ps01_hash_tree(dir)))
            .collect();
        let absent_snapshots = absent_paths
            .iter()
            .map(|p| (p.to_path_buf(), p.exists()))
            .collect();
        Ps01StateSnapshot {
            src_refs,
            src_config: cfg.stdout,
            git_snapshots,
            libra_snapshots,
            plain_snapshots,
            absent_snapshots,
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Ps01RefRow {
    name: Option<String>,
    kind: String,
    commit: Option<String>,
    remote: Option<String>,
}

type Ps01LibraRepoSnapshot = (std::path::PathBuf, Vec<Ps01RefRow>, Vec<(String, String)>);

#[derive(Debug, PartialEq, Eq)]
struct Ps01StateSnapshot {
    src_refs: Vec<Ps01RefRow>,
    src_config: Vec<u8>,
    git_snapshots: Vec<(std::path::PathBuf, Vec<(String, String)>)>,
    libra_snapshots: Vec<Ps01LibraRepoSnapshot>,
    plain_snapshots: Vec<(std::path::PathBuf, Vec<(String, String)>)>,
    absent_snapshots: Vec<(std::path::PathBuf, bool)>,
}

fn ps01_read_reference_rows(repo: &std::path::Path) -> Vec<Ps01RefRow> {
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_only,
    };

    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let store = open_git_store_read_only(&storage_dir)
            .await
            .expect("open repo git store");
        let mut rows: Vec<Ps01RefRow> = store
            .list_refs(None)
            .await
            .expect("query reference rows")
            .into_iter()
            .map(|record| {
                let (target_name, target_commit) = match record.target {
                    RefTarget::Direct(oid) => (None, Some(oid)),
                    RefTarget::Symbolic(sym) => (Some(sym), None),
                };
                match record.key {
                    RefKey::LocalHead { .. } => Ps01RefRow {
                        name: target_name,
                        kind: "Head".to_string(),
                        commit: target_commit,
                        remote: None,
                    },
                    RefKey::RemoteHead { remote } => Ps01RefRow {
                        name: target_name,
                        kind: "Head".to_string(),
                        commit: target_commit,
                        remote: Some(remote),
                    },
                    RefKey::LocalBranch { name } => Ps01RefRow {
                        name: Some(name),
                        kind: "Branch".to_string(),
                        commit: target_commit,
                        remote: None,
                    },
                    RefKey::RemoteBranch { remote, name } => Ps01RefRow {
                        name: Some(name),
                        kind: "Branch".to_string(),
                        commit: target_commit,
                        remote: Some(remote),
                    },
                    RefKey::Tag { name } => Ps01RefRow {
                        name: Some(name),
                        kind: "Tag".to_string(),
                        commit: target_commit,
                        remote: None,
                    },
                }
            })
            .collect();
        rows.sort();
        rows
    })
}

fn ps01_hash_tree(root: &std::path::Path) -> Vec<(String, String)> {
    use sha2::{Digest, Sha256};

    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        if !dir.exists() {
            return;
        }
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = fs::read(&path).expect("read file for hash");
                let digest = hex::encode(Sha256::digest(&bytes));
                out.push((rel, digest));
            }
        }
    }

    let mut items = Vec::new();
    walk(root, root, &mut items);
    items.sort();
    items
}

fn ps01_stderr_lines(output: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(ToString::to_string)
        .collect()
}

macro_rules! refusal_gates {
    (
        V {
            msg_fn: $msg_fn:ident,
            code_fn: $code_fn:ident,
            exit_fn: $exit_fn:ident,
            stdout_fn: $stdout_fn:ident,
            state_fn: $state_fn:ident,
            json_envelope_fn: $json_env_fn:ident,
            json_message_fn: $json_msg_fn:ident,
            machine_lines_fn: $machine_lines_fn:ident,
            machine_envelope_fn: $machine_env_fn:ident,
            machine_message_fn: $machine_msg_fn:ident,
            hint_fn: $hint_fn:ident,
            setup: |$fx:ident| $setup:block,
            argv: $argv:expr,
            env: $env:expr,
            snapshot: |$sfx:ident| $snap:expr,
            msg_prefix: $prefix:expr,
            code: $code:expr,
            exit: $exit:expr,
            hint: $hint:expr,
            envelope: $envelope:expr,
        }
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let lines = ps01_stderr_lines(&out);
            let want = format!("error: {}", $prefix);
            assert!(
                lines.first().is_some_and(|l| l.starts_with(&want)),
                "expected line 1 to start with {want:?}, got: {lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let lines = ps01_stderr_lines(&out);
            assert_eq!(
                lines.get(1).map(String::as_str),
                Some(concat!("Error-Code: ", $code)),
                "stderr={lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            assert_eq!(
                out.status.code(),
                Some($exit),
                "stderr={:?}",
                ps01_stderr_lines(&out)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                out.stdout
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let before = {
                let $sfx = &$fx;
                $snap
            };
            let _out = $fx.run_libra($argv, &$fx.src, $env);
            let after = {
                let $sfx = &$fx;
                $snap
            };
            assert_eq!(before, after, "refusal must not mutate any state");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_env_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--json"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let mut val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            val.as_object_mut().expect("json object").remove("message");
            assert_eq!(val, $envelope);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_msg_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--json"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!(
                    "invalid json stderr ({e}): {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            let msg = val["message"].as_str().expect("message string");
            assert!(
                msg.starts_with($prefix),
                "expected message starting with {:?}, got {msg:?}",
                $prefix
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--machine"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected 1 machine line, got: {stderr:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_env_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--machine"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let mut val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid machine json ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            val.as_object_mut().expect("json object").remove("message");
            assert_eq!(val, $envelope);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_msg_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--machine"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!(
                    "invalid machine json ({e}): {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            let msg = val["message"].as_str().expect("message string");
            assert!(
                msg.starts_with($prefix),
                "expected machine message starting with {:?}, got {msg:?}",
                $prefix
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let hints: Vec<String> = ps01_stderr_lines(&out)
                .into_iter()
                .filter(|l| l.starts_with("Hint: "))
                .collect();
            assert_eq!(hints, vec![format!("Hint: {}", $hint)]);
        }
    };
    (
        F {
            msg_fn: $msg_fn:ident,
            code_fn: $code_fn:ident,
            exit_fn: $exit_fn:ident,
            stdout_fn: $stdout_fn:ident,
            state_fn: $state_fn:ident,
            json_fn: $json_fn:ident,
            machine_lines_fn: $machine_lines_fn:ident,
            machine_json_fn: $machine_json_fn:ident,
            hint_fn: $hint_fn:ident,
            setup: |$fx:ident| $setup:block,
            argv: $argv:expr,
            env: $env:expr,
            snapshot: |$sfx:ident| $snap:expr,
            msg: $msg:expr,
            code: $code:expr,
            exit: $exit:expr,
            hint: $hint:expr,
            json: $json:expr,
        }
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let lines = ps01_stderr_lines(&out);
            assert_eq!(
                lines.first().map(String::as_str),
                Some(concat!("fatal: ", $msg)),
                "stderr={lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let lines = ps01_stderr_lines(&out);
            assert_eq!(
                lines.get(1).map(String::as_str),
                Some(concat!("Error-Code: ", $code)),
                "stderr={lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            assert_eq!(
                out.status.code(),
                Some($exit),
                "stderr={:?}",
                ps01_stderr_lines(&out)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                out.stdout
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let before = {
                let $sfx = &$fx;
                $snap
            };
            let _out = $fx.run_libra($argv, &$fx.src, $env);
            let after = {
                let $sfx = &$fx;
                $snap
            };
            assert_eq!(before, after, "refusal must not mutate any state");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--json"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!(
                    "invalid json stderr ({e}): {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            assert_eq!(val, $json);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--machine"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected 1 machine line, got: {stderr:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let mut full_argv = vec!["--machine"];
            full_argv.extend_from_slice($argv);
            let out = $fx.run_libra(&full_argv, &$fx.src, $env);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!(
                    "invalid machine json ({e}): {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            assert_eq!(val, $json);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let $fx = Ps01Fixture::new();
            $setup
            let out = $fx.run_libra($argv, &$fx.src, $env);
            let hints: Vec<String> = ps01_stderr_lines(&out)
                .into_iter()
                .filter(|l| l.starts_with("Hint: "))
                .collect();
            assert_eq!(hints, vec![format!("Hint: {}", $hint)]);
        }
    };
}

refusal_gates!(V {
    msg_fn: ps01_non_repo_dir__msg,
    code_fn: ps01_non_repo_dir__code,
    exit_fn: ps01_non_repo_dir__exit,
    stdout_fn: ps01_non_repo_dir__stdout,
    state_fn: ps01_non_repo_dir__state,
    json_envelope_fn: ps01_non_repo_dir__json_envelope,
    json_message_fn: ps01_non_repo_dir__json_message,
    machine_lines_fn: ps01_non_repo_dir__machine_lines,
    machine_envelope_fn: ps01_non_repo_dir__machine_envelope,
    machine_message_fn: ps01_non_repo_dir__machine_message,
    hint_fn: ps01_non_repo_dir__hint,
    setup: |_fx| {},
    argv: &["push", "plaindir", "main"],
    env: &[],
    snapshot: |fx| fx.snapshot(&[], &[], &[fx.plaindir.as_path()], &[fx.absent.as_path()]),
    msg_prefix: "invalid remote URL 'plaindir': invalid local repository 'plaindir': ",
    code: "LBR-CLI-002",
    exit: 129,
    hint: "check the remote URL with 'libra remote get-url <name>'",
    envelope: serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "error",
        "hints": ["check the remote URL with 'libra remote get-url <name>'"]
    }),
});

refusal_gates!(F {
    msg_fn: ps01_config_read_fails__msg,
    code_fn: ps01_config_read_fails__code,
    exit_fn: ps01_config_read_fails__exit,
    stdout_fn: ps01_config_read_fails__stdout,
    state_fn: ps01_config_read_fails__state,
    json_fn: ps01_config_read_fails__json,
    machine_lines_fn: ps01_config_read_fails__machine_lines,
    machine_json_fn: ps01_config_read_fails__machine_json,
    hint_fn: ps01_config_read_fails__hint,
    setup: |fx| {
        assert_cli_success(
            &fx.run_libra(&["remote", "add", "dst", "../other"], &fx.src, &[]),
            "configure remote dst -> ../other",
        );
    },
    argv: &["push", "dst", "main"],
    env: &[
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_PUSH_FAIL_REMOTE_CONFIG_READ", "1"),
    ],
    snapshot: |fx| fx.snapshot(
        &[fx.dst.as_path(), fx.other.as_path()],
        &[],
        &[],
        &[fx.absent.as_path()],
    ),
    msg: "failed to read repository state: LIBRA_TEST_PUSH_FAIL_REMOTE_CONFIG_READ failpoint",
    code: "LBR-REPO-002",
    exit: 128,
    hint: "try 'libra status' to verify repository state",
    json: serde_json::json!({
        "ok": false,
        "error_code": "LBR-REPO-002",
        "category": "repo",
        "exit_code": 128,
        "severity": "fatal",
        "message": "failed to read repository state: LIBRA_TEST_PUSH_FAIL_REMOTE_CONFIG_READ failpoint",
        "hints": ["try 'libra status' to verify repository state"]
    }),
});

#[test]
fn ps01_missing_name_unchanged() {
    let fx = Ps01Fixture::new();
    let out = fx.run_libra(&["push", "nosuch", "main"], &fx.src, &[]);
    assert!(!out.status.success(), "push nosuch main must fail");
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: remote 'nosuch' not found"),
        "stderr={lines:?}"
    );
}

#[test]
fn ps01_bare_name_git_target() {
    let fx = Ps01Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["push", "dst", "main"], &fx.src, &[]),
        "push dst main",
    );
    let rev = fx.run_git(&["--git-dir=dst", "rev-parse", "refs/heads/main"], &fx.src);
    assert!(rev.status.success(), "git rev-parse dst main: {rev:?}");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), fx.main_oid);
}

#[test]
fn ps01_bare_name_libra_target() {
    let fx = Ps01Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["push", "dst2", "main:noop"], &fx.src, &[]),
        "push dst2 main:noop",
    );
    let show = fx.run_libra(&["show-ref"], &fx.dst2, &[]);
    assert_cli_success(&show, "show-ref dst2");
    let stdout = String::from_utf8_lossy(&show.stdout);
    let expected = format!("{} refs/heads/noop", fx.main_oid);
    assert!(
        stdout.lines().any(|line| line.trim() == expected),
        "expected {expected:?} in dst2 show-ref:\n{stdout}"
    );
}

#[test]
fn ps01_configured_remote_routes_to_url() {
    let fx = Ps01Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "dst", "../other"], &fx.src, &[]),
        "remote add dst ../other",
    );
    assert_cli_success(
        &fx.run_libra(&["push", "dst", "main"], &fx.src, &[]),
        "push dst main (configured remote)",
    );
    let rev = fx.run_git(
        &["--git-dir=../other", "rev-parse", "refs/heads/main"],
        &fx.src,
    );
    assert!(rev.status.success(), "git rev-parse ../other main: {rev:?}");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), fx.main_oid);
}

#[test]
fn ps01_configured_remote_leaves_dir() {
    let fx = Ps01Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "dst", "../other"], &fx.src, &[]),
        "remote add dst ../other",
    );
    assert_cli_success(
        &fx.run_libra(&["push", "dst", "main"], &fx.src, &[]),
        "push dst main (configured remote)",
    );
    let refs = fx.run_git(
        &["--git-dir=dst", "for-each-ref", "--format=%(refname)"],
        &fx.src,
    );
    assert!(refs.status.success(), "for-each-ref dst: {refs:?}");
    assert_eq!(
        String::from_utf8_lossy(&refs.stdout).trim(),
        "refs/heads/sentinel"
    );
}

#[test]
fn ps01_json_remote_is_arg() {
    let fx = Ps01Fixture::new();
    let out = fx.run_libra(&["--json", "push", "dst", "main"], &fx.src, &[]);
    assert_cli_success(&out, "--json push dst main");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse json stdout");
    assert_eq!(json["data"]["remote"], "dst");
}

#[test]
fn ps01_bare_name_tracking_row_like_dot_slash() {
    let fx = Ps01Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["push", "dst", "main"], &fx.src, &[]),
        "push dst main",
    );
    // `DEFER-PS-10`: pushing to an anonymous target (bare name or `./dst`)
    // writes no synthetic `refs/remotes/<arg>/*` tracking rows, matching Git.
    let rows: Vec<Ps01RefRow> = ps01_read_reference_rows(&fx.src)
        .into_iter()
        .filter(|row| row.kind == "Branch" && row.remote.is_some())
        .collect();
    assert!(
        rows.is_empty(),
        "anonymous bare-name push must not create remote tracking rows: {rows:?}"
    );
}

#[test]
fn ps01_snapshot_detects_target_file() {
    let fx = Ps01Fixture::new();
    let before = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    fs::write(fx.dst.join("description"), "mutated description\n").expect("mutate git target file");
    let after = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_ne!(before, after);
}

#[test]
fn ps01_snapshot_detects_source_ref_row() {
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_write,
    };

    let fx = Ps01Fixture::new();
    let before = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let store = open_git_store_read_write(&fx.src.join(".libra"))
            .await
            .expect("open src git store");
        store
            .update_ref_cas(
                &RefKey::RemoteBranch {
                    remote: "probe".to_string(),
                    name: "refs/remotes/probe/main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(fx.main_oid.clone())),
                &[],
            )
            .await
            .expect("insert probe reference row");
    });
    let after = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_ne!(before, after);
}

#[test]
fn ps01_snapshot_detects_source_config() {
    let fx = Ps01Fixture::new();
    let before = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_cli_success(
        &fx.run_libra(&["config", "ps01.probe", "changed"], &fx.src, &[]),
        "mutate source config",
    );
    let after = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_ne!(before, after);
}

#[test]
fn ps01_snapshot_detects_plain_sentinel() {
    let fx = Ps01Fixture::new();
    let before = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    fs::write(fx.plaindir.join("SENTINEL"), "mutated").expect("mutate plaindir sentinel");
    let after = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_ne!(before, after);
}

#[test]
fn ps01_snapshot_detects_absent_created() {
    let fx = Ps01Fixture::new();
    let before = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    fs::write(&fx.absent, "created").expect("create absent path");
    let after = fx.snapshot(
        &[fx.dst.as_path()],
        &[fx.dst2.as_path()],
        &[fx.plaindir.as_path()],
        &[fx.absent.as_path()],
    );
    assert_ne!(before, after);
}

// ---------------------------------------------------------------------------
// Issue #531 PS-02: `--all`/`--branches` & mutual exclusions (117 gates)
// ---------------------------------------------------------------------------

struct Ps02Fixture {
    _root: TempDir,
    home: std::path::PathBuf,
    src: std::path::PathBuf,
    dst: std::path::PathBuf,
    clean: std::path::PathBuf,
    clean2: std::path::PathBuf,
    up_git: std::path::PathBuf,
    absent: std::path::PathBuf,
}

impl Ps02Fixture {
    fn new() -> Self {
        let root = TempDir::new().expect("ps02 tempdir");
        let home = root.path().join(".isolated-home");
        fs::create_dir_all(home.join(".config")).expect("create isolated home");

        let src = root.path().join("src");
        let dst = root.path().join("dst");
        let clean = root.path().join("clean");
        let clean2 = root.path().join("clean2");
        let up_git = root.path().join("up.git");
        let absent = src.join("nosuch");
        fs::create_dir_all(&src).expect("create src");

        let fx = Self {
            _root: root,
            home,
            src,
            dst,
            clean,
            clean2,
            up_git,
            absent,
        };

        // FX-SRC: main (one), b1 (two), b2 (three), annotated tag t1, lightweight tag light.
        assert_cli_success(
            &fx.run_libra(&["init", "--vault=false"], &fx.src, &[]),
            "init src",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.name", "Test User"], &fx.src, &[]),
            "config name",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.email", "test@example.com"], &fx.src, &[]),
            "config email",
        );
        fs::write(fx.src.join("a"), "one\n").expect("write a");
        assert_cli_success(&fx.run_libra(&["add", "a"], &fx.src, &[]), "add a");
        assert_cli_success(
            &fx.run_libra(&["commit", "-m", "one", "--no-verify"], &fx.src, &[]),
            "commit one",
        );
        assert_cli_success(
            &fx.run_libra(&["tag", "-a", "t1", "-m", "tag t1"], &fx.src, &[]),
            "annotated tag t1",
        );
        assert_cli_success(&fx.run_libra(&["tag", "light"], &fx.src, &[]), "light tag");

        assert_cli_success(
            &fx.run_libra(&["switch", "-c", "b1"], &fx.src, &[]),
            "switch b1",
        );
        fs::write(fx.src.join("a"), "two\n").expect("write two");
        assert_cli_success(
            &fx.run_libra(&["commit", "-am", "two", "--no-verify"], &fx.src, &[]),
            "commit two",
        );

        assert_cli_success(
            &fx.run_libra(&["switch", "main"], &fx.src, &[]),
            "switch main",
        );
        assert_cli_success(
            &fx.run_libra(&["switch", "-c", "b2"], &fx.src, &[]),
            "switch b2",
        );
        fs::write(fx.src.join("a"), "three\n").expect("write three");
        assert_cli_success(
            &fx.run_libra(&["commit", "-am", "three", "--no-verify"], &fx.src, &[]),
            "commit three",
        );
        assert_cli_success(
            &fx.run_libra(&["switch", "main"], &fx.src, &[]),
            "back to main",
        );

        // FX-DST-SENTINEL at T/dst (`../dst` from T/src).
        assert!(
            fx.run_git(&["init", "--bare", fx.dst.to_str().unwrap()], &fx.src)
                .status
                .success()
        );
        let seed = TempDir::new().expect("sentinel seed");
        assert!(fx.run_git(&["init"], seed.path()).status.success());
        assert!(
            fx.run_git(&["config", "user.name", "Seed"], seed.path())
                .status
                .success()
        );
        assert!(
            fx.run_git(&["config", "user.email", "seed@example.com"], seed.path())
                .status
                .success()
        );
        fs::write(seed.path().join("sentinel.txt"), "sentinel\n").expect("write sentinel");
        assert!(
            fx.run_git(&["add", "sentinel.txt"], seed.path())
                .status
                .success()
        );
        assert!(
            fx.run_git(&["commit", "-m", "sentinel"], seed.path())
                .status
                .success()
        );
        assert!(
            fx.run_git(
                &["push", fx.dst.to_str().unwrap(), "HEAD:refs/heads/sentinel"],
                seed.path(),
            )
            .status
            .success()
        );

        // FX-DST-CLEAN at T/clean and T/clean2.
        assert!(
            fx.run_git(&["init", "--bare", fx.clean.to_str().unwrap()], &fx.src)
                .status
                .success()
        );
        assert!(
            fx.run_git(&["init", "--bare", fx.clean2.to_str().unwrap()], &fx.src)
                .status
                .success()
        );

        fx
    }

    fn setup_up(&self) {
        assert!(
            self.run_git(
                &["init", "--bare", self.up_git.to_str().unwrap()],
                &self.src
            )
            .status
            .success()
        );
        assert_cli_success(
            &self.run_libra(&["remote", "add", "up", "../up.git"], &self.src, &[]),
            "remote add up",
        );
        assert_cli_success(
            &self.run_libra(&["config", "branch.main.remote", "up"], &self.src, &[]),
            "branch.main.remote",
        );
        assert_cli_success(
            &self.run_libra(
                &["config", "branch.main.merge", "refs/heads/main"],
                &self.src,
                &[],
            ),
            "branch.main.merge",
        );
    }

    fn setup_non_ff(&self) {
        // 1. Initial push --all ../clean2
        assert_cli_success(
            &self.run_libra(&["push", "--all", "../clean2"], &self.src, &[]),
            "initial push --all ../clean2",
        );
        // 2. Advance b1 locally (legal fast-forward, alphabetically before b2).
        assert_cli_success(
            &self.run_libra(&["switch", "b1"], &self.src, &[]),
            "switch b1",
        );
        fs::write(self.src.join("b1_ff.txt"), "ff\n").expect("write b1_ff");
        assert_cli_success(
            &self.run_libra(&["add", "b1_ff.txt"], &self.src, &[]),
            "add b1_ff",
        );
        assert_cli_success(
            &self.run_libra(&["commit", "-m", "b1 ff", "--no-verify"], &self.src, &[]),
            "commit b1 ff",
        );
        // 3. Advance b2 in ../clean2 via a temp Git clone.
        let work = TempDir::new().expect("clean2 clone");
        assert!(
            self.run_git(
                &[
                    "clone",
                    self.clean2.to_str().unwrap(),
                    work.path().to_str().unwrap(),
                ],
                &self.src,
            )
            .status
            .success()
        );
        assert!(
            self.run_git(&["config", "user.name", "Remote"], work.path())
                .status
                .success()
        );
        assert!(
            self.run_git(&["config", "user.email", "remote@example.com"], work.path())
                .status
                .success()
        );
        assert!(
            self.run_git(&["checkout", "b2"], work.path())
                .status
                .success()
        );
        fs::write(work.path().join("remote_b2.txt"), "remote\n").expect("write remote_b2");
        assert!(
            self.run_git(&["add", "remote_b2.txt"], work.path())
                .status
                .success()
        );
        assert!(
            self.run_git(&["commit", "-m", "remote b2"], work.path())
                .status
                .success()
        );
        assert!(
            self.run_git(&["push", "origin", "b2"], work.path())
                .status
                .success()
        );
        // 4. Diverge b2 locally, then switch back to main.
        assert_cli_success(
            &self.run_libra(&["switch", "b2"], &self.src, &[]),
            "switch b2",
        );
        fs::write(self.src.join("local_b2.txt"), "local\n").expect("write local_b2");
        assert_cli_success(
            &self.run_libra(&["add", "local_b2.txt"], &self.src, &[]),
            "add local_b2",
        );
        assert_cli_success(
            &self.run_libra(&["commit", "-m", "local b2", "--no-verify"], &self.src, &[]),
            "commit local b2",
        );
        assert_cli_success(
            &self.run_libra(&["switch", "main"], &self.src, &[]),
            "switch main",
        );
    }

    fn src_heads_map(&self) -> std::collections::BTreeMap<String, String> {
        let out = self.run_libra(&["show-ref", "--heads"], &self.src, &[]);
        assert_cli_success(&out, "show-ref --heads");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (oid, name) = line.split_once(' ')?;
                Some((name.trim().to_string(), oid.trim().to_string()))
            })
            .collect()
    }

    fn git_refs_map(
        &self,
        git_dir: &std::path::Path,
    ) -> std::collections::BTreeMap<String, String> {
        let out = self.run_git(
            &[
                "--git-dir",
                git_dir.to_str().unwrap(),
                "for-each-ref",
                "--format=%(refname) %(objectname)",
            ],
            &self.src,
        );
        assert!(out.status.success(), "git for-each-ref failed: {out:?}");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (name, oid) = line.split_once(' ')?;
                Some((name.trim().to_string(), oid.trim().to_string()))
            })
            .collect()
    }

    fn run_libra(
        &self,
        args: &[&str],
        cwd: &std::path::Path,
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        isolate_offline_libra_command(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", self.home.join("system.db"));
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("execute libra")
    }

    fn run_git(&self, args: &[&str], cwd: &std::path::Path) -> std::process::Output {
        Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", self.home.join("system.db"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("execute git")
    }

    fn snapshot(&self, git_targets: &[&std::path::Path]) -> Ps01StateSnapshot {
        let src_refs = ps01_read_reference_rows(&self.src);
        let cfg = self.run_libra(&["config", "--list"], &self.src, &[]);
        assert_cli_success(&cfg, "config --list snapshot");
        let git_snapshots = git_targets
            .iter()
            .map(|dir| (dir.to_path_buf(), ps01_hash_tree(dir)))
            .collect();
        Ps01StateSnapshot {
            src_refs,
            src_config: cfg.stdout,
            git_snapshots,
            libra_snapshots: Vec::new(),
            plain_snapshots: Vec::new(),
            absent_snapshots: vec![(self.absent.clone(), self.absent.exists())],
        }
    }
}

macro_rules! ps02_refusal_gates {
    (
        U {
            msg_fn: $msg_fn:ident,
            code_fn: $code_fn:ident,
            exit_fn: $exit_fn:ident,
            stdout_fn: $stdout_fn:ident,
            state_fn: $state_fn:ident,
            json_fn: $json_fn:ident,
            machine_lines_fn: $machine_lines_fn:ident,
            machine_json_fn: $machine_json_fn:ident,
            argv: $argv:expr,
            severity: $severity:expr,
            prefix: $prefix:expr,
            msg: $msg:expr,
        }
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let fx = Ps02Fixture::new();
            let out = fx.run_libra($argv, &fx.src, &[]);
            let lines = ps01_stderr_lines(&out);
            assert_eq!(
                lines.first().map(String::as_str),
                Some(concat!($prefix, $msg)),
                "stderr={lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let fx = Ps02Fixture::new();
            let out = fx.run_libra($argv, &fx.src, &[]);
            let lines = ps01_stderr_lines(&out);
            assert_eq!(
                lines.get(1).map(String::as_str),
                Some("Error-Code: LBR-CLI-002"),
                "stderr={lines:?}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let fx = Ps02Fixture::new();
            let out = fx.run_libra($argv, &fx.src, &[]);
            assert_eq!(out.status.code(), Some(129), "stderr={:?}", ps01_stderr_lines(&out));
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let fx = Ps02Fixture::new();
            let out = fx.run_libra($argv, &fx.src, &[]);
            assert!(out.stdout.is_empty(), "stdout={:?}", out.stdout);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let fx = Ps02Fixture::new();
            let before = fx.snapshot(&[fx.dst.as_path()]);
            let _out = fx.run_libra($argv, &fx.src, &[]);
            let after = fx.snapshot(&[fx.dst.as_path()]);
            assert_eq!(before, after, "refusal must not mutate state");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let fx = Ps02Fixture::new();
            let mut full = vec!["--json"];
            full.extend_from_slice($argv);
            let out = fx.run_libra(&full, &fx.src, &[]);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!("invalid json ({e}): {}", String::from_utf8_lossy(&out.stderr))
            });
            let want = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": $severity,
                "message": $msg,
            });
            assert_eq!(val, want);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let fx = Ps02Fixture::new();
            let mut full = vec!["--machine"];
            full.extend_from_slice($argv);
            let out = fx.run_libra(&full, &fx.src, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr:?}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let fx = Ps02Fixture::new();
            let mut full = vec!["--machine"];
            full.extend_from_slice($argv);
            let out = fx.run_libra(&full, &fx.src, &[]);
            let val: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
                panic!("invalid machine json ({e}): {}", String::from_utf8_lossy(&out.stderr))
            });
            let want = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": $severity,
                "message": $msg,
            });
            assert_eq!(val, want);
        }
    };
}

ps02_refusal_gates!(U {
    msg_fn: ps02_all_mirror__msg,
    code_fn: ps02_all_mirror__code,
    exit_fn: ps02_all_mirror__exit,
    stdout_fn: ps02_all_mirror__stdout,
    state_fn: ps02_all_mirror__state,
    json_fn: ps02_all_mirror__json,
    machine_lines_fn: ps02_all_mirror__machine_lines,
    machine_json_fn: ps02_all_mirror__machine_json,
    argv: &["push", "--all", "--mirror", "../dst"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--all/--branches' and '--mirror' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_all_tags__msg,
    code_fn: ps02_all_tags__code,
    exit_fn: ps02_all_tags__exit,
    stdout_fn: ps02_all_tags__stdout,
    state_fn: ps02_all_tags__state,
    json_fn: ps02_all_tags__json,
    machine_lines_fn: ps02_all_tags__machine_lines,
    machine_json_fn: ps02_all_tags__machine_json,
    argv: &["push", "--all", "--tags", "../dst"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--tags' and '--all/--branches' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_all_delete_noref__msg,
    code_fn: ps02_all_delete_noref__code,
    exit_fn: ps02_all_delete_noref__exit,
    stdout_fn: ps02_all_delete_noref__stdout,
    state_fn: ps02_all_delete_noref__state,
    json_fn: ps02_all_delete_noref__json,
    machine_lines_fn: ps02_all_delete_noref__machine_lines,
    machine_json_fn: ps02_all_delete_noref__machine_json,
    argv: &["push", "--all", "--delete", "../dst"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--delete' and '--all/--branches' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_all_delete_ref__msg,
    code_fn: ps02_all_delete_ref__code,
    exit_fn: ps02_all_delete_ref__exit,
    stdout_fn: ps02_all_delete_ref__stdout,
    state_fn: ps02_all_delete_ref__state,
    json_fn: ps02_all_delete_ref__json,
    machine_lines_fn: ps02_all_delete_ref__machine_lines,
    machine_json_fn: ps02_all_delete_ref__machine_json,
    argv: &["push", "--all", "--delete", "../dst", "main"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--delete' and '--all/--branches' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_three_way__msg,
    code_fn: ps02_three_way__code,
    exit_fn: ps02_three_way__exit,
    stdout_fn: ps02_three_way__stdout,
    state_fn: ps02_three_way__state,
    json_fn: ps02_three_way__json,
    machine_lines_fn: ps02_three_way__machine_lines,
    machine_json_fn: ps02_three_way__machine_json,
    argv: &["push", "--tags", "--all", "--mirror", "../dst"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--tags', '--all/--branches', and '--mirror' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_four_way__msg,
    code_fn: ps02_four_way__code,
    exit_fn: ps02_four_way__exit,
    stdout_fn: ps02_four_way__stdout,
    state_fn: ps02_four_way__state,
    json_fn: ps02_four_way__json,
    machine_lines_fn: ps02_four_way__machine_lines,
    machine_json_fn: ps02_four_way__machine_json,
    argv: &["push", "--delete", "--all", "--tags", "--mirror", "../dst"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "options '--delete', '--tags', '--all/--branches', and '--mirror' cannot be used together",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_all_refspec__msg,
    code_fn: ps02_all_refspec__code,
    exit_fn: ps02_all_refspec__exit,
    stdout_fn: ps02_all_refspec__stdout,
    state_fn: ps02_all_refspec__state,
    json_fn: ps02_all_refspec__json,
    machine_lines_fn: ps02_all_refspec__machine_lines,
    machine_json_fn: ps02_all_refspec__machine_json,
    argv: &["push", "--all", "../dst", "main"],
    severity: "fatal",
    prefix: "fatal: ",
    msg: "--all can't be combined with refspecs",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_tags_no_repo__msg,
    code_fn: ps02_tags_no_repo__code,
    exit_fn: ps02_tags_no_repo__exit,
    stdout_fn: ps02_tags_no_repo__stdout,
    state_fn: ps02_tags_no_repo__state,
    json_fn: ps02_tags_no_repo__json,
    machine_lines_fn: ps02_tags_no_repo__machine_lines,
    machine_json_fn: ps02_tags_no_repo__machine_json,
    argv: &["push", "--tags"],
    severity: "error",
    prefix: "error: ",
    msg: "repository is required when specifying refspecs, --tags, or --mirror",
});

ps02_refusal_gates!(U {
    msg_fn: ps02_mirror_no_repo__msg,
    code_fn: ps02_mirror_no_repo__code,
    exit_fn: ps02_mirror_no_repo__exit,
    stdout_fn: ps02_mirror_no_repo__stdout,
    state_fn: ps02_mirror_no_repo__state,
    json_fn: ps02_mirror_no_repo__json,
    machine_lines_fn: ps02_mirror_no_repo__machine_lines,
    machine_json_fn: ps02_mirror_no_repo__machine_json,
    argv: &["push", "--mirror"],
    severity: "error",
    prefix: "error: ",
    msg: "repository is required when specifying refspecs, --tags, or --mirror",
});

// C-type refusal family: ps02_all_non_ff (9 gates)
const PS02_NON_FF_MSG: &str = "cannot push to 'refs/heads/b2': non-fast-forward update";

fn ps02_non_ff_json() -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CONFLICT-002",
        "category": "conflict",
        "exit_code": 1,
        "severity": "fatal",
        "message": PS02_NON_FF_MSG,
        "hints": [
            "pull and integrate remote changes first: 'libra pull'",
            "or use --force to overwrite (data loss risk)",
        ],
    })
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__msg() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: cannot push to 'refs/heads/b2': non-fast-forward update"),
        "stderr={lines:?}"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__code() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("Error-Code: LBR-CONFLICT-002"),
        "stderr={lines:?}"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__exit() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={:?}",
        ps01_stderr_lines(&out)
    );
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__stdout() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    assert!(out.stdout.is_empty(), "stdout={:?}", out.stdout);
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__state() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let before = fx.snapshot(&[fx.clean2.as_path()]);
    let _out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    let after = fx.snapshot(&[fx.clean2.as_path()]);
    assert_eq!(
        before, after,
        "atomic non-ff refusal must not write b1 or mutate state"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__json() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(
        &["--json", "push", "--atomic", "--all", "../clean2"],
        &fx.src,
        &[],
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stderr).expect("valid json");
    assert_eq!(val, ps02_non_ff_json());
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__machine_lines() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(
        &["--machine", "push", "--atomic", "--all", "../clean2"],
        &fx.src,
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr={stderr:?}");
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__machine_json() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(
        &["--machine", "push", "--atomic", "--all", "../clean2"],
        &fx.src,
        &[],
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stderr).expect("valid json");
    assert_eq!(val, ps02_non_ff_json());
}

#[test]
#[allow(non_snake_case)]
fn ps02_all_non_ff__hint() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let out = fx.run_libra(&["push", "--atomic", "--all", "../clean2"], &fx.src, &[]);
    let hints: Vec<String> = ps01_stderr_lines(&out)
        .into_iter()
        .filter(|l| l.starts_with("Hint: "))
        .collect();
    assert_eq!(
        hints,
        vec![
            "Hint: pull and integrate remote changes first: 'libra pull'".to_string(),
            "Hint: or use --force to overwrite (data loss risk)".to_string(),
        ]
    );
}

// 28 other integration gates for PS-02
#[test]
fn ps02_branches_mirror_same() {
    let fx = Ps02Fixture::new();
    let a = fx.run_libra(&["push", "--all", "--mirror", "../dst"], &fx.src, &[]);
    let b = fx.run_libra(&["push", "--branches", "--mirror", "../dst"], &fx.src, &[]);
    assert_eq!(b.stderr, a.stderr);
}

#[test]
fn ps02_branches_tags_same() {
    let fx = Ps02Fixture::new();
    let a = fx.run_libra(&["push", "--all", "--tags", "../dst"], &fx.src, &[]);
    let b = fx.run_libra(&["push", "--branches", "--tags", "../dst"], &fx.src, &[]);
    assert_eq!(b.stderr, a.stderr);
}

#[test]
fn ps02_branches_delete_same() {
    let fx = Ps02Fixture::new();
    let a = fx.run_libra(&["push", "--all", "--delete", "../dst"], &fx.src, &[]);
    let b = fx.run_libra(&["push", "--branches", "--delete", "../dst"], &fx.src, &[]);
    assert_eq!(b.stderr, a.stderr);
}

#[test]
fn ps02_branches_refspec_same() {
    let fx = Ps02Fixture::new();
    let a = fx.run_libra(&["push", "--all", "../dst", "main"], &fx.src, &[]);
    let b = fx.run_libra(&["push", "--branches", "../dst", "main"], &fx.src, &[]);
    assert_eq!(b.stderr, a.stderr);
}

#[test]
fn ps02_conflict_before_repo() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--all", "--mirror", "nosuch"], &fx.src, &[]);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: options '--all/--branches' and '--mirror' cannot be used together")
    );
}

#[test]
fn ps02_conflict_before_repo_absent() {
    let fx = Ps02Fixture::new();
    let _out = fx.run_libra(&["push", "--all", "--mirror", "nosuch"], &fx.src, &[]);
    assert!(!fx.absent.exists());
}

#[test]
fn ps02_all_tags_no_repo_msg() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--all", "--tags"], &fx.src, &[]);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: options '--tags' and '--all/--branches' cannot be used together")
    );
}

#[test]
fn ps02_branches_mirror_no_repo_msg() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--branches", "--mirror"], &fx.src, &[]);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: options '--all/--branches' and '--mirror' cannot be used together")
    );
}

#[test]
fn ps02_all_ref_lines() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--all", "../clean"], &fx.src, &[]);
    assert_cli_success(&out, "push --all ../clean");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with(" * "))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            " * [new branch]      b1 -> b1".to_string(),
            " * [new branch]      b2 -> b2".to_string(),
            " * [new branch]      main -> main".to_string(),
        ]
    );
}

#[test]
fn ps02_all_ref_set() {
    let fx = Ps02Fixture::new();
    let expected = fx.src_heads_map();
    assert_eq!(expected.len(), 3);
    let out = fx.run_libra(&["push", "--all", "../clean"], &fx.src, &[]);
    assert_cli_success(&out, "push --all ../clean");
    assert_eq!(fx.git_refs_map(&fx.clean), expected);
}

#[test]
fn ps02_branches_ref_set() {
    let fx = Ps02Fixture::new();
    let expected = fx.src_heads_map();
    let out = fx.run_libra(&["push", "--branches", "../clean2"], &fx.src, &[]);
    assert_cli_success(&out, "push --branches ../clean2");
    assert_eq!(fx.git_refs_map(&fx.clean2), expected);
}

#[test]
fn ps02_all_default_remote() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let expected = fx.src_heads_map();
    let out = fx.run_libra(&["push", "--all"], &fx.src, &[]);
    assert_cli_success(&out, "push --all default remote");
    let got: std::collections::BTreeSet<String> = fx
        .git_refs_map(&fx.up_git)
        .into_keys()
        .filter(|k| k.starts_with("refs/heads/"))
        .collect();
    let want: std::collections::BTreeSet<String> = expected.into_keys().collect();
    assert_eq!(got, want);
}

#[test]
fn ps02_all_dry_run() {
    let fx = Ps02Fixture::new();
    let before = fx.snapshot(&[fx.dst.as_path()]);
    let out = fx.run_libra(&["push", "--all", "--dry-run", "../dst"], &fx.src, &[]);
    assert_cli_success(&out, "push --all --dry-run ../dst");
    let after = fx.snapshot(&[fx.dst.as_path()]);
    assert_eq!(before, after);
}

#[test]
fn ps02_all_json_updates() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["--json", "push", "--all", "../clean"], &fx.src, &[]);
    assert_cli_success(&out, "--json push --all ../clean");
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    let remote_refs: Vec<&str> = val["data"]["updates"]
        .as_array()
        .expect("updates array")
        .iter()
        .map(|u| u["remote_ref"].as_str().expect("remote_ref string"))
        .collect();
    assert_eq!(
        remote_refs,
        vec!["refs/heads/b1", "refs/heads/b2", "refs/heads/main"]
    );
}

#[test]
fn ps02_all_follow_tags() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "--follow-tags", "../clean"],
        &fx.src,
        &[],
    );
    assert_cli_success(&out, "push --all --follow-tags ../clean");
    let tags: std::collections::BTreeSet<String> = fx
        .git_refs_map(&fx.clean)
        .into_keys()
        .filter(|k| k.starts_with("refs/tags/"))
        .collect();
    let want: std::collections::BTreeSet<String> =
        ["refs/tags/t1".to_string()].into_iter().collect();
    assert_eq!(tags, want);
}

#[test]
fn ps02_help_lists_all() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--help"], &fx.src, &[]);
    assert_cli_success(&out, "push --help");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--all"), "stdout={stdout}");
}

#[test]
fn ps02_help_lists_branches() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(&["push", "--help"], &fx.src, &[]);
    assert_cli_success(&out, "push --help");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--branches"), "stdout={stdout}");
}

#[test]
fn ps02_all_repeated_ref_set() {
    let fx = Ps02Fixture::new();
    let expected = fx.src_heads_map();
    let out = fx.run_libra(&["push", "--all", "--all", "../clean"], &fx.src, &[]);
    assert_cli_success(&out, "push --all --all ../clean");
    assert_eq!(fx.git_refs_map(&fx.clean), expected);
}

#[test]
fn ps02_all_branches_mixed_ref_set() {
    let fx = Ps02Fixture::new();
    let expected = fx.src_heads_map();
    let out = fx.run_libra(&["push", "--all", "--branches", "../clean"], &fx.src, &[]);
    assert_cli_success(&out, "push --all --branches ../clean");
    assert_eq!(fx.git_refs_map(&fx.clean), expected);
}

#[test]
fn ps02_repeated_selector_conflict_msg() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "--branches", "--tags", "../dst"],
        &fx.src,
        &[],
    );
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: options '--tags' and '--all/--branches' cannot be used together")
    );
}

#[test]
fn ps02_git_partial_msg() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "../clean"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some("fatal: local push failed: LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST failpoint"),
        "stderr={lines:?}"
    );
}

#[test]
fn ps02_git_partial_code() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "../clean"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("Error-Code: LBR-REPO-003"),
        "stderr={lines:?}"
    );
}

#[test]
fn ps02_git_partial_exit() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "../clean"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn ps02_git_partial_refs() {
    let fx = Ps02Fixture::new();
    let out = fx.run_libra(
        &["push", "--all", "../clean"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(out.status.code(), Some(128));
    let refs_out = fx.run_git(
        &[
            "--git-dir",
            fx.clean.to_str().unwrap(),
            "for-each-ref",
            "--format=%(refname)",
        ],
        &fx.src,
    );
    assert!(refs_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&refs_out.stdout).trim(),
        "refs/heads/b1"
    );
}

#[test]
fn ps02_git_partial_fetch_restores_tracking() {
    let fx = Ps02Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "cl", "../clean2"], &fx.src, &[]),
        "remote add cl",
    );
    assert_cli_success(
        &fx.run_libra(&["remote", "set-branches", "cl", "main"], &fx.src, &[]),
        "remote set-branches cl main",
    );
    assert_cli_success(
        &fx.run_libra(&["push", "cl", "b1"], &fx.src, &[]),
        "push cl b1",
    );
    assert_cli_success(&fx.run_libra(&["switch", "b1"], &fx.src, &[]), "switch b1");
    fs::write(fx.src.join("b1_next.txt"), "next\n").expect("write b1_next");
    assert_cli_success(
        &fx.run_libra(&["add", "b1_next.txt"], &fx.src, &[]),
        "add b1_next",
    );
    assert_cli_success(
        &fx.run_libra(&["commit", "-m", "b1 next", "--no-verify"], &fx.src, &[]),
        "commit b1 next",
    );
    let b1_oid = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/heads/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &fx.run_libra(&["switch", "main"], &fx.src, &[]),
        "switch main",
    );

    let fail_out = fx.run_libra(
        &["push", "--all", "cl"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(fail_out.status.code(), Some(128));
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "cl"], &fx.src, &[]),
        "retry push --all cl",
    );
    assert_cli_success(
        &fx.run_libra(
            &["fetch", "cl", "+refs/heads/b1:refs/remotes/cl/b1"],
            &fx.src,
            &[],
        ),
        "fetch explicit +refspec",
    );
    let tracking = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/remotes/cl/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(tracking, b1_oid);
}

#[test]
fn ps02_git_partial_force_target() {
    let fx = Ps02Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "cl", "../clean2"], &fx.src, &[]),
        "remote add cl",
    );
    assert_cli_success(
        &fx.run_libra(&["remote", "set-branches", "cl", "main"], &fx.src, &[]),
        "remote set-branches cl main",
    );
    assert_cli_success(
        &fx.run_libra(&["push", "cl", "b1"], &fx.src, &[]),
        "push cl b1",
    );
    assert_cli_success(&fx.run_libra(&["switch", "b1"], &fx.src, &[]), "switch b1");
    assert_cli_success(
        &fx.run_libra(
            &["commit", "--amend", "-m", "rewritten b1", "--no-verify"],
            &fx.src,
            &[],
        ),
        "amend b1",
    );
    let b_oid = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/heads/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &fx.run_libra(&["switch", "main"], &fx.src, &[]),
        "switch main",
    );

    let fail_out = fx.run_libra(
        &["push", "--all", "--force", "cl"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(fail_out.status.code(), Some(128));
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "--force", "cl"], &fx.src, &[]),
        "retry push --all --force cl",
    );
    let target_oid = String::from_utf8_lossy(
        &fx.run_git(
            &[
                "--git-dir",
                fx.clean2.to_str().unwrap(),
                "rev-parse",
                "refs/heads/b1",
            ],
            &fx.src,
        )
        .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(target_oid, b_oid);
}

#[test]
fn ps02_git_partial_force_restores_tracking() {
    let fx = Ps02Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "cl", "../clean2"], &fx.src, &[]),
        "remote add cl",
    );
    assert_cli_success(
        &fx.run_libra(&["remote", "set-branches", "cl", "main"], &fx.src, &[]),
        "remote set-branches cl main",
    );
    assert_cli_success(
        &fx.run_libra(&["push", "cl", "b1"], &fx.src, &[]),
        "push cl b1",
    );
    assert_cli_success(&fx.run_libra(&["switch", "b1"], &fx.src, &[]), "switch b1");
    assert_cli_success(
        &fx.run_libra(
            &["commit", "--amend", "-m", "rewritten b1", "--no-verify"],
            &fx.src,
            &[],
        ),
        "amend b1",
    );
    let b_oid = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/heads/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &fx.run_libra(&["switch", "main"], &fx.src, &[]),
        "switch main",
    );

    let fail_out = fx.run_libra(
        &["push", "--all", "--force", "cl"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(fail_out.status.code(), Some(128));
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "--force", "cl"], &fx.src, &[]),
        "retry push --all --force cl",
    );
    assert_cli_success(
        &fx.run_libra(
            &["fetch", "cl", "+refs/heads/b1:refs/remotes/cl/b1"],
            &fx.src,
            &[],
        ),
        "fetch +refspec after force push",
    );
    let tracking = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/remotes/cl/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    assert_eq!(tracking, b_oid);
}

#[test]
fn ps02_git_partial_retry_converges() {
    let fx = Ps02Fixture::new();
    let expected = fx.src_heads_map();
    let fail_out = fx.run_libra(
        &["push", "--all", "../clean"],
        &fx.src,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST", "1"),
        ],
    );
    assert_eq!(fail_out.status.code(), Some(128));
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "../clean"], &fx.src, &[]),
        "retry push --all ../clean",
    );
    assert_eq!(fx.git_refs_map(&fx.clean), expected);
}

// ===========================================================================
// Issue #531 PS-03: `-u` / `--set-upstream` with `--all`/`--branches`
// ===========================================================================

// `DEFER-PS-06` and `DEFER-PS-09` lifted the old refusals on `push -u` without
// repository and `push -u --all <anonymous-target>` — verified in the
// `cfp02_ac3_*` integration tests below.

const PS03_UPSTREAM_TXN_FAIL_MSG: &str = "failed to update local tracking ref: LIBRA_TEST_BRANCH_FAIL_UPSTREAM_WRITE failpoint (branch b2)";

fn ps03_upstream_txn_fail_json() -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-IO-002",
        "category": "io",
        "exit_code": 128,
        "severity": "fatal",
        "message": PS03_UPSTREAM_TXN_FAIL_MSG,
    })
}

fn ps03_upstream_txn_fail_env() -> [(&'static str, &'static str); 2] {
    [
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_FAIL_UPSTREAM_WRITE", "b2"),
    ]
}

fn ps03_branch_config_lines(fx: &Ps02Fixture) -> std::collections::BTreeSet<String> {
    let out = fx.run_libra(&["config", "--list"], &fx.src, &[]);
    assert_cli_success(&out, "config --list");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("branch."))
        .map(ToString::to_string)
        .collect()
}

fn ps03_expected_all_branch_config_lines() -> std::collections::BTreeSet<String> {
    [
        "branch.b1.remote=up",
        "branch.b1.merge=refs/heads/b1",
        "branch.b2.remote=up",
        "branch.b2.merge=refs/heads/b2",
        "branch.main.remote=up",
        "branch.main.merge=refs/heads/main",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__msg() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.first().map(String::as_str),
        Some(format!("fatal: {PS03_UPSTREAM_TXN_FAIL_MSG}").as_str()),
        "stderr={lines:?}"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__code() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(
        lines.get(1).map(String::as_str),
        Some("Error-Code: LBR-IO-002"),
        "stderr={lines:?}"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__exit() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={:?}",
        ps01_stderr_lines(&out)
    );
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__stdout() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    assert!(out.stdout.is_empty(), "stdout={:?}", out.stdout);
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__state() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let before = fx.run_libra(&["config", "--list"], &fx.src, &[]);
    assert_cli_success(&before, "config --list before");
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    assert_eq!(out.status.code(), Some(128));
    let after = fx.run_libra(&["config", "--list"], &fx.src, &[]);
    assert_cli_success(&after, "config --list after");
    assert_eq!(
        before.stdout, after.stdout,
        "failed upstream transaction must roll back all branch upstream keys"
    );
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__json() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["--json", "push", "-u", "--all"], &fx.src, &env);
    let val: serde_json::Value = serde_json::from_slice(&out.stderr).expect("valid json stderr");
    assert_eq!(val, ps03_upstream_txn_fail_json());
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__machine_lines() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["--machine", "push", "-u", "--all"], &fx.src, &env);
    let lines = ps01_stderr_lines(&out);
    assert_eq!(lines.len(), 1, "machine stderr must be 1 line: {lines:?}");
}

#[test]
#[allow(non_snake_case)]
fn ps03_upstream_txn_fails__machine_json() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let out = fx.run_libra(&["--machine", "push", "-u", "--all"], &fx.src, &env);
    let lines = ps01_stderr_lines(&out);
    let val: serde_json::Value = serde_json::from_str(&lines[0]).expect("valid machine json");
    assert_eq!(val, ps03_upstream_txn_fail_json());
}

#[test]
fn ps03_all_bare_anonymous_sets_upstreams_atomically() {
    let fx = Ps02Fixture::new();
    let bare_dst = fx.src.join("dst");
    assert!(
        fx.run_git(&["init", "--bare", bare_dst.to_str().unwrap()], &fx.src)
            .status
            .success()
    );
    let out = fx.run_libra(&["push", "-u", "--all", "dst"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --all dst (anonymous bare name)");
    let cfg = ps03_branch_config_lines(&fx);
    for branch in ["b1", "b2", "main"] {
        assert!(
            cfg.contains(&format!("branch.{branch}.remote=dst")),
            "missing branch.{branch}.remote=dst in {cfg:?}"
        );
        assert!(
            cfg.contains(&format!("branch.{branch}.merge=refs/heads/{branch}")),
            "missing branch.{branch}.merge in {cfg:?}"
        );
    }
    let tracking_rows: Vec<Ps01RefRow> = ps01_read_reference_rows(&fx.src)
        .into_iter()
        .filter(|row| row.kind == "Branch" && row.remote.is_some())
        .collect();
    assert!(
        tracking_rows.is_empty(),
        "anonymous push -u --all must not create synthetic refs/remotes rows: {tracking_rows:?}"
    );
}

#[test]
fn ps03_all_upstream_config() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --all");
    assert_eq!(
        ps03_branch_config_lines(&fx),
        ps03_expected_all_branch_config_lines()
    );
}

#[test]
fn ps03_all_upstream_lines() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --all");
    let branch_lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("branch '"))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        branch_lines,
        vec![
            "branch 'b1' set up to track 'up/b1'",
            "branch 'b2' set up to track 'up/b2'",
            "branch 'main' set up to track 'up/main'",
        ]
    );
}

#[test]
fn ps03_branches_same_config() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["push", "-u", "--branches"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --branches");
    assert_eq!(
        ps03_branch_config_lines(&fx),
        ps03_expected_all_branch_config_lines()
    );
}

#[test]
fn ps03_up_to_date_upstream_lines() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "up"], &fx.src, &[]),
        "initial push --all up",
    );
    let out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &[]);
    assert_cli_success(&out, "up-to-date push -u --all");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "Everything up-to-date",
            "branch 'b1' set up to track 'up/b1'",
            "branch 'b2' set up to track 'up/b2'",
            "branch 'main' set up to track 'up/main'",
        ]
    );
}

#[test]
fn ps03_quiet_no_upstream_lines() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["push", "-q", "-u", "--all"], &fx.src, &[]);
    assert_cli_success(&out, "push -q -u --all");
    assert!(
        out.stdout.is_empty(),
        "quiet push -u --all must emit 0 bytes to stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn ps03_up_to_date_json_upstreams_set() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "up"], &fx.src, &[]),
        "initial push --all up",
    );
    let out = fx.run_libra(&["--json", "push", "-u", "--all", "up"], &fx.src, &[]);
    assert_cli_success(&out, "--json push -u --all up (up-to-date)");
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(
        parsed["data"]["upstreams_set"],
        serde_json::json!([
            {"branch": "b1", "upstream": "up/b1"},
            {"branch": "b2", "upstream": "up/b2"},
            {"branch": "main", "upstream": "up/main"},
        ])
    );
}

#[test]
fn ps03_single_up_to_date_renamed_line() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    assert_cli_success(
        &fx.run_libra(&["push", "up", "main:published"], &fx.src, &[]),
        "initial push up main:published",
    );
    let out = fx.run_libra(&["push", "-u", "up", "main:published"], &fx.src, &[]);
    assert_cli_success(&out, "up-to-date push -u up main:published");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            "Everything up-to-date",
            "branch 'main' set up to track 'up/published'",
        ]
    );
}

#[test]
fn ps03_up_to_date_still_sets() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    assert_cli_success(
        &fx.run_libra(&["push", "-u", "--all", "up"], &fx.src, &[]),
        "initial push -u --all up",
    );
    assert_cli_success(
        &fx.run_libra(&["config", "--remove-section", "branch.b1"], &fx.src, &[]),
        "remove branch.b1 section",
    );
    let out = fx.run_libra(&["push", "-u", "--all", "up"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --all up after remove-section");
    let cfg = fx.run_libra(&["config", "--list"], &fx.src, &[]);
    assert_cli_success(&cfg, "config --list");
    let stdout = String::from_utf8_lossy(&cfg.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "branch.b1.merge=refs/heads/b1"),
        "expected branch.b1.merge=refs/heads/b1 in config --list, got:\n{stdout}"
    );
}

#[test]
fn ps03_dry_run_writes_nothing() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    // Seed sentinel ref in ../up.git so target is non-empty.
    let seed = TempDir::new().expect("seed sentinel for up.git");
    assert!(
        fx.run_git(&["init", "-b", "sentinel"], seed.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["config", "user.name", "Seed"], seed.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["config", "user.email", "seed@example.com"], seed.path())
            .status
            .success()
    );
    fs::write(seed.path().join("sentinel.txt"), "sentinel\n").expect("write sentinel");
    assert!(
        fx.run_git(&["add", "sentinel.txt"], seed.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["commit", "-m", "sentinel"], seed.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(
            &["push", fx.up_git.to_str().unwrap(), "sentinel"],
            seed.path()
        )
        .status
        .success()
    );

    // Pre-populate upstream values that a real push would overwrite.
    assert_cli_success(
        &fx.run_libra(
            &["config", "branch.main.merge", "refs/heads/other"],
            &fx.src,
            &[],
        ),
        "preset branch.main.merge",
    );
    assert_cli_success(
        &fx.run_libra(&["config", "branch.b1.remote", "up"], &fx.src, &[]),
        "preset branch.b1.remote",
    );
    assert_cli_success(
        &fx.run_libra(&["config", "branch.b1.merge", "refs/heads/x"], &fx.src, &[]),
        "preset branch.b1.merge",
    );

    let before = fx.snapshot(&[fx.up_git.as_path()]);
    let out = fx.run_libra(&["push", "-u", "--all", "--dry-run", "up"], &fx.src, &[]);
    assert_cli_success(&out, "push -u --all --dry-run up");
    let after = fx.snapshot(&[fx.up_git.as_path()]);
    assert_eq!(before, after, "dry-run push -u --all must write nothing");
}

#[test]
fn ps03_json_upstreams_set() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["--json", "push", "-u", "--all", "up"], &fx.src, &[]);
    assert_cli_success(&out, "--json push -u --all up");
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(
        parsed["data"]["upstreams_set"],
        serde_json::json!([
            {"branch": "b1", "upstream": "up/b1"},
            {"branch": "b2", "upstream": "up/b2"},
            {"branch": "main", "upstream": "up/main"},
        ])
    );
}

#[test]
fn ps03_json_upstream_set_null() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["--json", "push", "-u", "--all", "up"], &fx.src, &[]);
    assert_cli_success(&out, "--json push -u --all up");
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert!(
        parsed["data"]["upstream_set"].is_null(),
        "multi-branch push -u --all must set upstream_set to null, got: {}",
        parsed["data"]["upstream_set"]
    );
}

#[test]
fn ps03_single_json_upstreams_set() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let out = fx.run_libra(&["--json", "push", "-u", "up", "main"], &fx.src, &[]);
    assert_cli_success(&out, "--json push -u up main");
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(
        parsed["data"]["upstreams_set"],
        serde_json::json!([
            {"branch": "main", "upstream": "up/main"},
        ])
    );
}

#[test]
fn ps03_non_ff_writes_no_upstream() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    assert_cli_success(
        &fx.run_libra(&["push", "--all", "up"], &fx.src, &[]),
        "initial push --all up",
    );
    // Advance b1 in ../up.git via temp Git clone, then diverge b1 locally.
    let work = TempDir::new().expect("up clone");
    assert!(
        fx.run_git(
            &[
                "clone",
                fx.up_git.to_str().unwrap(),
                work.path().to_str().unwrap(),
            ],
            &fx.src,
        )
        .status
        .success()
    );
    assert!(
        fx.run_git(&["config", "user.name", "Remote"], work.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["config", "user.email", "remote@example.com"], work.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["checkout", "b1"], work.path())
            .status
            .success()
    );
    fs::write(work.path().join("remote_b1.txt"), "remote\n").expect("write remote_b1");
    assert!(
        fx.run_git(&["add", "remote_b1.txt"], work.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["commit", "-m", "remote b1"], work.path())
            .status
            .success()
    );
    assert!(
        fx.run_git(&["push", "origin", "b1"], work.path())
            .status
            .success()
    );

    assert_cli_success(&fx.run_libra(&["switch", "b1"], &fx.src, &[]), "switch b1");
    fs::write(fx.src.join("local_b1.txt"), "local\n").expect("write local_b1");
    assert_cli_success(
        &fx.run_libra(&["add", "local_b1.txt"], &fx.src, &[]),
        "add local_b1",
    );
    assert_cli_success(
        &fx.run_libra(&["commit", "-m", "local b1", "--no-verify"], &fx.src, &[]),
        "commit local b1",
    );
    assert_cli_success(
        &fx.run_libra(&["switch", "main"], &fx.src, &[]),
        "switch main",
    );

    let fail_out = fx.run_libra(&["push", "-u", "--all", "up"], &fx.src, &[]);
    assert!(!fail_out.status.success(), "non-ff push -u --all must fail");

    let cfg = fx.run_libra(&["config", "--list"], &fx.src, &[]);
    assert_cli_success(&cfg, "config --list");
    let b_lines: Vec<String> = String::from_utf8_lossy(&cfg.stdout)
        .lines()
        .filter(|line| line.starts_with("branch.b"))
        .map(ToString::to_string)
        .collect();
    assert!(
        b_lines.is_empty(),
        "failed non-ff push -u --all must not write any branch.b* upstream keys, got: {b_lines:?}"
    );
}

#[test]
fn ps03_upstream_txn_retry_converges() {
    let fx = Ps02Fixture::new();
    fx.setup_up();
    let env = ps03_upstream_txn_fail_env();
    let fail_out = fx.run_libra(&["push", "-u", "--all"], &fx.src, &env);
    assert_eq!(fail_out.status.code(), Some(128));
    let retry = fx.run_libra(&["push", "-u", "--all"], &fx.src, &[]);
    assert_cli_success(&retry, "retry push -u --all after txn failure");
    assert_eq!(
        ps03_branch_config_lines(&fx),
        ps03_expected_all_branch_config_lines()
    );
}

// ---------------------------------------------------------------------------
// PS-04: Git-syntax `push --progress` & `Writing objects` line (ADR-PS-04)
// ---------------------------------------------------------------------------

struct Ps04Fixture {
    _root: TempDir,
    home: std::path::PathBuf,
    src: std::path::PathBuf,
    d: std::path::PathBuf,
}

impl Ps04Fixture {
    fn new() -> Self {
        let root = TempDir::new().expect("ps04 tempdir");
        let home = root.path().join(".isolated-home");
        fs::create_dir_all(home.join(".config")).expect("create isolated home");

        let src = root.path().join("src");
        let d = root.path().join("d");
        fs::create_dir_all(&src).expect("create src");

        let fx = Self {
            _root: root,
            home,
            src,
            d,
        };

        assert_cli_success(
            &fx.run_libra(&["init", "--vault=false"], &fx.src),
            "init ps04 src",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.name", "Test User"], &fx.src),
            "config name",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "user.email", "test@example.com"], &fx.src),
            "config email",
        );
        fs::write(fx.src.join("a"), "one\n").expect("write a");
        assert_cli_success(&fx.run_libra(&["add", "a"], &fx.src), "add a");
        assert_cli_success(
            &fx.run_libra(&["commit", "-m", "one", "--no-verify"], &fx.src),
            "commit one",
        );

        let init_bare = fx.run_git(&["init", "--bare", fx.d.to_str().unwrap()], fx._root.path());
        assert!(
            init_bare.status.success(),
            "git init --bare d failed: {}",
            String::from_utf8_lossy(&init_bare.stderr)
        );

        fx
    }

    fn run_libra(&self, args: &[&str], cwd: &std::path::Path) -> std::process::Output {
        let global_db = self.home.join("global.db");
        let system_db = self.home.join("system.db");
        let xdg = self.home.join(".config");
        crate::command::run_libra_command_with_env(
            args,
            cwd,
            &[
                ("HOME", self.home.to_str().unwrap()),
                ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
                ("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap()),
                ("LIBRA_CONFIG_SYSTEM_DB", system_db.to_str().unwrap()),
            ],
        )
    }

    fn run_git(&self, args: &[&str], cwd: &std::path::Path) -> std::process::Output {
        let xdg = self.home.join(".config");
        std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn git")
    }
}

const PS04_EXPECTED_LINE: &str = "Writing objects: 100% (3/3), done.";

fn ps04_assert_exact_one_writing_line(out: &std::process::Output, context: &str) {
    assert_cli_success(out, context);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches: Vec<&str> = stderr
        .lines()
        .filter(|line| *line == PS04_EXPECTED_LINE)
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "{context}: expected exactly one line equal to `{PS04_EXPECTED_LINE}` in stderr, got:\n{stderr}"
    );
}

#[test]
fn ps04_progress_forces_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["push", "--progress", "../d", "main"], &fx.src);
    ps04_assert_exact_one_writing_line(&out, "ps04_progress_forces_line");
}

#[test]
fn ps04_no_progress_last_wins() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &["push", "--progress", "--no-progress", "../d", "main"],
        &fx.src,
    );
    assert_cli_success(&out, "ps04_no_progress_last_wins");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Writing objects"),
        "stderr must not contain Writing objects: {stderr}"
    );
}

#[test]
fn ps04_progress_last_wins() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &["push", "--no-progress", "--progress", "../d", "main"],
        &fx.src,
    );
    ps04_assert_exact_one_writing_line(&out, "ps04_progress_last_wins");
}

#[test]
fn ps04_quiet_keeps_forced_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["push", "-q", "--progress", "../d", "main"], &fx.src);
    ps04_assert_exact_one_writing_line(&out, "ps04_quiet_keeps_forced_line");
}

#[test]
fn ps04_json_output_no_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["--json", "push", "--progress", "../d", "main"], &fx.src);
    assert_cli_success(&out, "ps04_json_output_no_line");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Writing objects"),
        "json mode stderr must not contain Writing objects: {stderr}"
    );
}

#[test]
fn ps04_ndjson_mode_events() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &["--progress=json", "push", "--progress", "../d", "main"],
        &fx.src,
    );
    assert_cli_success(&out, "ps04_ndjson_mode_events");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let mut done_tasks = Vec::new();
    for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
        let obj: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|err| {
            panic!("non-JSON stderr line under --progress=json: {line:?} ({err})")
        });
        assert!(obj.is_object(), "expected JSON object line, got: {obj}");
        if obj.get("event").and_then(|v| v.as_str()) == Some("progress_done") {
            let task = obj
                .get("task")
                .and_then(|v| v.as_str())
                .expect("progress_done must have string task")
                .to_string();
            done_tasks.push(task);
        }
    }
    assert_eq!(done_tasks, vec!["Compressing objects", "Writing objects"]);
}

#[test]
fn ps04_auto_no_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["push", "../d", "main"], &fx.src);
    assert_cli_success(&out, "ps04_auto_no_line");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Writing objects"),
        "auto mode on piped stderr must not contain Writing objects: {stderr}"
    );
}

#[test]
fn ps04_global_mode_word_kept() {
    let fx = Ps04Fixture::new();
    let src_main = fx.run_libra(&["rev-parse", "main"], &fx.src);
    assert_cli_success(&src_main, "rev-parse main");
    let expected_oid = String::from_utf8_lossy(&src_main.stdout).trim().to_string();

    let out = fx.run_libra(&["push", "--progress", "none", "../d", "main"], &fx.src);
    assert_cli_success(&out, "ps04_global_mode_word_kept");

    let dst_main = fx.run_git(
        &[
            &format!("--git-dir={}", fx.d.display()),
            "rev-parse",
            "refs/heads/main",
        ],
        &fx.src,
    );
    assert!(
        dst_main.status.success(),
        "git rev-parse refs/heads/main failed: {}",
        String::from_utf8_lossy(&dst_main.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&dst_main.stdout).trim(),
        expected_oid
    );
}

#[test]
fn ps04_forced_with_mode_word_remote() {
    let fx = Ps04Fixture::new();
    assert_cli_success(
        &fx.run_libra(&["remote", "add", "text", "../d"], &fx.src),
        "remote add text ../d",
    );
    let out = fx.run_libra(&["push", "--progress", "--", "text", "main"], &fx.src);
    ps04_assert_exact_one_writing_line(&out, "ps04_forced_with_mode_word_remote");
}

#[test]
fn ps04_after_valued_global_option() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &[
            "--max-connections",
            "1",
            "push",
            "--progress",
            "../d",
            "main",
        ],
        &fx.src,
    );
    ps04_assert_exact_one_writing_line(&out, "ps04_after_valued_global_option");
}

#[test]
fn ps04_after_bare_color() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["--color", "push", "--progress", "../d", "main"], &fx.src);
    ps04_assert_exact_one_writing_line(&out, "ps04_after_bare_color");
}

#[test]
fn ps04_thin_forced_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(&["push", "--thin", "--progress", "../d", "main"], &fx.src);
    ps04_assert_exact_one_writing_line(&out, "ps04_thin_forced_line");
}

#[test]
fn ps04_thin_no_progress_no_line() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &[
            "push",
            "--thin",
            "--progress",
            "--no-progress",
            "../d",
            "main",
        ],
        &fx.src,
    );
    assert_cli_success(&out, "ps04_thin_no_progress_no_line");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Writing objects"),
        "thin with --no-progress must not contain Writing objects: {stderr}"
    );
}

#[test]
fn ps04_repeated_progress() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &["push", "--progress", "--progress", "../d", "main"],
        &fx.src,
    );
    ps04_assert_exact_one_writing_line(&out, "ps04_repeated_progress");
}

#[test]
fn ps04_repeated_no_progress() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &["push", "--no-progress", "--no-progress", "../d", "main"],
        &fx.src,
    );
    assert_cli_success(&out, "ps04_repeated_no_progress");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Writing objects"),
        "repeated --no-progress must not contain Writing objects: {stderr}"
    );
}

#[test]
fn ps04_mixed_sequence() {
    let fx = Ps04Fixture::new();
    let out = fx.run_libra(
        &[
            "push",
            "--progress",
            "--no-progress",
            "--progress",
            "../d",
            "main",
        ],
        &fx.src,
    );
    ps04_assert_exact_one_writing_line(&out, "ps04_mixed_sequence");
}

// ---------------------------------------------------------------------------
// Issue #1048 I1048-02: `ext::` push rejection contract
// ---------------------------------------------------------------------------

#[test]
fn push_issue1048_push_denied_exit_129() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["push", "extr", "main"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn push_issue1048_push_denied_cli002() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["push", "extr", "main"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002") && stderr.contains("transport 'ext' not allowed"),
        "expected LBR-CLI-002 and transport 'ext' not allowed, got stderr: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Issue #1048 I1048-10: `ext::` push denied no-child and JSON error_code parity
// ---------------------------------------------------------------------------

fn i1048_push_make_marker_stub(dir: &std::path::Path) -> (String, std::path::PathBuf) {
    let marker = dir.join("push-child-spawned.marker");
    #[cfg(unix)]
    let stub = {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("ext-push-stub.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho spawned > \"{}\"\n", marker.display()),
        )
        .expect("write ext push stub script");
        let mut perms = std::fs::metadata(&script).expect("stat stub").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod stub");
        script
    };
    #[cfg(not(unix))]
    let stub = {
        let script = dir.join("ext-push-stub.cmd");
        std::fs::write(
            &script,
            format!("@echo spawned > \"{}\"\r\n", marker.display()),
        )
        .expect("write ext push stub script");
        script
    };
    (format!("ext::{} %s", stub.display()), marker)
}

#[test]
fn push_issue1048_push_denied_no_child() {
    let repo = create_committed_repo_via_cli();
    let stub_dir = tempfile::tempdir().expect("stub dir");
    let (ext_url, marker) = i1048_push_make_marker_stub(stub_dir.path());
    assert_cli_success(
        &run_libra_command(&["remote", "add", "extr", &ext_url], repo.path()),
        "remote add extr",
    );
    let out = run_libra_command(&["push", "extr", "main"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !marker.exists(),
        "denied ext:: push must not spawn child process"
    );
}

#[test]
fn push_issue1048_push_denied_json() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["--json", "push", "extr", "main"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let values: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(&out.stderr)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| {
            panic!(
                "expected valid JSON error stream on stderr ({err}): {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    let err_obj = values
        .iter()
        .rev()
        .find(|v| v.get("ok") == Some(&serde_json::Value::Bool(false)))
        .unwrap_or_else(|| {
            panic!(
                "expected JSON error envelope with ok=false on stderr, got: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
    assert_eq!(
        err_obj["error_code"], "LBR-CLI-002",
        "expected LBR-CLI-002 in push --json envelope, got: {err_obj}"
    );
}

// ---------------------------------------------------------------------------
// Issue #1048 I1048-16 / I1048-18 / I1048-19: receive-pack capability
// negotiation, independent batch ref updates, and read-only EOF after
// advertisement
// ---------------------------------------------------------------------------

fn i1048_run_receive_pack(
    cwd: &std::path::Path,
    args: &[&str],
    stdin_bytes: &[u8],
) -> std::process::Output {
    use std::io::Write;
    let home = cwd.join(".libra-i1048-rp-home");
    std::fs::create_dir_all(&home).expect("create isolated home");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    command.args(args).current_dir(cwd).env_clear();
    super::apply_windows_runtime_env(&mut command);
    let mut child = command
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join("global-config.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", home.join("system-config.db"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn libra receive-pack");
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(stdin_bytes)
            .expect("write receive-pack stdin");
    }
    child.wait_with_output().expect("wait for receive-pack")
}

fn i1048_decode_pkt_sections(raw: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let mut buf = bytes::Bytes::copy_from_slice(raw);
    let mut sections = Vec::new();
    let mut current = Vec::new();
    while !buf.is_empty() {
        let (len, payload) =
            libra::git_protocol::read_pkt_line(&mut buf).expect("valid pkt-line framing");
        if len == 0 {
            sections.push(std::mem::take(&mut current));
        } else {
            current.push(payload.to_vec());
        }
    }
    if !current.is_empty() {
        sections.push(current);
    }
    sections
}

fn i1048_build_receive_pack_request(
    commands: &[(&str, &str, &str)],
    caps: &str,
    pack: &[u8],
) -> Vec<u8> {
    let mut req = bytes::BytesMut::new();
    for (idx, (old, new, refname)) in commands.iter().enumerate() {
        if idx == 0 {
            libra::git_protocol::add_pkt_line_string(
                &mut req,
                format!("{old} {new} {refname}\0{caps}\n"),
            );
        } else {
            libra::git_protocol::add_pkt_line_string(&mut req, format!("{old} {new} {refname}\n"));
        }
    }
    req.extend_from_slice(b"0000");
    req.extend_from_slice(pack);
    req.to_vec()
}

fn i1048_build_pack_for_commits(source_repo: &std::path::Path, oids: &[&str]) -> Vec<u8> {
    let rev_list = run_libra_command(&["rev-list", "--objects", oids[0]], source_repo);
    assert_cli_success(&rev_list, "rev-list --objects");
    let mut object_input = String::from_utf8_lossy(&rev_list.stdout).into_owned();
    for oid in oids {
        if !object_input.contains(oid) {
            object_input.push_str(oid);
            object_input.push('\n');
        }
    }
    let packed = i1048_run_receive_pack(
        source_repo,
        &["pack-objects", "--stdout"],
        object_input.as_bytes(),
    );
    assert_cli_success(&packed, "pack-objects --stdout");
    packed.stdout
}

fn i1048_make_second_commit(repo: &std::path::Path, filename: &str, content: &str) -> String {
    std::fs::write(repo.join(filename), content).expect("write commit payload");
    assert_cli_success(&run_libra_command(&["add", filename], repo), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", filename], repo),
        "commit file",
    );
    String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string()
}

fn i1048_extract_advertised_caps(adv_section: &[Vec<u8>]) -> Vec<String> {
    let first = adv_section
        .first()
        .expect("advertisement must contain at least one pkt-line");
    let nul = first
        .iter()
        .position(|&b| b == 0)
        .expect("first advertisement pkt-line must carry NUL-delimited capabilities");
    let cap_str =
        std::str::from_utf8(&first[nul + 1..]).expect("advertised capabilities must be UTF-8");
    cap_str
        .trim_end_matches(['\r', '\n'])
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect()
}

#[test]
fn receive_pack_advertisement_omits_atomic() {
    // 1. Empty repository (exercises default storage backend: SQLite or Redb).
    let empty_target = tempfile::tempdir().expect("create empty target");
    init_repo_via_cli(empty_target.path());
    let out_empty = i1048_run_receive_pack(
        empty_target.path(),
        &["receive-pack", empty_target.path().to_str().unwrap()],
        b"",
    );
    assert_cli_success(&out_empty, "receive-pack advertisement on empty repo");
    let sections_empty = i1048_decode_pkt_sections(&out_empty.stdout);
    assert!(
        !sections_empty.is_empty(),
        "expected advertisement pkt-line section"
    );
    let caps_empty = i1048_extract_advertised_caps(&sections_empty[0]);
    assert!(
        caps_empty.iter().any(|c| c == "report-status"),
        "expected report-status in capabilities: {caps_empty:?}"
    );
    assert!(
        !caps_empty.iter().any(|c| c == "atomic"),
        "receive-pack must NOT advertise 'atomic': {caps_empty:?}"
    );

    // 2. Populated repository (default namespace).
    let populated = create_committed_repo_via_cli();
    let out_pop = i1048_run_receive_pack(
        populated.path(),
        &["receive-pack", populated.path().to_str().unwrap()],
        b"",
    );
    assert_cli_success(&out_pop, "receive-pack advertisement on populated repo");
    let sections_pop = i1048_decode_pkt_sections(&out_pop.stdout);
    let caps_pop = i1048_extract_advertised_caps(&sections_pop[0]);
    assert!(
        !caps_pop.iter().any(|c| c == "atomic"),
        "populated receive-pack must NOT advertise 'atomic': {caps_pop:?}"
    );

    // 3. Namespaced SQLite repository.
    #[cfg(feature = "storage-sqlite")]
    {
        let ns_target = create_committed_sqlite_repo_via_cli();
        let out_ns = i1048_run_receive_pack(
            ns_target.path(),
            &[
                "--namespace=team/app",
                "receive-pack",
                ns_target.path().to_str().unwrap(),
            ],
            b"",
        );
        assert_cli_success(&out_ns, "receive-pack advertisement with --namespace");
        let sections_ns = i1048_decode_pkt_sections(&out_ns.stdout);
        let caps_ns = i1048_extract_advertised_caps(&sections_ns[0]);
        assert!(
            !caps_ns.iter().any(|c| c == "atomic"),
            "namespaced receive-pack must NOT advertise 'atomic': {caps_ns:?}"
        );
    }
}

#[test]
fn receive_pack_rejects_unadvertised_capability() {
    let src = create_committed_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let oid2 = i1048_make_second_commit(src.path(), "cap-test.txt", "capability payload\n");
    let pack1 = i1048_build_pack_for_commits(src.path(), &[&oid1]);
    let pack2 = i1048_build_pack_for_commits(src.path(), &[&oid2, &oid1]);
    let zero = "0".repeat(40);

    // Target repo seeded with refs/heads/topic = oid1.
    let target = tempfile::tempdir().expect("create target");
    init_repo_via_cli(target.path());
    let seed_req = i1048_build_receive_pack_request(
        &[(&zero, &oid1, "refs/heads/topic")],
        "report-status",
        &pack1,
    );
    let seed_out = i1048_run_receive_pack(
        target.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &seed_req,
    );
    assert_cli_success(&seed_out, "seed target ref");
    let refs_before = run_libra_command(&["show-ref"], target.path());
    assert_cli_success(&refs_before, "show-ref before unadvertised cap");

    // Client requests unadvertised `atomic` alongside `report-status`.
    for unadvertised in ["report-status atomic", "report-status push-options"] {
        let req = i1048_build_receive_pack_request(
            &[
                (&oid1, &oid2, "refs/heads/topic"),
                (&zero, &oid2, "refs/heads/created"),
            ],
            unadvertised,
            &pack2,
        );
        let out = i1048_run_receive_pack(
            target.path(),
            &["receive-pack", target.path().to_str().unwrap()],
            &req,
        );
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for unadvertised capabilities '{unadvertised}', stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unadvertised capability"),
            "expected unadvertised capability error for '{unadvertised}', got stderr: {stderr}"
        );

        let refs_after = run_libra_command(&["show-ref"], target.path());
        assert_cli_success(&refs_after, "show-ref after rejected cap");
        assert_eq!(
            refs_after.stdout, refs_before.stdout,
            "rejecting unadvertised capability '{unadvertised}' must leave every ref unchanged"
        );
    }
}

#[tokio::test]
async fn receive_pack_independent_ref_updates() {
    // 1. Default namespace on active backend (SQLite or Redb):
    //    first ref has stale old OID, second & third refs have valid old OIDs.
    let src = create_committed_repo_via_cli();
    let oid1 =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], src.path()).stdout)
            .trim()
            .to_string();
    let oid2 = i1048_make_second_commit(src.path(), "indep.txt", "independent batch payload\n");
    let pack1 = i1048_build_pack_for_commits(src.path(), &[&oid1]);
    let pack2 = i1048_build_pack_for_commits(src.path(), &[&oid2, &oid1]);
    let zero = "0".repeat(40);
    let bogus_old = "a".repeat(40);

    let target = tempfile::tempdir().expect("create target");
    init_repo_via_cli(target.path());
    let seed_req = i1048_build_receive_pack_request(
        &[
            (&zero, &oid1, "refs/heads/stale"),
            (&zero, &oid1, "refs/heads/fresh"),
        ],
        "report-status",
        &pack1,
    );
    let seed_out = i1048_run_receive_pack(
        target.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &seed_req,
    );
    assert_cli_success(&seed_out, "seed stale and fresh refs");

    let batch_req = i1048_build_receive_pack_request(
        &[
            (&bogus_old, &oid2, "refs/heads/stale"),
            (&oid1, &oid2, "refs/heads/fresh"),
            (&zero, &oid2, "refs/heads/created"),
        ],
        "report-status",
        &pack2,
    );
    let batch_out = i1048_run_receive_pack(
        target.path(),
        &["receive-pack", target.path().to_str().unwrap()],
        &batch_req,
    );
    assert_cli_success(&batch_out, "receive-pack mixed batch");

    let sections = i1048_decode_pkt_sections(&batch_out.stdout);
    assert!(
        sections.len() >= 2,
        "expected advertisement and report-status sections, got {}",
        sections.len()
    );
    let status_lines: Vec<String> = sections[1]
        .iter()
        .map(|b| String::from_utf8_lossy(b).trim_end().to_string())
        .collect();
    assert_eq!(status_lines[0], "unpack ok");
    assert!(
        status_lines
            .iter()
            .any(|l| l.starts_with("ng refs/heads/stale ")),
        "expected ng for stale ref: {status_lines:?}"
    );
    assert!(
        status_lines.iter().any(|l| l == "ok refs/heads/fresh"),
        "expected ok for fresh ref: {status_lines:?}"
    );
    assert!(
        status_lines.iter().any(|l| l == "ok refs/heads/created"),
        "expected ok for created ref: {status_lines:?}"
    );

    let show_ref = run_libra_command(&["show-ref"], target.path());
    assert_cli_success(&show_ref, "show-ref after mixed batch");
    let show_text = String::from_utf8_lossy(&show_ref.stdout);
    assert!(
        show_text.contains(&format!("{oid1} refs/heads/stale")),
        "stale ref must keep old OID {oid1}, got:\n{show_text}"
    );
    assert!(
        show_text.contains(&format!("{oid2} refs/heads/fresh")),
        "fresh ref must advance to {oid2}, got:\n{show_text}"
    );
    assert!(
        show_text.contains(&format!("{oid2} refs/heads/created")),
        "created ref must be written at {oid2}, got:\n{show_text}"
    );

    // 2. Namespaced SQLite repository (reverse order: valid ref first, stale ref second).
    #[cfg(feature = "storage-sqlite")]
    {
        let ns_target = tempfile::tempdir().expect("create namespaced sqlite target");
        init_sqlite_repo_via_cli(ns_target.path());
        let ns_seed = i1048_build_receive_pack_request(
            &[
                (&zero, &oid1, "refs/heads/fresh"),
                (&zero, &oid1, "refs/heads/stale"),
            ],
            "report-status",
            &pack1,
        );
        let ns_seed_out = i1048_run_receive_pack(
            ns_target.path(),
            &[
                "--namespace=batch",
                "receive-pack",
                ns_target.path().to_str().unwrap(),
            ],
            &ns_seed,
        );
        assert_cli_success(&ns_seed_out, "seed namespaced refs");

        let ns_batch = i1048_build_receive_pack_request(
            &[
                (&oid1, &oid2, "refs/heads/fresh"),
                (&bogus_old, &oid2, "refs/heads/stale"),
            ],
            "report-status",
            &pack2,
        );
        let ns_batch_out = i1048_run_receive_pack(
            ns_target.path(),
            &[
                "--namespace=batch",
                "receive-pack",
                ns_target.path().to_str().unwrap(),
            ],
            &ns_batch,
        );
        assert_cli_success(&ns_batch_out, "namespaced receive-pack mixed batch");

        let conn = libra::internal::db::get_db_conn_instance_for_path(
            &ns_target.path().join(".libra/libra.db"),
        )
        .await
        .expect("open namespaced sqlite db");
        let ns = libra::internal::protocol::namespace::parse_namespace("batch")
            .expect("parse namespace")
            .expect("non-empty namespace");
        let fresh_val = libra::internal::protocol::namespace::get_namespace_ref_with_conn(
            &conn,
            &ns,
            "refs/heads/fresh",
        )
        .await
        .expect("read namespaced fresh ref");
        let stale_val = libra::internal::protocol::namespace::get_namespace_ref_with_conn(
            &conn,
            &ns,
            "refs/heads/stale",
        )
        .await
        .expect("read namespaced stale ref");
        assert_eq!(fresh_val.as_deref(), Some(oid2.as_str()));
        assert_eq!(stale_val.as_deref(), Some(oid1.as_str()));
    }
}

#[tokio::test]
async fn receive_pack_advertisement_eof_is_read_only() {
    // 1. Populated default-namespace repo (active backend: SQLite or Redb).
    let repo = create_committed_repo_via_cli();
    let refs_before = run_libra_command(&["show-ref"], repo.path());
    assert_cli_success(&refs_before, "show-ref before EOF");

    let out = i1048_run_receive_pack(
        repo.path(),
        &["receive-pack", repo.path().to_str().unwrap()],
        b"",
    );
    assert_cli_success(&out, "receive-pack immediate EOF after advertisement");
    let sections = i1048_decode_pkt_sections(&out.stdout);
    assert_eq!(
        sections.len(),
        1,
        "EOF after advertisement must emit only the advertisement section"
    );

    let refs_after = run_libra_command(&["show-ref"], repo.path());
    assert_cli_success(&refs_after, "show-ref after EOF");
    assert_eq!(
        refs_after.stdout, refs_before.stdout,
        "EOF after advertisement must write zero refs"
    );

    // 2. Empty repo: EOF after advertisement creates zero refs.
    let empty = tempfile::tempdir().expect("create empty repo");
    init_repo_via_cli(empty.path());
    let out_empty = i1048_run_receive_pack(
        empty.path(),
        &["receive-pack", empty.path().to_str().unwrap()],
        b"",
    );
    assert_cli_success(&out_empty, "receive-pack EOF on empty repo");
    let show_empty = run_libra_command(&["show-ref"], empty.path());
    assert!(
        show_empty.stdout.is_empty(),
        "empty repo must remain with zero refs after EOF, got: {}",
        String::from_utf8_lossy(&show_empty.stdout)
    );

    // 3. Namespaced SQLite repo: EOF after advertisement writes zero namespace refs.
    #[cfg(feature = "storage-sqlite")]
    {
        let ns_repo = tempfile::tempdir().expect("create ns sqlite repo");
        init_sqlite_repo_via_cli(ns_repo.path());
        let out_ns = i1048_run_receive_pack(
            ns_repo.path(),
            &[
                "--namespace=ro",
                "receive-pack",
                ns_repo.path().to_str().unwrap(),
            ],
            b"",
        );
        assert_cli_success(&out_ns, "namespaced receive-pack EOF");
        let conn = libra::internal::db::get_db_conn_instance_for_path(
            &ns_repo.path().join(".libra/libra.db"),
        )
        .await
        .expect("open ns sqlite db");
        let ns = libra::internal::protocol::namespace::parse_namespace("ro")
            .expect("parse namespace")
            .expect("non-empty namespace");
        let ns_refs =
            libra::internal::protocol::namespace::list_namespace_refs_for_with_conn(&conn, &ns)
                .await
                .expect("list namespace refs");
        assert!(
            ns_refs.is_empty(),
            "namespaced EOF after advertisement must write zero refs: {ns_refs:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// CFP-03, CFP-04, CFP-20: push defaults, HEAD/tag/+refspecs, --signed,
// --receive-pack / push-cert hooks, remote groups, and --atomic --mirror
// ---------------------------------------------------------------------------

fn cfp_init_local_repo_with_commit(dir: &std::path::Path, file: &str, content: &str) {
    fs::create_dir_all(dir).expect("mkdir local repo");
    init_repo_via_cli(dir);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "CFP Push"], dir),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "cfp@example.com"], dir),
        "user.email",
    );
    fs::write(dir.join(file), content).expect("write fixture file");
    assert_cli_success(&run_libra_command(&["add", file], dir), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], dir),
        "commit initial",
    );
}

fn cfp_commit_file(dir: &std::path::Path, file: &str, content: &str, msg: &str) {
    fs::write(dir.join(file), content).expect("write file");
    assert_cli_success(&run_libra_command(&["add", file], dir), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", msg, "--no-verify"], dir),
        msg,
    );
}

fn cfp_show_ref_oid(repo: &std::path::Path, refname: &str) -> Option<String> {
    let out = run_libra_command(&["show-ref", "--verify", refname], repo);
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string)
}

/// CFP-03 AC1: `push <remote>` without refspecs honors `push.default`
/// (`simple`, `current`, `upstream`, `matching`, `nothing`) and
/// `push --force-with-lease <remote>` works without an explicit refspec.
#[test]
fn cfp03_push_default_modes_and_force_with_lease_no_refspec() {
    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("upstream.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init bare",
    );
    cfp_init_local_repo_with_commit(&src, "a.txt", "one\n");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", bare.to_str().unwrap()], &src),
        "remote add origin",
    );

    // 1. Default `simple` with no upstream fails.
    let no_up = run_libra_command(&["push", "origin"], &src);
    assert!(!no_up.status.success(), "simple without upstream must fail");

    // 2. `push.default = current` pushes `main` without upstream.
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "current"], &src),
        "set push.default=current",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin"], &src),
        "push origin with push.default=current",
    );
    let main_oid = cfp_show_ref_oid(&src, "refs/heads/main").expect("local main");
    assert_eq!(cfp_show_ref_oid(&bare, "refs/heads/main"), Some(main_oid));

    // 3. `push.default = nothing` rejects repository-only push.
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "nothing"], &src),
        "set push.default=nothing",
    );
    let nothing = run_libra_command(&["push", "origin"], &src);
    assert!(!nothing.status.success(), "push.default=nothing must fail");

    // 4. `push.default = upstream` pushes renamed tracking branch to upstream name.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "local-topic"], &src),
        "create local-topic",
    );
    assert_cli_success(
        &run_libra_command(&["push", "-u", "origin", "local-topic:remote-topic"], &src),
        "push -u local-topic:remote-topic",
    );
    cfp_commit_file(&src, "topic.txt", "two\n", "topic commit");
    let topic_oid = cfp_show_ref_oid(&src, "refs/heads/local-topic").expect("local-topic");

    // Under `simple` centralized, mismatched name fails!
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "simple"], &src),
        "set push.default=simple",
    );
    let mismatch = run_libra_command(&["push", "origin"], &src);
    assert!(
        !mismatch.status.success(),
        "simple centralized push must fail when local and upstream names differ"
    );

    // Under `upstream`, it pushes `local-topic` to `refs/heads/remote-topic`!
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "upstream"], &src),
        "set push.default=upstream",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin"], &src),
        "push origin with push.default=upstream",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/remote-topic"),
        Some(topic_oid)
    );

    // 5. `push.default = matching` pushes all branches matching remote names.
    assert_cli_success(&run_libra_command(&["switch", "main"], &src), "switch main");
    cfp_commit_file(&src, "a.txt", "two\n", "advance main");
    let main_oid_2 = cfp_show_ref_oid(&src, "refs/heads/main").expect("main 2");
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "matching"], &src),
        "set push.default=matching",
    );
    assert_cli_success(
        &run_libra_command(&["push", "origin"], &src),
        "push origin with push.default=matching",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/main"),
        Some(main_oid_2.clone())
    );

    // 6. `push --force-with-lease origin` without refspec succeeds after rewriting history
    //    when remote-tracking ref matches remote tip (`t/t5533-push-cas.sh`).
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "simple"], &src),
        "set push.default=simple",
    );
    assert_cli_success(
        &run_libra_command(&["push", "-u", "origin", "main"], &src),
        "set main upstream",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &src),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~1"], &src),
        "reset main back 1 commit",
    );
    cfp_commit_file(&src, "rewritten.txt", "rewritten\n", "rewritten main");
    let rewritten_oid = cfp_show_ref_oid(&src, "refs/heads/main").expect("rewritten main");
    assert_ne!(rewritten_oid, main_oid_2);
    assert_cli_success(
        &run_libra_command(&["push", "--force-with-lease", "origin"], &src),
        "push --force-with-lease origin without refspec",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/main"),
        Some(rewritten_oid)
    );
}

/// CFP-03 AC2, AC3, AC4:
/// - `push -u <remote> :<branch>` deletes the remote branch (`TC-2156`)
/// - `push -u <remote> HEAD`, `push <remote> HEAD:<dst>`, detached `HEAD:<dst>` (`TC-2146`)
/// - `push <remote> tag <name>` and `push --delete <remote> tag <name>` (`TC-2148`)
#[test]
fn cfp03_push_head_tag_shorthands_and_set_upstream_delete() {
    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("upstream.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init bare",
    );
    cfp_init_local_repo_with_commit(&src, "f.txt", "hello\n");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", bare.to_str().unwrap()], &src),
        "remote add upstream",
    );

    // 1. `push -u upstream HEAD` creates `refs/heads/main` and sets upstream!
    assert_cli_success(
        &run_libra_command(&["push", "-u", "upstream", "HEAD"], &src),
        "push -u upstream HEAD",
    );
    let main_oid = cfp_show_ref_oid(&src, "refs/heads/main").expect("local main");
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/main"),
        Some(main_oid.clone())
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.main.remote"], &src).stdout
        )
        .trim(),
        "upstream"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.main.merge"], &src).stdout
        )
        .trim(),
        "refs/heads/main"
    );

    // 2. `push upstream HEAD:topic_2` then `push -u upstream :topic_2` deletes it cleanly.
    assert_cli_success(
        &run_libra_command(&["push", "upstream", "HEAD:topic_2"], &src),
        "push upstream HEAD:topic_2",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/topic_2"),
        Some(main_oid.clone())
    );
    assert_cli_success(
        &run_libra_command(&["push", "-u", "upstream", ":topic_2"], &src),
        "push -u upstream :topic_2",
    );
    assert_eq!(cfp_show_ref_oid(&bare, "refs/heads/topic_2"), None);

    // 3. Detached `HEAD:<dst>` succeeds, bare detached `HEAD` fails cleanly.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "HEAD"], &src),
        "detach HEAD",
    );
    let bare_detached = run_libra_command(&["push", "upstream", "HEAD"], &src);
    assert!(
        !bare_detached.status.success(),
        "detached bare HEAD push must fail"
    );
    assert_cli_success(
        &run_libra_command(&["push", "upstream", "HEAD:from-detached"], &src),
        "push upstream HEAD:from-detached",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/from-detached"),
        Some(main_oid.clone())
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], &src), "switch main");

    // 4. `push upstream tag v1.0` and `push --delete upstream tag v1.0`.
    assert_cli_success(
        &run_libra_command(&["tag", "v1.0"], &src),
        "create tag v1.0",
    );
    assert_cli_success(
        &run_libra_command(&["push", "upstream", "tag", "v1.0"], &src),
        "push upstream tag v1.0",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/tags/v1.0"),
        Some(main_oid.clone())
    );
    assert_cli_success(
        &run_libra_command(&["push", "--delete", "upstream", "tag", "v1.0"], &src),
        "push --delete upstream tag v1.0",
    );
    assert_eq!(cfp_show_ref_oid(&bare, "refs/tags/v1.0"), None);

    // 5. Trailing lone `tag` still pushes a branch named `tag` without crashing.
    assert_cli_success(&run_libra_command(&["branch", "tag"], &src), "branch tag");
    assert_cli_success(
        &run_libra_command(&["push", "upstream", "tag"], &src),
        "push upstream tag (branch named tag)",
    );
    assert_eq!(cfp_show_ref_oid(&bare, "refs/heads/tag"), Some(main_oid));
}

/// CFP-04 AC2 (`TC-2157`):
/// Leading `+` refspecs (`+noff`, `+src:dst`, `+refs/heads/*:refs/heads/*`)
/// grant per-ref force updates without weakening non-forced sibling refspecs.
#[test]
fn cfp04_push_per_ref_plus_force_refspecs() {
    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("remote.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init bare",
    );
    cfp_init_local_repo_with_commit(&src, "base.txt", "base\n");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", bare.to_str().unwrap()], &src),
        "remote add origin",
    );

    // Create two branches `noff` and `other`, advance both, push to remote.
    assert_cli_success(&run_libra_command(&["switch", "-c", "noff"], &src), "noff");
    cfp_commit_file(&src, "noff.txt", "v1\n", "noff v1");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other", "main"], &src),
        "other",
    );
    cfp_commit_file(&src, "other.txt", "v1\n", "other v1");
    assert_cli_success(
        &run_libra_command(&["push", "origin", "main", "noff", "other"], &src),
        "initial push",
    );

    // Rewrite BOTH `noff` and `other` so both are non-ff relative to remote.
    assert_cli_success(&run_libra_command(&["switch", "noff"], &src), "switch noff");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], &src),
        "reset noff",
    );
    cfp_commit_file(&src, "noff.txt", "v2-diverged\n", "noff diverged");
    let noff_new = cfp_show_ref_oid(&src, "refs/heads/noff").expect("noff new");

    assert_cli_success(
        &run_libra_command(&["switch", "other"], &src),
        "switch other",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], &src),
        "reset other",
    );
    cfp_commit_file(&src, "other.txt", "v2-diverged\n", "other diverged");
    let other_new = cfp_show_ref_oid(&src, "refs/heads/other").expect("other new");

    // Plain `push origin noff` must fail (non-ff).
    assert!(
        !run_libra_command(&["push", "origin", "noff"], &src)
            .status
            .success(),
        "non-ff push without + must fail"
    );

    // Mixed `push origin +noff other` must fail because `other` is NOT forced.
    let mixed = run_libra_command(&["push", "origin", "+noff", "other"], &src);
    assert!(
        !mixed.status.success(),
        "sibling non-forced refspec `other` must still reject non-ff"
    );

    // `push origin +noff` succeeds and force-updates `refs/heads/noff`.
    assert_cli_success(
        &run_libra_command(&["push", "origin", "+noff"], &src),
        "push origin +noff",
    );
    assert_eq!(cfp_show_ref_oid(&bare, "refs/heads/noff"), Some(noff_new));

    // `push origin +other:other` succeeds.
    assert_cli_success(
        &run_libra_command(&["push", "origin", "+other:other"], &src),
        "push origin +other:other",
    );
    assert_eq!(
        cfp_show_ref_oid(&bare, "refs/heads/other"),
        Some(other_new.clone())
    );

    // Rewrite `other` again and force-update via `+refs/heads/*:refs/heads/*`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], &src),
        "reset other again",
    );
    cfp_commit_file(&src, "other.txt", "v3-wildcard\n", "other v3");
    let other_v3 = cfp_show_ref_oid(&src, "refs/heads/other").expect("other v3");
    assert_ne!(other_v3, other_new);
    assert_cli_success(
        &run_libra_command(&["push", "origin", "+refs/heads/*:refs/heads/*"], &src),
        "push origin +refs/heads/*:refs/heads/*",
    );
    assert_eq!(cfp_show_ref_oid(&bare, "refs/heads/other"), Some(other_v3));
}

/// CFP-04 AC3 & AC4 (`TC-2150`, `TC-2155`, `t/t5534-push-signed.sh#13`):
/// `--signed=true|false|if-asked|1|0|yes|no`, `--no-signed`, `--receive-pack` /
/// `--exec` custom wrapper, push-cert generation & verification with `gpg.program`,
/// `receive.certNonceSeed`, and `GIT_PUSH_CERT*` environment variables in target
/// `pre-receive`, `update`, and `post-receive` hooks.
#[cfg(unix)]
#[test]
fn cfp04_push_signed_modes_receive_pack_and_cert_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("signed-target.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init bare target",
    );
    cfp_init_local_repo_with_commit(&src, "doc.txt", "v1\n");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", bare.to_str().unwrap()], &src),
        "remote add origin",
    );

    // 1. `--signed=bogus` rejected with exit 129.
    let bogus = run_libra_command(&["push", "--signed=bogus", "origin", "main"], &src);
    assert_eq!(
        bogus.status.code(),
        Some(129),
        "bogus --signed must exit 129"
    );

    // 2. Without `receive.certNonceSeed`:
    //    `--signed=true` fails; `--signed=if-asked` warns and pushes cleanly;
    //    `--signed=false` / `--signed=0` / `--signed=no` / `--no-signed` push cleanly.
    let signed_refused = run_libra_command(&["push", "--signed=true", "origin", "main"], &src);
    assert!(
        !signed_refused.status.success(),
        "--signed=true without server push-cert support must fail"
    );

    let if_asked = run_libra_command(&["push", "--signed=if-asked", "origin", "main"], &src);
    assert_cli_success(&if_asked, "--signed=if-asked fallback");
    assert!(
        String::from_utf8_lossy(&if_asked.stderr).contains("does not support"),
        "expected warning on --signed=if-asked without server support"
    );

    for flag in ["--signed=false", "--signed=0", "--signed=no", "--no-signed"] {
        cfp_commit_file(
            &src,
            "doc.txt",
            &format!("body {flag}\n"),
            &format!("commit for {flag}"),
        );
        assert_cli_success(
            &run_libra_command(&["push", flag, "origin", "main"], &src),
            flag,
        );
    }

    // 3. Configure deterministic mock `gpg.program`, `receive.certNonceSeed`, and
    //    `pre-receive` / `update` / `post-receive` hooks on target!
    let mock_gpg = tmp.path().join("mock-gpg.sh");
    fs::write(
        &mock_gpg,
        r#"#!/bin/sh
mode="sign"
for arg in "$@"; do
  if [ "$arg" = "--verify" ]; then
    mode="verify"
  fi
done
if [ "$mode" = "sign" ]; then
  cat >/dev/null
  printf '%s\n' '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567' >&2
  printf '%s\n' '-----BEGIN PGP SIGNATURE-----'
  printf '%s\n' 'mock-signature-payload'
  printf '%s\n' '-----END PGP SIGNATURE-----'
  exit 0
else
  printf '%s\n' '[GNUPG:] GOODSIG 0123456789ABCDEF Test Signer <signer@example.com>'
  printf '%s\n' '[GNUPG:] VALIDSIG 0123456789ABCDEF0123456789ABCDEF01234567 2026-12-07 1700000000 0 4 0 1 8 00 0123456789ABCDEF0123456789ABCDEF01234567'
  exit 0
fi
"#,
    )
    .expect("write mock-gpg");
    fs::set_permissions(&mock_gpg, fs::Permissions::from_mode(0o755)).expect("chmod mock-gpg");

    assert_cli_success(
        &run_libra_command(&["config", "gpg.program", mock_gpg.to_str().unwrap()], &src),
        "set src gpg.program",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "gpg.program", mock_gpg.to_str().unwrap()],
            &bare,
        ),
        "set target gpg.program",
    );
    assert_cli_success(
        &run_libra_command(&["config", "receive.certNonceSeed", "cfp04-seed"], &bare),
        "set target receive.certNonceSeed",
    );

    let hooks_dir = bare.join("hooks");
    fs::create_dir_all(&hooks_dir).expect("mkdir target hooks");
    let hook_log = tmp.path().join("hook-env.log");
    for hook in ["pre-receive", "update", "post-receive"] {
        let hook_path = hooks_dir.join(hook);
        fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\nprintf '%s|CERT=%s|STATUS=%s|NONCE=%s|NONCE_STATUS=%s|SIGNER=%s|KEY=%s\\n' \
                 '{hook}' \"$GIT_PUSH_CERT\" \"$GIT_PUSH_CERT_STATUS\" \"$GIT_PUSH_CERT_NONCE\" \
                 \"$GIT_PUSH_CERT_NONCE_STATUS\" \"$GIT_PUSH_CERT_SIGNER\" \"$GIT_PUSH_CERT_KEY\" >> '{}'\nexit 0\n",
                hook_log.display()
            ),
        )
        .expect("write hook");
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod hook");
    }

    // 4. Signed push via local Libra path exercises in-process cert verify + hooks!
    cfp_commit_file(&src, "doc.txt", "signed-local\n", "signed local");
    assert_cli_success(
        &run_libra_command(&["push", "--signed=yes", "origin", "main"], &src),
        "push --signed=yes origin main",
    );
    let logged = fs::read_to_string(&hook_log).expect("read hook log");
    for hook in ["pre-receive", "update", "post-receive"] {
        assert!(
            logged.lines().any(|l| {
                l.starts_with(&format!("{hook}|CERT="))
                    && l.contains("|STATUS=G|")
                    && l.contains("|NONCE_STATUS=OK|")
                    && l.contains("|SIGNER=Test Signer <signer@example.com>|")
                    && l.contains("|KEY=0123456789ABCDEF")
            }),
            "hook {hook} missing expected GIT_PUSH_CERT* env vars:\n{logged}"
        );
    }

    // 5. Custom `--receive-pack` / `--exec` wrapper invoking `libra receive-pack`
    //    verifies wire push-cert transport through `receive_pack.rs`!
    let wrapper_log = tmp.path().join("wrapper.log");
    let wrapper = tmp.path().join("receive-pack-wrapper.sh");
    let libra_bin = env!("CARGO_BIN_EXE_libra");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"INVOKED:$*\" >> '{}'\nexec '{}' receive-pack \"$@\"\n",
            wrapper_log.display(),
            libra_bin
        ),
    )
    .expect("write receive-pack wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");

    fs::write(&hook_log, "").expect("clear hook log");
    cfp_commit_file(&src, "doc.txt", "signed-wire\n", "signed wire");
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--signed=1",
                &format!("--exec={}", wrapper.display()),
                "origin",
                "main",
            ],
            &src,
        ),
        "push --signed=1 --exec=<wrapper> origin main",
    );
    let wrapper_out = fs::read_to_string(&wrapper_log).expect("read wrapper log");
    assert!(
        wrapper_out.contains("INVOKED:"),
        "custom --exec receive-pack wrapper must be invoked: {wrapper_out}"
    );
    let wire_logged = fs::read_to_string(&hook_log).expect("read wire hook log");
    for hook in ["pre-receive", "update", "post-receive"] {
        assert!(
            wire_logged.lines().any(|l| {
                l.starts_with(&format!("{hook}|CERT="))
                    && l.contains("|STATUS=G|")
                    && l.contains("|NONCE_STATUS=OK|")
            }),
            "receive-pack wire hook {hook} missing expected GIT_PUSH_CERT* vars:\n{wire_logged}"
        );
    }
}

/// CFP-20 AC1, AC2, AC3 (`TC-2145`, `TC-2158`, `t/t5543-atomic-push.sh#17`):
/// - `remotes.<group>` fans out sequential pushes across member remotes
/// - `push --atomic <group>` refuses cleanly with diagnostic mentioning `atomic`
///   and leaves ALL member remotes untouched
/// - `push --atomic --mirror <bare>` mirrors all branches + tags atomically, and
///   `--prune` + negative refspec `^refs/heads/keep` preserves `keep` while pruning deleted refs.
#[test]
fn cfp20_push_remote_group_atomic_mirror_and_prune_negative_refspecs() {
    let tmp = TempDir::new().expect("tempdir");
    let r1 = tmp.path().join("r1.git");
    let r2 = tmp.path().join("r2.git");
    let mirror = tmp.path().join("mirror.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&r1).expect("mkdir r1");
    fs::create_dir_all(&r2).expect("mkdir r2");
    fs::create_dir_all(&mirror).expect("mkdir mirror");

    for bare in [&r1, &r2, &mirror] {
        assert_cli_success(
            &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
            "init bare",
        );
    }
    cfp_init_local_repo_with_commit(&src, "a.txt", "one\n");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "r1", r1.to_str().unwrap()], &src),
        "remote add r1",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "r2", r2.to_str().unwrap()], &src),
        "remote add r2",
    );
    assert_cli_success(
        &run_libra_command(&["config", "remotes.mygroup", "r1 r2"], &src),
        "set remotes.mygroup",
    );

    // 1. `push --atomic mygroup main` refuses with `atomic` diagnostic and touches neither remote!
    let atomic_group = run_libra_command(&["push", "--atomic", "mygroup", "main"], &src);
    assert!(
        !atomic_group.status.success(),
        "push --atomic on remote group must fail"
    );
    let stderr = String::from_utf8_lossy(&atomic_group.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("atomic"),
        "expected diagnostic mentioning 'atomic', got:\n{stderr}"
    );
    assert_eq!(cfp_show_ref_oid(&r1, "refs/heads/main"), None);
    assert_eq!(cfp_show_ref_oid(&r2, "refs/heads/main"), None);

    // 2. Non-atomic `push mygroup main` pushes to BOTH r1 and r2!
    let group_ok = run_libra_command(&["push", "mygroup", "main"], &src);
    assert_cli_success(&group_ok, "push mygroup main");
    let main_oid = cfp_show_ref_oid(&src, "refs/heads/main").expect("local main");
    assert_eq!(
        cfp_show_ref_oid(&r1, "refs/heads/main"),
        Some(main_oid.clone())
    );
    assert_eq!(
        cfp_show_ref_oid(&r2, "refs/heads/main"),
        Some(main_oid.clone())
    );

    // 3. `push --atomic --mirror <bare>` mirrors all branches & tags atomically (`TC-2158`).
    assert_cli_success(&run_libra_command(&["branch", "keep"], &src), "branch keep");
    assert_cli_success(
        &run_libra_command(&["branch", "stale"], &src),
        "branch stale",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], &src), "tag v1");
    assert_cli_success(
        &run_libra_command(
            &["push", "--atomic", "--mirror", mirror.to_str().unwrap()],
            &src,
        ),
        "push --atomic --mirror",
    );
    assert_eq!(
        cfp_show_ref_oid(&mirror, "refs/heads/main"),
        Some(main_oid.clone())
    );
    assert_eq!(
        cfp_show_ref_oid(&mirror, "refs/heads/keep"),
        Some(main_oid.clone())
    );
    assert_eq!(
        cfp_show_ref_oid(&mirror, "refs/heads/stale"),
        Some(main_oid.clone())
    );
    assert_eq!(
        cfp_show_ref_oid(&mirror, "refs/tags/v1"),
        Some(main_oid.clone())
    );

    // 4. Delete both `keep` and `stale` locally, then `--prune` with negative refspec
    //    `^refs/heads/keep` -> `stale` is pruned while `keep` is preserved!
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "keep"], &src),
        "delete local keep",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "stale"], &src),
        "delete local stale",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "--prune",
                mirror.to_str().unwrap(),
                "refs/heads/*:refs/heads/*",
                "^refs/heads/keep",
            ],
            &src,
        ),
        "push --prune with negative refspec",
    );
    assert_eq!(cfp_show_ref_oid(&mirror, "refs/heads/stale"), None);
    assert_eq!(cfp_show_ref_oid(&mirror, "refs/heads/keep"), Some(main_oid));
}

/// Regression test for Codex Wave AE R1 P1 #1 (`local_push.rs`):
/// When a local Libra target configures `core.hooksPath` pointing to a policy
/// `pre-receive` hook, an unreadable/corrupt target config DB must fail the push
/// closed rather than silently falling back to `.libra/hooks` and skipping the
/// configured policy hook.
#[cfg(all(unix, feature = "storage-sqlite"))]
#[test]
fn push_local_libra_fails_closed_when_target_config_corrupt_instead_of_skipping_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("mkdir config home");
    let global_db = tmp.path().join("global.db");
    let system_db = tmp.path().join("system.db");

    let run_isolated = |args: &[&str], cwd: &Path, backend: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        isolate_offline_libra_command(&mut cmd);
        cmd.current_dir(cwd)
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("USERPROFILE", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db);
        if let Some(b) = backend {
            cmd.env("LIBRA_STORAGE_BACKEND", b);
        } else {
            cmd.env_remove("LIBRA_STORAGE_BACKEND");
        }
        cmd.output().expect("execute libra binary")
    };

    let src = tmp.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_isolated(&["init"], &src, None), "init src");
    assert_cli_success(
        &run_isolated(&["config", "user.name", "Hook Tester"], &src, None),
        "src user.name",
    );
    assert_cli_success(
        &run_isolated(&["config", "user.email", "hook@example.com"], &src, None),
        "src user.email",
    );
    fs::write(src.join("file.txt"), "hello\n").expect("write file.txt");
    assert_cli_success(&run_isolated(&["add", "file.txt"], &src, None), "add");
    assert_cli_success(
        &run_isolated(&["commit", "-m", "initial", "--no-verify"], &src, None),
        "commit",
    );

    let policy_hooks = tmp.path().join("policy-hooks");
    fs::create_dir_all(&policy_hooks).expect("mkdir policy-hooks");
    let policy_hook = policy_hooks.join("pre-receive");
    fs::write(
        &policy_hook,
        "#!/bin/sh\necho 'policy hook rejected push' >&2\nexit 1\n",
    )
    .expect("write policy pre-receive");
    fs::set_permissions(&policy_hook, fs::Permissions::from_mode(0o755))
        .expect("chmod policy pre-receive");

    let bare = tmp.path().join("bare-sqlite.git");
    fs::create_dir_all(&bare).expect("mkdir bare");
    assert_cli_success(
        &run_isolated(
            &["init", "--bare", bare.to_str().unwrap()],
            tmp.path(),
            Some("sqlite"),
        ),
        "init sqlite bare target",
    );

    // Plant an accepting fallback hook in the default `<bare>/hooks/pre-receive`
    // that drops a marker if ever executed.
    let fallback_marker = tmp.path().join("fallback-hook-ran.marker");
    let default_hooks = bare.join("hooks");
    fs::create_dir_all(&default_hooks).expect("mkdir default hooks");
    let default_hook = default_hooks.join("pre-receive");
    fs::write(
        &default_hook,
        format!("#!/bin/sh\ntouch '{}'\nexit 0\n", fallback_marker.display()),
    )
    .expect("write default pre-receive");
    fs::set_permissions(&default_hook, fs::Permissions::from_mode(0o755))
        .expect("chmod default pre-receive");

    assert_cli_success(
        &run_isolated(
            &["config", "core.hooksPath", policy_hooks.to_str().unwrap()],
            &bare,
            Some("sqlite"),
        ),
        "configure core.hooksPath on bare target",
    );
    assert_cli_success(
        &run_isolated(
            &["remote", "add", "origin", bare.to_str().unwrap()],
            &src,
            None,
        ),
        "remote add origin",
    );

    // 1. Healthy target runs the `core.hooksPath` policy hook and declines the push.
    let healthy = run_isolated(&["push", "origin", "main"], &src, None);
    assert!(
        !healthy.status.success(),
        "healthy target policy hook must reject push"
    );
    assert!(
        String::from_utf8_lossy(&healthy.stderr).contains("policy hook rejected push"),
        "expected policy hook diagnostic, got:\n{}",
        String::from_utf8_lossy(&healthy.stderr)
    );
    assert!(
        !fallback_marker.exists(),
        "default hooks dir must not execute when core.hooksPath is configured"
    );

    // 2. Corrupt target SQLite config DB (non-SQLite bytes) -> push MUST fail closed,
    //    NEVER run the default fallback hook, and leave target refs untouched.
    fs::write(bare.join("libra.db"), b"corrupt-sqlite-bytes").expect("corrupt bare libra.db");
    let corrupt_out = run_isolated(&["push", "origin", "main"], &src, None);
    assert!(
        !corrupt_out.status.success(),
        "push to target with corrupt config DB must fail closed"
    );
    assert!(
        !fallback_marker.exists(),
        "corrupt target config DB must never fall back to default hooks dir"
    );
}

/// Regression test for Codex Wave AE R1 P1 #2 (`push.rs`):
/// Reading `push.gpgSign` must fail closed on invalid/empty values or unreadable
/// config databases instead of silently falling back to an unsigned push.
#[test]
fn push_gpg_sign_config_fails_closed_on_invalid_or_corrupt_config_without_unsigned_push() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("mkdir config home");
    let global_db = tmp.path().join("global.db");
    let system_db = tmp.path().join("system.db");

    let run_isolated = |args: &[&str], cwd: &std::path::Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        isolate_offline_libra_command(&mut cmd);
        cmd.current_dir(cwd)
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("USERPROFILE", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db);
        cmd.output().expect("execute libra binary")
    };

    let bare = tmp.path().join("bare.git");
    let src = tmp.path().join("src");
    fs::create_dir_all(&bare).expect("mkdir bare");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(
        &run_isolated(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init bare",
    );
    assert_cli_success(&run_isolated(&["init"], &src), "init src");
    assert_cli_success(
        &run_isolated(&["config", "user.name", "Sign Tester"], &src),
        "user.name",
    );
    assert_cli_success(
        &run_isolated(&["config", "user.email", "sign@example.com"], &src),
        "user.email",
    );
    fs::write(src.join("a.txt"), "v1\n").expect("write a.txt");
    assert_cli_success(&run_isolated(&["add", "a.txt"], &src), "add");
    assert_cli_success(
        &run_isolated(&["commit", "-m", "initial", "--no-verify"], &src),
        "commit",
    );
    assert_cli_success(
        &run_isolated(&["remote", "add", "origin", bare.to_str().unwrap()], &src),
        "remote add origin",
    );

    let show_bare_main = || {
        let out = run_isolated(&["show-ref", "--verify", "refs/heads/main"], &bare);
        if out.status.success() {
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .map(str::to_string)
        } else {
            None
        }
    };

    // 1. Invalid `push.gpgSign` string fails closed without pushing unsigned.
    assert_cli_success(
        &run_isolated(&["config", "push.gpgSign", "bogus"], &src),
        "set push.gpgSign=bogus",
    );
    let bogus = run_isolated(&["push", "origin", "main"], &src);
    assert_eq!(
        bogus.status.code(),
        Some(129),
        "invalid push.gpgSign must exit 129, stderr:\n{}",
        String::from_utf8_lossy(&bogus.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bogus.stderr).contains("push.gpgSign"),
        "expected push.gpgSign diagnostic, got:\n{}",
        String::from_utf8_lossy(&bogus.stderr)
    );
    assert_eq!(
        show_bare_main(),
        None,
        "must not push unsigned on invalid push.gpgSign"
    );

    // 2. Empty `push.gpgSign` fails closed without pushing unsigned.
    assert_cli_success(
        &run_isolated(&["config", "push.gpgSign", ""], &src),
        "set push.gpgSign empty",
    );
    let empty = run_isolated(&["push", "origin", "main"], &src);
    assert_eq!(
        empty.status.code(),
        Some(129),
        "empty push.gpgSign must exit 129, stderr:\n{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("push.gpgSign"),
        "expected push.gpgSign diagnostic, got:\n{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(
        show_bare_main(),
        None,
        "must not push unsigned on empty push.gpgSign"
    );

    // 3. Lowercase `push.gpgsign=true` is enforced (fails because target lacks push-cert).
    assert_cli_success(
        &run_isolated(&["config", "--unset", "push.gpgSign"], &src),
        "unset push.gpgSign",
    );
    assert_cli_success(
        &run_isolated(&["config", "push.gpgsign", "true"], &src),
        "set lowercase push.gpgsign=true",
    );
    let lower_true = run_isolated(&["push", "origin", "main"], &src);
    assert!(
        !lower_true.status.success(),
        "lowercase push.gpgsign=true must refuse unsigned push when target lacks push-cert"
    );
    assert_eq!(
        show_bare_main(),
        None,
        "must not push unsigned when push.gpgsign=true"
    );

    // 4. Unset local `push.gpgsign` and corrupt global config DB -> push MUST fail closed
    //    instead of swallowing the config read error and pushing unsigned!
    assert_cli_success(
        &run_isolated(&["config", "--unset", "push.gpgsign"], &src),
        "unset lowercase push.gpgsign",
    );
    fs::write(&global_db, b"corrupt-global-config-db").expect("corrupt global db");
    let corrupt_global = run_isolated(&["push", "origin", "main"], &src);
    assert!(
        !corrupt_global.status.success(),
        "push with corrupt global config DB must fail closed instead of pushing unsigned"
    );
    assert!(
        String::from_utf8_lossy(&corrupt_global.stderr).contains("push.gpgSign"),
        "expected push.gpgSign config read failure diagnostic, got:\n{}",
        String::from_utf8_lossy(&corrupt_global.stderr)
    );
    assert_eq!(
        show_bare_main(),
        None,
        "must not push unsigned when global config DB is corrupt"
    );

    // 5. Remove corrupt global DB and corrupt system config DB -> push MUST fail closed!
    fs::remove_file(&global_db).expect("remove corrupt global db");
    fs::write(&system_db, b"corrupt-system-config-db").expect("corrupt system db");
    let corrupt_system = run_isolated(&["push", "origin", "main"], &src);
    assert!(
        !corrupt_system.status.success(),
        "push with corrupt system config DB must fail closed instead of pushing unsigned"
    );
    assert!(
        String::from_utf8_lossy(&corrupt_system.stderr).contains("push.gpgSign"),
        "expected push.gpgSign config read failure diagnostic, got:\n{}",
        String::from_utf8_lossy(&corrupt_system.stderr)
    );
    assert_eq!(
        show_bare_main(),
        None,
        "must not push unsigned when system config DB is corrupt"
    );

    // 6. Once corrupt outer DBs are removed (genuinely absent), push succeeds cleanly.
    fs::remove_file(&system_db).expect("remove corrupt system db");
    assert_cli_success(
        &run_isolated(&["push", "origin", "main"], &src),
        "push with clean config succeeds",
    );
    assert!(
        show_bare_main().is_some(),
        "clean push must update bare target refs/heads/main"
    );
}

// ===========================================================================
// CFP-02 (#531): Partial push exit 1, --all on detached/empty repo,
// push -u fallback & anonymous targets, and TTY/full progress lines
// ===========================================================================

#[test]
fn cfp02_ac1_non_atomic_partial_push_updates_ff_rejects_non_ff_exits_1() {
    let fx = Ps02Fixture::new();
    fx.setup_non_ff();
    let local_b1 = String::from_utf8_lossy(
        &fx.run_libra(&["rev-parse", "refs/heads/b1"], &fx.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    let remote_b2_before = fx
        .git_refs_map(&fx.clean2)
        .get("refs/heads/b2")
        .cloned()
        .expect("b2 on clean2");

    let out = fx.run_libra(&["push", "--all", "../clean2"], &fx.src, &[]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "non-atomic partial push must exit 1 (DEFER-PS-03); stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("b1 -> b1")
            && stdout.contains("! [rejected]")
            && stdout.contains("b2 -> b2 (non-fast-forward)"),
        "stdout must show accepted b1 and rejected b2:\n{stdout}"
    );
    assert!(
        stderr.contains("failed to push some refs"),
        "stderr must report partial push failure:\n{stderr}"
    );

    let after_refs = fx.git_refs_map(&fx.clean2);
    assert_eq!(
        after_refs.get("refs/heads/b1").map(String::as_str),
        Some(local_b1.as_str()),
        "fast-forwardable ref b1 must be updated on remote during non-atomic partial push"
    );
    assert_eq!(
        after_refs.get("refs/heads/b2").map(String::as_str),
        Some(remote_b2_before.as_str()),
        "non-fast-forward ref b2 must stay untouched on remote"
    );

    // Explicit multi-refspec non-atomic partial push behaves identically.
    let fx2 = Ps02Fixture::new();
    fx2.setup_non_ff();
    let local_b1_2 = String::from_utf8_lossy(
        &fx2.run_libra(&["rev-parse", "refs/heads/b1"], &fx2.src, &[])
            .stdout,
    )
    .trim()
    .to_string();
    let out2 = fx2.run_libra(&["push", "../clean2", "b1", "b2"], &fx2.src, &[]);
    assert_eq!(out2.status.code(), Some(1));
    assert_eq!(
        fx2.git_refs_map(&fx2.clean2)
            .get("refs/heads/b1")
            .map(String::as_str),
        Some(local_b1_2.as_str())
    );
}

#[test]
fn cfp02_ac2_all_and_branches_on_detached_head_empty_repo_and_push_default() {
    // 1. Detached HEAD with `remote.pushDefault` pushes all local branches via `--all` / `--branches`.
    for flag in ["--all", "--branches"] {
        let fx = Ps02Fixture::new();
        let expected = fx.src_heads_map();
        let target = if flag == "--all" {
            &fx.clean
        } else {
            &fx.clean2
        };
        assert_cli_success(
            &fx.run_libra(
                &["remote", "add", "pushdest", target.to_str().unwrap()],
                &fx.src,
                &[],
            ),
            "remote add pushdest",
        );
        assert_cli_success(
            &fx.run_libra(&["config", "remote.pushDefault", "pushdest"], &fx.src, &[]),
            "set remote.pushDefault",
        );
        assert_cli_success(
            &fx.run_libra(&["switch", "--detach", "HEAD"], &fx.src, &[]),
            "detach HEAD",
        );
        let out = fx.run_libra(&["push", flag], &fx.src, &[]);
        assert_cli_success(
            &out,
            &format!("detached push {flag} via remote.pushDefault"),
        );
        assert_eq!(fx.git_refs_map(target), expected);
    }

    // 2. Empty repo (unborn HEAD, zero local branches) with `origin` configured:
    //    `libra push --all` / `--branches` succeeds cleanly (`Everything up-to-date`), no DetachedHead.
    let tmp = TempDir::new().expect("tempdir");
    let bare = tmp.path().join("bare.git");
    let empty_repo = tmp.path().join("empty");
    let git_init = std::process::Command::new("git")
        .args(["init", "-q", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init bare");
    assert!(git_init.status.success());
    fs::create_dir_all(&empty_repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &empty_repo), "init empty");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", bare.to_str().unwrap()],
            &empty_repo,
        ),
        "remote add origin",
    );
    for flag in ["--all", "--branches"] {
        let out = run_libra_command(&["push", flag], &empty_repo);
        assert_cli_success(&out, &format!("empty repo push {flag}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("Everything up-to-date"),
            "empty repo push {flag} should print Everything up-to-date; stdout:\n{stdout}"
        );
    }
}

#[test]
fn cfp02_ac3_push_u_without_repo_and_anonymous_targets_tracking_parity() {
    // 1. `libra push -u` without repository or `--all` uses `push.default=current` + default remote (`DEFER-PS-06`).
    let fx = Ps02Fixture::new();
    assert_cli_success(
        &fx.run_libra(
            &["remote", "add", "origin", fx.clean.to_str().unwrap()],
            &fx.src,
            &[],
        ),
        "remote add origin",
    );
    assert_cli_success(&fx.run_libra(&["switch", "b1"], &fx.src, &[]), "switch b1");
    let out = fx.run_libra(&["-c", "push.default=current", "push", "-u"], &fx.src, &[]);
    assert_cli_success(&out, "bare push -u with push.default=current");
    let cfg = ps03_branch_config_lines(&fx);
    assert!(cfg.contains("branch.b1.remote=origin"), "cfg={cfg:?}");
    assert!(cfg.contains("branch.b1.merge=refs/heads/b1"), "cfg={cfg:?}");
    // Configured remote DOES update local `refs/remotes/origin/b1` tracking row.
    let origin_b1 = fx.run_libra(
        &["rev-parse", "--verify", "refs/remotes/origin/b1"],
        &fx.src,
        &[],
    );
    assert_cli_success(&origin_b1, "configured remote tracking ref must exist");

    // 2. `libra push -u --all ../clean2` (anonymous path) writes config atomically with zero bogus tracking rows (`DEFER-PS-09`/`10`).
    let fx2 = Ps02Fixture::new();
    let out2 = fx2.run_libra(&["push", "-u", "--all", "../clean2"], &fx2.src, &[]);
    assert_cli_success(&out2, "push -u --all ../clean2");
    let cfg2 = ps03_branch_config_lines(&fx2);
    for branch in ["b1", "b2", "main"] {
        assert!(
            cfg2.contains(&format!("branch.{branch}.remote=../clean2")),
            "cfg2={cfg2:?}"
        );
        assert!(
            cfg2.contains(&format!("branch.{branch}.merge=refs/heads/{branch}")),
            "cfg2={cfg2:?}"
        );
    }
    let tracking_rows: Vec<Ps01RefRow> = ps01_read_reference_rows(&fx2.src)
        .into_iter()
        .filter(|row| row.kind == "Branch" && row.remote.is_some())
        .collect();
    assert!(
        tracking_rows.is_empty(),
        "anonymous path push -u --all must write config only (no refs/remotes rows): {tracking_rows:?}"
    );
}

#[test]
fn cfp02_ac4_push_progress_full_lines_tty_and_suppression() {
    let fx = Ps04Fixture::new();
    // 1. Explicit `--progress` on non-TTY emits all 5 Git progress phases (`DEFER-PS-07`).
    let forced = fx.run_libra(&["push", "--progress", "../d", "main"], &fx.src);
    assert_cli_success(&forced, "push --progress");
    let stderr = String::from_utf8_lossy(&forced.stderr);
    for expected in [
        "Enumerating objects: 3, done.",
        "Counting objects: 100% (3/3), done.",
        "Compressing objects: 100% (3/3), done.",
        "Writing objects: 100% (3/3), done.",
        "Total 3 (delta 0), reused 0 (delta 0), pack-reused 0",
    ] {
        assert!(
            stderr.lines().any(|line| line == expected),
            "missing `{expected}` in stderr:\n{stderr}"
        );
    }

    // 2. `--progress=text` (the same ProgressMode::Text used automatically on a TTY)
    //    emits the progress lines without needing `--progress`, while `-q` and `--no-progress` suppress them.
    let fx2 = Ps04Fixture::new();
    let text_mode = fx2.run_libra(&["--progress=text", "push", "../d", "main"], &fx2.src);
    assert_cli_success(&text_mode, "--progress=text push");
    let text_stderr = String::from_utf8_lossy(&text_mode.stderr);
    assert!(
        text_stderr.contains("Enumerating objects:")
            && text_stderr.contains("Counting objects:")
            && text_stderr.contains("Compressing objects:")
            && text_stderr.contains("Writing objects:")
            && text_stderr.contains("Total "),
        "ProgressMode::Text must emit full progress lines:\n{text_stderr}"
    );

    let fx3 = Ps04Fixture::new();
    let quiet_text = fx3.run_libra(&["--progress=text", "push", "-q", "../d", "main"], &fx3.src);
    assert_cli_success(&quiet_text, "--progress=text push -q");
    let quiet_stderr = String::from_utf8_lossy(&quiet_text.stderr);
    assert!(
        !quiet_stderr.contains("Enumerating objects") && !quiet_stderr.contains("Writing objects"),
        "-q must suppress automatic progress lines:\n{quiet_stderr}"
    );

    let fx4 = Ps04Fixture::new();
    let no_prog = fx4.run_libra(
        &["--progress=text", "push", "--no-progress", "../d", "main"],
        &fx4.src,
    );
    assert_cli_success(&no_prog, "--progress=text push --no-progress");
    let no_prog_stderr = String::from_utf8_lossy(&no_prog.stderr);
    assert!(
        !no_prog_stderr.contains("Enumerating objects")
            && !no_prog_stderr.contains("Writing objects"),
        "--no-progress must suppress automatic progress lines:\n{no_prog_stderr}"
    );
}

#[test]
fn push_mirror_tags_cli_rejection_writes_no_snapshot_or_operation_log() {
    let repo = TempDir::new().expect("create temp repo");
    assert_cli_success(
        &libra_command(repo.path())
            .args(["init", "--vault=false"])
            .output()
            .expect("init repo"),
        "init repo",
    );
    assert_cli_success(
        &libra_command(repo.path())
            .args(["config", "user.name", "Test User"])
            .output()
            .expect("config user.name"),
        "config user.name",
    );
    assert_cli_success(
        &libra_command(repo.path())
            .args(["config", "user.email", "test@example.com"])
            .output()
            .expect("config user.email"),
        "config user.email",
    );
    fs::write(repo.path().join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(
        &libra_command(repo.path())
            .args(["add", "a.txt"])
            .output()
            .expect("add a.txt"),
        "add a.txt",
    );
    assert_cli_success(
        &libra_command(repo.path())
            .args(["commit", "-m", "initial", "--no-verify"])
            .output()
            .expect("commit initial"),
        "commit initial",
    );
    assert_cli_success(
        &libra_command(repo.path())
            .args(["remote", "add", "origin", "https://example.com/repo.git"])
            .output()
            .expect("remote add origin"),
        "remote add origin",
    );

    let objects_dir = repo.path().join(".libra/objects");
    let before_objects = ps01_hash_tree(&objects_dir);
    let before_op_log_out = libra_command(repo.path())
        .args(["--json", "op", "log", "-n", "100"])
        .output()
        .expect("read op log before");
    assert_cli_success(&before_op_log_out, "op log before");
    let before_op_log: serde_json::Value =
        serde_json::from_slice(&before_op_log_out.stdout).expect("parse op log json before");

    for args in [
        &["push", "--mirror", "--tags", "origin"][..],
        &["push", "--tags"][..],
        &["push", "--mirror"][..],
        &["push", "--set-upstream", "origin", "main", "other"][..],
        &["push", "origin", "a:b:c"][..],
        &["push", "origin", "src:"][..],
        &["push", "origin", ":bad..name"][..],
        &["push", "origin", "refs/heads/*:refs/heads/main"][..],
        &["push", "origin", "main:bad..name"][..],
        &["push", "origin", "refs/libra/traces"][..],
        &["push", "--signed=bogus", "origin", "main"][..],
        &[
            "push",
            "origin",
            "refs/heads/*:refs/heads/*",
            "^refs/heads/secret:refs/heads/secret",
        ][..],
        &["push", "origin", "^refs/heads/*/*"][..],
        &["push", "origin", "^bad..name"][..],
        &["push", "origin", "refs/heads/*/*:refs/heads/*/*"][..],
        &["push", "origin", "refs/libra/*:refs/libra/*"][..],
        &["push", "origin", "refs/heads/bad..name:main"][..],
        &["push", "origin", "bad..name"][..],
    ] {
        let out = libra_command(repo.path())
            .args(args)
            .output()
            .expect("run rejected push");
        assert_eq!(
            out.status.code(),
            Some(129),
            "expected exit 129 for {args:?}, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "expected LBR-CLI-002 for {args:?}, got: {stderr}"
        );

        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let json_out = libra_command(repo.path())
            .args(&json_args)
            .output()
            .expect("run rejected json push");
        assert_eq!(json_out.status.code(), Some(129));
        let err_json: serde_json::Value =
            serde_json::from_slice(&json_out.stderr).unwrap_or_else(|e| {
                panic!(
                    "expected clean JSON stderr without warnings for {json_args:?} ({e}): {}",
                    String::from_utf8_lossy(&json_out.stderr)
                )
            });
        assert_eq!(err_json["error_code"], "LBR-CLI-002");
        assert_eq!(err_json["exit_code"], 129);
    }

    let after_objects = ps01_hash_tree(&objects_dir);
    assert_eq!(
        after_objects, before_objects,
        "exit-129 push CLI refusals must not write any pre-snapshot objects"
    );

    let after_op_log_out = libra_command(repo.path())
        .args(["--json", "op", "log", "-n", "100"])
        .output()
        .expect("read op log after");
    assert_cli_success(&after_op_log_out, "op log after");
    let after_op_log: serde_json::Value =
        serde_json::from_slice(&after_op_log_out.stdout).expect("parse op log json after");
    assert_eq!(
        after_op_log, before_op_log,
        "exit-129 push CLI refusals must not append operation-log entries"
    );

    let repair_dir = repo.path().join(".libra/object-index-repair");
    let repair_entries = ps01_hash_tree(&repair_dir);
    assert!(
        repair_entries.is_empty(),
        "exit-129 push CLI refusals must leave zero object-index-repair markers: {repair_entries:?}"
    );
}
